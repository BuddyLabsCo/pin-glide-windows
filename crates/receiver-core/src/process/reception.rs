use std::{
    io,
    sync::{Arc, Mutex},
    thread,
};

use tokio::sync::oneshot;

use super::{Core, DeliveryObserver, DeliveryStatus};
use crate::{
    delivery::Inbox,
    registration::ReceiverStartup,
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

struct ReceptionEvents {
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

type StartupStatus = (DeliveryObserver, DeliveryStatus);

impl Core {
    /// Start registered reception once per process. Return pending enrollment
    /// to its caller for authentication and promotion.
    pub fn start_reception(
        &self,
        service: Option<Service>,
        connectivity: &ConnectivitySource,
        unlocked_epoch: fn() -> Option<u64>,
        test_code: fn() -> Option<&'static str>,
    ) -> io::Result<ReceptionStartup> {
        let (decision, status) =
            self.prepare_reception(service, connectivity, unlocked_epoch, test_code)?;
        if let Some((observer, status)) = status {
            #[cfg(test)]
            if let Some(pause) = &self.before_startup_status {
                pause();
            }
            observer.publish(status);
        }
        Ok(decision)
    }

    fn prepare_reception(
        &self,
        service: Option<Service>,
        connectivity: &ConnectivitySource,
        unlocked_epoch: fn() -> Option<u64>,
        test_code: fn() -> Option<&'static str>,
    ) -> io::Result<(ReceptionStartup, Option<StartupStatus>)> {
        let mut task = self.reception.lock().unwrap();
        if *self.commands.stopping.borrow() {
            return Err(io::ErrorKind::BrokenPipe.into());
        }
        if task.is_some() {
            return Ok((ReceptionStartup::Registered, None));
        }
        let reserve_delivery = || {
            self.commands
                .reserve_delivery()
                .ok_or(io::ErrorKind::BrokenPipe)
        };
        let (decision, status) = match self.registration.startup() {
            ReceiverStartup::Registered(credential) => {
                if let Some(service) = service {
                    let observer = Arc::new(reserve_delivery()?);
                    let host = ReceptionEvents {
                        observer: observer.clone(),
                        unlocked_epoch,
                    };
                    self.launch_reception(
                        &mut task,
                        Reception::new(&service, *credential, connectivity.subscribe(), test_code),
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
            ReceiverStartup::PendingEnrollment {
                recovering_receiver,
            } => {
                // The enrollment caller still owns the observer for the first socket.
                return Ok((
                    ReceptionStartup::PendingEnrollment {
                        recovering_receiver,
                    },
                    None,
                ));
            }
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
        Ok((decision, Some((reserve_delivery()?, status))))
    }

    /// Take ownership of the authenticated socket after enrollment is promoted.
    /// The returned future observes completion. Core owns cancellation and joining.
    pub fn adopt_reception(
        &self,
        receiver: Reception,
        first: DeliveryConnection,
        observer: Arc<DeliveryObserver>,
        host: impl DeliveryHost + Send + 'static,
        (inbox, target): (Arc<Mutex<Inbox>>, OriginalTarget),
    ) -> io::Result<impl Future<Output = ()>> {
        let mut active = self.reception.lock().unwrap();
        let finished = self.launch_reception(
            &mut active,
            receiver,
            Some(first),
            observer,
            host,
            (inbox, target),
        )?;
        Ok(async move {
            let _ = finished.await;
        })
    }

    fn launch_reception(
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
        let runtime = self.runtime.handle().clone();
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

    pub fn stop_reception(&self) {
        let mut active = self.reception.lock().unwrap();
        if let Some(task) = active.take() {
            task.stop();
        }
    }

    /// Stop the reception belonging to this operation, if it still owns the socket.
    pub fn stop_reception_for(&self, observer: &Arc<DeliveryObserver>) {
        let mut active = self.reception.lock().unwrap();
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
