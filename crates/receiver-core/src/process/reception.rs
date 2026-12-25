use std::{
    io,
    sync::{Arc, Mutex},
    thread,
};

use tokio::sync::oneshot;

use super::{Core, DeliveryObserver, DeliveryStatus, PairingObserver, PairingStart, State};
use crate::{
    delivery::Inbox,
    registration::{ReceiverStartup, RegistrationStore},
    service::{
        Service,
        delivery::{
            ConnectivitySource, DeliveryConnection, DeliveryHost, OriginalTarget, Reception,
        },
    },
};

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ReceptionStartup {
    Unregistered,
    Registered,
    PendingEnrollment { recovering_receiver: bool },
    Unavailable,
}

impl PairingStart {
    pub(crate) fn stored_startup(store: Option<&RegistrationStore>) -> ReceptionStartup {
        match store.map_or(ReceiverStartup::Unavailable, RegistrationStore::startup) {
            ReceiverStartup::Registered(_) | ReceiverStartup::UnusableCredential(_) => {
                ReceptionStartup::Registered
            }
            ReceiverStartup::Unregistered => ReceptionStartup::Unregistered,
            ReceiverStartup::PendingEnrollment {
                recovering_receiver,
            } => ReceptionStartup::PendingEnrollment {
                recovering_receiver,
            },
            ReceiverStartup::Unavailable => ReceptionStartup::Unavailable,
        }
    }

    pub(crate) fn enrollment_startup(startup: ReceptionStartup) -> Option<(Self, bool)> {
        Some(match startup {
            ReceptionStartup::PendingEnrollment {
                recovering_receiver,
            } => (Self::ResumePending, recovering_receiver),
            ReceptionStartup::Unavailable => (Self::StartupUnavailable, false),
            _ => return None,
        })
    }
}

impl State {
    fn enrollment_startup(&self) -> Option<ReceptionStartup> {
        self.enrollment
            .as_ref()
            .map(|enrollment| ReceptionStartup::PendingEnrollment {
                recovering_receiver: enrollment.recovering_receiver,
            })
    }
}

pub(super) struct ReceptionTask {
    stop: oneshot::Sender<()>,
    worker: thread::JoinHandle<()>,
    observer: Arc<DeliveryObserver>,
}

impl ReceptionTask {
    fn stop(self) {
        let _ = self.stop.send(());
        let _ = self.worker.join();
        self.observer.retire_inbox();
    }
}

#[derive(Clone)]
pub(super) struct ReceptionOwner {
    pub(super) active: Arc<Mutex<Option<ReceptionTask>>>,
    pub(super) registration: crate::registration::RegistrationStore,
    pub(super) commands: Arc<super::Commands>,
    pub(super) runtime: tokio::runtime::Handle,
    #[cfg(test)]
    pub(super) fail_next_launch: Arc<std::sync::atomic::AtomicBool>,
}

impl ReceptionOwner {
    pub(super) fn new(
        registration: crate::registration::RegistrationStore,
        commands: Arc<super::Commands>,
        runtime: tokio::runtime::Handle,
    ) -> Self {
        Self {
            active: Arc::default(),
            registration,
            commands,
            runtime,
            #[cfg(test)]
            fail_next_launch: Arc::default(),
        }
    }
}

struct ReceptionEvents {
    _connectivity: ConnectivitySource,
    observer: Arc<DeliveryObserver>,
    unlocked_epoch: fn() -> Option<u64>,
}

impl DeliveryHost for ReceptionEvents {
    fn unlocked_epoch(&self) -> Option<u64> {
        (self.unlocked_epoch)()
    }

    fn delivery_status(&self, status: DeliveryStatus) {
        if self.observer.publish_changed(status) {
            self.registration_changed();
        }
    }

    fn registration_changed(&self) {
        self.observer.refresh_registration();
    }
}

pub(super) enum ReceptionAdmission {
    Existing(ReceptionStartup),
    Inspect(ReceiverStartup, DeliveryObserver),
}

type StartupStatus = (DeliveryObserver, DeliveryStatus);

