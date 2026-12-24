use std::{
    io,
    sync::{Arc, Mutex},
    thread::{self, JoinHandle},
};

use qrcode::QrCode;
use tokio::sync::{oneshot, watch};
use zeroize::Zeroizing;

use super::{
    Core, DeliveryObserver, DeliveryStatus, PairingAttempt, PairingObserver, PairingStatus,
    ReceptionStartup, reception::ReceptionOwner,
};
use crate::{
    delivery::{Inbox, ReceivedSms},
    pairing::PairingOutcome,
    registration::{ReceiverStartup, RegistrationStatus, RegistrationStore},
    service::{
        Service,
        delivery::{ConnectivitySource, DeliveryHost, OriginalTarget},
    },
};

mod enrollment;
mod worker;

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum PairingProgress {
    Preparing,
    Waiting { seconds: u64 },
    Confirming,
    CredentialReady,
    Checking,
    Connecting,
    Completed { pairing_id: String },
    RecoveryConnected,
    Finished(PairingOutcome),
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum PairingStart {
    PairOrResume,
    ResumePending,
    StartupUnavailable,
    Fresh,
    RecoverReceiver,
    AddSender,
    #[doc(hidden)]
    Registered,
}

impl PairingStart {
    pub fn available_action(
        store: &RegistrationStore,
        status: Option<RegistrationStatus>,
        unavailable: bool,
    ) -> Option<Self> {
        match status {
            Some(RegistrationStatus::Registered) => {
                (!store.recovery_refresh_pending().unwrap_or(true)).then_some(Self::AddSender)
            }
            Some(RegistrationStatus::MissingCredential) if store.recovery_target().is_ok() => {
                Some(Self::RecoverReceiver)
            }
            Some(_) => Some(Self::Fresh),
            None => unavailable.then_some(Self::Fresh),
        }
    }

    pub fn stored_startup(store: Option<&RegistrationStore>) -> ReceptionStartup {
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

    pub fn enrollment_startup(startup: ReceptionStartup) -> Option<(Self, bool)> {
        Some(match startup {
            ReceptionStartup::PendingEnrollment {
                recovering_receiver,
            } => (Self::ResumePending, recovering_receiver),
            ReceptionStartup::Unavailable => (Self::StartupUnavailable, false),
            _ => return None,
        })
    }
}

#[derive(Clone)]
pub struct PairingSettings {
    pub connectivity: ConnectivitySource,
    pub unlocked_epoch: fn() -> Option<u64>,
    pub test_code: fn() -> Option<&'static str>,
}

#[derive(Clone)]
pub(super) struct Worker(Arc<Mutex<Option<PairingThread>>>);

type PairingThread = (oneshot::Sender<()>, JoinHandle<()>);

impl Worker {
    fn finished(&self) -> bool {
        self.0
            .lock()
            .unwrap()
            .as_ref()
            .is_none_or(|(_, thread)| thread.is_finished())
    }

    fn stop(&self) {
        let task = self.0.lock().unwrap().take();
        if let Some((cancel, thread)) = task {
            let _ = cancel.send(());
            if thread.thread().id() != thread::current().id() {
                let _ = thread.join();
            }
        }
    }
}

#[derive(Clone)]
pub struct PairingOperation {
    intent: PairingStart,
    observer: Option<PairingObserver>,
    progress: watch::Receiver<PairingProgress>,
    delivery: watch::Receiver<DeliveryStatus>,
    worker: Worker,
    inbox: Arc<Mutex<Inbox>>,
    pub recovering_receiver: bool,
}

impl PairingOperation {
    pub fn progress(&self) -> PairingProgress {
        let progress = self.progress.borrow().clone();
        if let Some(observer) = &self.observer {
            match observer.status() {
                None if matches!(
                    progress,
                    PairingProgress::Completed { .. } | PairingProgress::RecoveryConnected
                ) =>
                {
                    return progress;
                }
                None => {
                    return PairingProgress::Finished(if *observer.commands.stopping.borrow() {
                        PairingOutcome::Canceled
                    } else {
                        PairingOutcome::Superseded
                    });
                }
                Some(PairingStatus::Waiting { seconds }) => {
                    return PairingProgress::Waiting { seconds };
                }
                Some(PairingStatus::Finished(outcome))
                    if !matches!(outcome, PairingOutcome::KeyConfirmed(_)) =>
                {
                    return PairingProgress::Finished(outcome);
                }
                _ => {}
            }
        }
        progress
    }

    pub fn qr(&self) -> Option<(Arc<QrCode>, u64)> {
        self.observer.as_ref()?.qr()
    }

    pub fn cancel(&self) {
        if let Some(observer) = &self.observer {
            observer.cancel_current();
        }
    }

    pub fn delivery_status(&self) -> DeliveryStatus {
        if matches!(
            self.progress(),
            PairingProgress::Finished(PairingOutcome::Canceled | PairingOutcome::Superseded)
        ) {
            return DeliveryStatus::Unregistered;
        }
        *self.delivery.borrow()
    }

    #[doc(hidden)]
    pub fn latest_otp(&self) -> Option<Zeroizing<String>> {
        Some(Zeroizing::new(self.inbox.lock().ok()?.latest()?.to_owned()))
    }

    #[doc(hidden)]
    pub fn worker_finished(&self) -> bool {
        self.worker.finished()
    }

    #[doc(hidden)]
    pub fn shutdown(self) {
        self.worker.stop();
    }
}

struct PairingWork {
    #[cfg(feature = "test-support")]
    before_promotion: Option<Arc<dyn Fn() + Send + Sync>>,
    reception: ReceptionOwner,
    scoped_reception: bool,
}

#[derive(Clone)]
struct ProgressUpdates {
    snapshot: watch::Sender<PairingProgress>,
    delivery: watch::Sender<DeliveryStatus>,
    pairing: Option<PairingObserver>,
    delivery_observer: Option<Arc<DeliveryObserver>>,
    settings: PairingSettings,
    inbox: Arc<Mutex<Inbox>>,
    original_target: OriginalTarget,
}

impl ProgressUpdates {
    fn committed(&self, pairing_id: Option<&str>) {
        let progress = pairing_id.map_or(PairingProgress::RecoveryConnected, |pairing_id| {
            PairingProgress::Completed {
                pairing_id: pairing_id.to_owned(),
            }
        });
        self.snapshot.send_replace(progress);
    }

    fn publish(&self, progress: PairingProgress) {
        if self
            .pairing
            .as_ref()
            .is_some_and(|observer| observer.status().is_none())
        {
            return;
        }
        self.snapshot.send_replace(progress);
        if let Some(observer) = &self.pairing {
            observer.refresh_current();
        }
    }

    fn enrollment_status(&self, status: DeliveryStatus) {
        self.delivery.send_replace(status);
        if let (Some(pairing), Some(delivery)) = (&self.pairing, &self.delivery_observer) {
            delivery.publish_enrollment_status(pairing, status);
        }
    }

    fn registration_failed(&self, attempt: &PairingAttempt, outcome: PairingOutcome) {
        let outcome = attempt.finish_registration(outcome);
        if attempt.observer.status().is_some() {
            match outcome {
                PairingOutcome::Canceled => self.enrollment_status(DeliveryStatus::Unregistered),
                PairingOutcome::EnrollmentUnavailable => {
                    self.enrollment_status(DeliveryStatus::RegistrationUnavailable);
                }
                _ => {}
            }
        }
    }
}

impl DeliveryHost for ProgressUpdates {
    fn unlocked_epoch(&self) -> Option<u64> {
        (self.settings.unlocked_epoch)()
    }

    fn delivery_status(&self, status: DeliveryStatus) {
        if self.delivery.send_if_modified(|previous| {
            if *previous == status {
                return false;
            }
            *previous = status;
            true
        }) {
            if let Some(observer) = &self.delivery_observer {
                observer.publish(status);
            }
            self.registration_changed();
        }
    }

    fn registration_changed(&self) {
        if let Some(observer) = &self.delivery_observer {
            observer.refresh_registration();
        }
    }
}

impl Core {
    /// Start or supersede the current pairing attempt. Core retains its progress and QR.
    pub fn start_pairing(
        &self,
        service: Option<Service>,
        start: PairingStart,
        settings: PairingSettings,
    ) -> io::Result<PairingOperation> {
        self.launch_pairing(|| service, start, settings, None, false, None)
    }

    /// Attach a view to the current attempt without starting another session.
    pub fn pairing_operation(&self) -> Option<PairingOperation> {
        self.pairing_operation
            .lock()
            .unwrap()
            .as_ref()
            .filter(|operation| {
                operation
                    .observer
                    .as_ref()
                    .is_some_and(|observer| observer.status().is_some())
            })
            .cloned()
    }

    /// Restart a terminal attempt using current registration state.
    pub fn refresh_pairing(
        &self,
        previous: &PairingOperation,
        service: Option<Service>,
        settings: PairingSettings,
    ) -> io::Result<PairingOperation> {
        let PairingProgress::Finished(outcome) = previous.progress() else {
            return Err(io::ErrorKind::WouldBlock.into());
        };
        let intent = match (previous.intent, outcome) {
            (PairingStart::StartupUnavailable, _) => PairingStart::PairOrResume,
            (PairingStart::ResumePending, PairingOutcome::EnrollmentUnavailable) => {
                PairingStart::ResumePending
            }
            (PairingStart::ResumePending, _) => {
                if previous.recovering_receiver {
                    PairingStart::RecoverReceiver
                } else {
                    PairingStart::Fresh
                }
            }
            (intent, _) => intent,
        };
        let observer = previous
            .observer
            .as_ref()
            .ok_or(io::ErrorKind::InvalidInput)?;
        self.launch_pairing(|| service, intent, settings, None, false, Some(observer))
    }

    #[doc(hidden)]
    pub fn start_host_pairing(
        &self,
        connect: impl FnOnce() -> Option<Service> + Send + 'static,
        start: PairingStart,
        settings: PairingSettings,
        receive: Option<Arc<dyn Fn(ReceivedSms) + Send + Sync>>,
    ) -> io::Result<PairingOperation> {
        self.launch_pairing(connect, start, settings, receive, true, None)
    }

    fn launch_pairing(
        &self,
        connect: impl FnOnce() -> Option<Service> + Send + 'static,
        intent: PairingStart,
        settings: PairingSettings,
        receive: Option<Arc<dyn Fn(ReceivedSms) + Send + Sync>>,
        scoped_reception: bool,
        previous: Option<&PairingObserver>,
    ) -> io::Result<PairingOperation> {
        let startup = || PairingStart::stored_startup(Some(self.registration()));
        let (start, recovering_receiver) = match intent {
            PairingStart::PairOrResume => {
                let current = startup();
                PairingStart::enrollment_startup(current).unwrap_or((intent, false))
            }
            PairingStart::ResumePending => (
                intent,
                matches!(
                    startup(),
                    ReceptionStartup::PendingEnrollment {
                        recovering_receiver: true
                    }
                ),
            ),
            _ => (intent, intent == PairingStart::RecoverReceiver),
        };
        let observer = if start == PairingStart::Registered {
            None
        } else {
            let phase = if start == PairingStart::ResumePending {
                PairingStatus::Registering
            } else {
                PairingStatus::Preparing
            };
            Some(
                self.commands
                    .replace_pairing(
                        phase,
                        previous,
                        (start != PairingStart::AddSender
                            && start != PairingStart::StartupUnavailable)
                            .then_some(recovering_receiver),
                    )
                    .ok_or(io::ErrorKind::BrokenPipe)?,
            )
        };
        let (snapshot, progress) = watch::channel(PairingProgress::Preparing);
        let (delivery_updates, delivery) = watch::channel(DeliveryStatus::Unregistered);
        let updates = ProgressUpdates {
            snapshot,
            delivery: delivery_updates,
            delivery_observer: None,
            pairing: observer.clone(),
            settings,
            inbox: Arc::default(),
            original_target: receive.map_or_else(
                || OriginalTarget::Events(self.commands.clone()),
                OriginalTarget::Host,
            ),
        };
        let inbox = updates.inbox.clone();
        let work = PairingWork {
            #[cfg(feature = "test-support")]
            before_promotion: self.before_promotion.clone(),
            reception: self.reception.clone(),
            scoped_reception,
        };
        let (stop, stopping) = oneshot::channel();
        let mut workers = self.pairing_workers.lock().unwrap();
        if *self.commands.stopping.borrow() {
            return Err(io::ErrorKind::BrokenPipe.into());
        }
        let spawned = self.spawn_pairing_worker(move || {
            let runtime = work.reception.runtime.clone();
            let mut process_stop = work.reception.commands.stopping.subscribe();
            runtime.block_on(worker::run(work, connect, updates, start, async move {
                tokio::select! {
                    _ = stopping => {}
                    _ = process_stop.wait_for(|stop| *stop) => {}
                }
            }));
        });
        let worker = match spawned {
            Ok(worker) => {
                let worker = Worker(Arc::new(Mutex::new(Some((stop, worker)))));
                workers.retain(|worker| !worker.finished());
                workers.push(worker.clone());
                worker
            }
            Err(error) => {
                drop(workers);
                let Some(observer) = &observer else {
                    return Err(error);
                };
                let outcome = match start {
                    PairingStart::ResumePending | PairingStart::StartupUnavailable => {
                        PairingOutcome::EnrollmentUnavailable
                    }
                    _ => PairingOutcome::CreateFailed,
                };
                observer.publish(PairingStatus::Finished(outcome), None);
                Worker(Arc::default())
            }
        };
        let operation = PairingOperation {
            intent: start,
            observer,
            progress,
            delivery,
            worker,
            inbox,
            recovering_receiver,
        };
        if let Some(observer) = &operation.observer {
            let mut current = self.pairing_operation.lock().unwrap();
            if observer.status().is_some() {
                *current = Some(operation.clone());
            }
        }
        Ok(operation)
    }

    pub(super) fn stop_pairing_workers(&self) {
        let workers = std::mem::take(&mut *self.pairing_workers.lock().unwrap());
        for worker in workers {
            worker.stop();
        }
    }
}