impl Core {
    /// Start the Receiver and return any enrollment progress for the host to present.
    pub fn start_receiver(
        &self,
        service: Option<Service>,
        settings: super::PairingSettings,
    ) -> io::Result<(ReceptionStartup, Option<super::PairingOperation>)> {
        self.start_receiver_from(service, settings, None)
    }

    pub(super) fn start_receiver_from(
        &self,
        service: Option<Service>,
        settings: super::PairingSettings,
        previous: Option<&PairingObserver>,
    ) -> io::Result<(ReceptionStartup, Option<super::PairingOperation>)> {
        use super::pairing_operation::launch::PairingRequest;
        let (startup, status) = self.prepare_reception(
            service.clone(),
            &settings.connectivity,
            settings.unlocked_epoch,
            settings.test_code,
            previous,
        )?;
        let intent = PairingStart::enrollment_startup(startup).or_else(|| {
            (previous.is_some() && startup == ReceptionStartup::Unregistered)
                .then_some((PairingStart::PairOrResume, false))
        });
        let operation = intent
            .map(|(start, recovering)| {
                self.launch_pairing(
                    || service,
                    PairingRequest::Startup(start, recovering),
                    settings,
                    None,
                    false,
                    previous,
                )
            })
            .transpose()?;
        self.publish_startup_status(status);
        Ok((startup, operation))
    }

    #[cfg(any(test, feature = "test-support"))]
    pub fn start_reception(
        &self,
        service: Option<Service>,
        connectivity: &ConnectivitySource,
        unlocked_epoch: fn() -> Option<u64>,
        test_code: fn() -> Option<&'static str>,
    ) -> io::Result<ReceptionStartup> {
        let (decision, status) =
            self.prepare_reception(service, connectivity, unlocked_epoch, test_code, None)?;
        self.publish_startup_status(status);
        Ok(decision)
    }

    fn publish_startup_status(&self, status: Option<StartupStatus>) {
        if let Some((observer, status)) = status {
            #[cfg(test)]
            if let Some(pause) = &self.before_startup_status {
                pause();
            }
            observer.publish(status);
        }
    }

    fn prepare_reception(
        &self,
        service: Option<Service>,
        connectivity: &ConnectivitySource,
        unlocked_epoch: fn() -> Option<u64>,
        test_code: fn() -> Option<&'static str>,
        previous: Option<&PairingObserver>,
    ) -> io::Result<(ReceptionStartup, Option<StartupStatus>)> {
        let mut task = self.reception.active.lock().unwrap();
        let (startup, observer) = match self.reception.admit_startup(&task, previous)? {
            ReceptionAdmission::Existing(decision) => return Ok((decision, None)),
            ReceptionAdmission::Inspect(startup, observer) => (startup, observer),
        };
        let (decision, status) = match startup {
            ReceiverStartup::Registered(credential) => {
                if let Some(service) = service {
                    let observer = Arc::new(observer);
                    let host = ReceptionEvents {
                        _connectivity: connectivity.clone(),
                        observer: observer.clone(),
                        unlocked_epoch,
                    };
                    self.reception.launch(
                        &mut task,
                        Reception::new(&service, *credential, connectivity.events(), test_code),
                        None,
                        observer,
                        host,
                        (
                            Arc::default(),
                            OriginalTarget::Events(self.commands.clone()),
                        ),
                    )?;
                    return Ok((ReceptionStartup::Registered, None));
                }
                (ReceptionStartup::Registered, DeliveryStatus::Unconfigured)
            }
            ReceiverStartup::UnusableCredential(status) => (ReceptionStartup::Registered, status),
            ReceiverStartup::PendingEnrollment { .. } => unreachable!(),
            ReceiverStartup::Unavailable => (
                ReceptionStartup::Unavailable,
                DeliveryStatus::RegistrationUnavailable,
            ),
            ReceiverStartup::Unregistered => (
                ReceptionStartup::Unregistered,
                if service.is_some() {
                    DeliveryStatus::Unregistered
                } else {
                    DeliveryStatus::Unconfigured
                },
            ),
        };
        Ok((decision, Some((observer, status))))
    }

    #[cfg(test)]
    pub(crate) fn adopt_for_test(
        &self,
        receiver: Reception,
        first: DeliveryConnection,
        observer: Arc<DeliveryObserver>,
        host: impl DeliveryHost + Send + 'static,
        target: (Arc<Mutex<Inbox>>, OriginalTarget),
    ) -> io::Result<oneshot::Receiver<()>> {
        let mut active = self.reception.active.lock().unwrap();
        self.reception
            .adopt(&mut active, receiver, first, observer, host, target)
    }

    #[cfg(any(test, feature = "test-support"))]
    pub fn stop_reception(&self) {
        self.reception.stop();
    }
}

impl ReceptionOwner {
    pub(super) fn admit_startup(
        &self,
        active: &Option<ReceptionTask>,
        previous: Option<&PairingObserver>,
    ) -> io::Result<ReceptionAdmission> {
        {
            let state = self.commands.state.lock().unwrap();
            self.check_startup(&state, previous)?;
            if let Some(startup) = state.enrollment_startup() {
                return Ok(ReceptionAdmission::Existing(startup));
            }
        }
        if active.is_some() {
            return Ok(ReceptionAdmission::Existing(ReceptionStartup::Registered));
        }
        let startup = self.registration.startup();
        let observer = {
            let mut state = self.commands.state.lock().unwrap();
            self.check_startup(&state, previous)?;
            if let Some(startup) = state.enrollment_startup() {
                return Ok(ReceptionAdmission::Existing(startup));
            }
            if let ReceiverStartup::PendingEnrollment {
                recovering_receiver,
            } = startup
            {
                return Ok(ReceptionAdmission::Existing(
                    ReceptionStartup::PendingEnrollment {
                        recovering_receiver,
                    },
                ));
            }
            if matches!(startup, ReceiverStartup::Unavailable) {
                self.commands.observe_delivery(&state)
            } else {
                self.commands.reserve_delivery_generation(&mut state)
            }
        };
        Ok(ReceptionAdmission::Inspect(startup, observer))
    }

    fn check_startup(&self, state: &State, previous: Option<&PairingObserver>) -> io::Result<()> {
        if *self.commands.stopping.borrow()
            || previous.is_some_and(|observer| {
                !state
                    .pairing
                    .as_ref()
                    .is_some_and(|current| Arc::ptr_eq(current, &observer.cancel))
            })
        {
            return Err(io::ErrorKind::BrokenPipe.into());
        }
        Ok(())
    }

    /// Take ownership of the authenticated socket after enrollment is promoted.
    /// The returned future observes completion. Core owns cancellation and joining.
    pub(super) fn adopt(
        &self,
        active: &mut Option<ReceptionTask>,
        receiver: Reception,
        first: DeliveryConnection,
        observer: Arc<DeliveryObserver>,
        host: impl DeliveryHost + Send + 'static,
        (inbox, target): (Arc<Mutex<Inbox>>, OriginalTarget),
    ) -> io::Result<oneshot::Receiver<()>> {
        self.launch(
            active,
            receiver,
            Some(first),
            observer,
            host,
            (inbox, target),
        )
    }

    pub(super) fn launch(
        &self,
        active: &mut Option<ReceptionTask>,
        mut receiver: Reception,
        first: Option<DeliveryConnection>,
        observer: Arc<DeliveryObserver>,
        host: impl DeliveryHost + Send + 'static,
        (inbox, target): (Arc<Mutex<Inbox>>, OriginalTarget),
    ) -> io::Result<oneshot::Receiver<()>> {
        if !observer.is_current(&self.commands) {
            return Err(io::ErrorKind::BrokenPipe.into());
        }
        if let Some(task) = active {
            if !task.worker.is_finished() {
                return Err(io::ErrorKind::AlreadyExists.into());
            }
            active.take().unwrap().stop();
        }
        #[cfg(test)]
        if self
            .fail_next_launch
            .swap(false, std::sync::atomic::Ordering::Relaxed)
        {
            return Err(io::ErrorKind::WouldBlock.into());
        }
        let runtime = self.runtime.clone();
        let store = self.registration.clone();
        let mut process_stop = self.commands.stopping.subscribe();
        let (stop, stopping) = oneshot::channel();
        let (finished, completion) = oneshot::channel();
        let reports = observer.clone();
        let worker = thread::Builder::new()
            .name("reception".into())
            .spawn(move || {
                reports.attach_inbox(&inbox);
                runtime.block_on(
                    receiver.receive(&store, first, &host, inbox, target, async {
                        tokio::select! {
                            _ = stopping => {}
                            _ = process_stop.wait_for(|stop| *stop) => {}
                        }
                    }),
                );
                let _ = finished.send(());
            })?;
        *active = Some(ReceptionTask {
            stop,
            worker,
            observer,
        });
        Ok(completion)
    }

    pub(super) fn stop(&self) {
        let mut active = self.active.lock().unwrap();
        if let Some(task) = active.take() {
            task.stop();
        }
    }

    pub(super) fn replace_for_enrollment(
        &self,
        attempt: &PairingObserver,
    ) -> Option<DeliveryObserver> {
        let mut active = self.active.lock().unwrap();
        let (observer, wake) = attempt.reserve_enrollment_delivery()?;
        if let Some(task) = active.take() {
            task.stop();
        }
        drop(active);
        if wake {
            (self.commands.wake)();
        }
        Some(observer)
    }

    /// Stop the reception belonging to this operation, if it still owns the socket.
    pub(super) fn stop_for(&self, observer: &Arc<DeliveryObserver>) {
        let mut active = self.active.lock().unwrap();
        if active
            .as_ref()
            .is_some_and(|task| Arc::ptr_eq(&task.observer, observer))
        {
            active.take().unwrap().stop();
        }
    }
}

#[cfg(test)]
#[test]
fn an_unavailable_start_cannot_overwrite_a_retry() {
    use crate::{registration_fixture::store_with, service::delivery::Connectivity};
    use std::{fs, net::TcpListener, sync::mpsc, time::Duration};

    const DEADLINE: Duration = Duration::from_secs(5);

    let directory = tempfile::tempdir().unwrap();
    let registration = store_with(&directory, |_| {});
    let saved = fs::read(registration.path()).unwrap();
    let mut core = Core::start_with_registration(registration, true, || {}).unwrap();
    fs::write(core.registration().path(), "{").unwrap();
    let power = ConnectivitySource::new(Connectivity {
        suspended: true,
        ..Default::default()
    });
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let service = Service::new(&format!("https://{}", listener.local_addr().unwrap())).unwrap();
    let (paused, prepared) = mpsc::channel();
    let (publish, released) = mpsc::channel();
    let pause = Mutex::new(Some((paused, released)));
    core.before_startup_status = Some(Box::new(move || {
        let gate = pause.lock().unwrap().take();
        if let Some((paused, released)) = gate {
            paused.send(()).unwrap();
            released.recv_timeout(DEADLINE).unwrap();
        }
    }));
    thread::scope(|scope| {
        let first = scope.spawn(|| core.start_reception(None, &power, || None, || None));
        prepared.recv_timeout(DEADLINE).unwrap();
        fs::write(core.registration().path(), saved).unwrap();
        assert_eq!(
            core.start_reception(Some(service), &power, || None, || None)
                .unwrap(),
            ReceptionStartup::Registered
        );
        core.run(async {
            tokio::time::timeout(DEADLINE, async {
                while core.snapshot().delivery != DeliveryStatus::Suspended {
                    tokio::time::sleep(Duration::from_millis(5)).await;
                }
            })
            .await
            .unwrap();
        });
        publish.send(()).unwrap();
        assert_eq!(
            first.join().unwrap().unwrap(),
            ReceptionStartup::Unavailable
        );
    });
    assert_eq!(core.snapshot().delivery, DeliveryStatus::Suspended);
}
