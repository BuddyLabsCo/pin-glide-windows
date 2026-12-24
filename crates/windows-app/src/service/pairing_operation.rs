use std::{
    path::PathBuf,
    sync::{Arc, Mutex},
    thread::JoinHandle,
};

use qrcode::QrCode;
use receiver_core::{
    Command, Core, DeliveryObserver, PairingObserver, PairingStatus, ReceptionStartup,
    delivery::{Inbox, ReceivedSms, Sms},
    pairing::PairingOutcome,
    registration::ReceiverStartup,
    service::{
        PairingAttempt,
        delivery::{DeliveryConnection, OriginalTarget, Reception},
    },
};
use tokio::sync::{oneshot, watch};
use zeroize::Zeroizing;

use super::{DeliveryStatus, Service};
use crate::storage::{RegistrationStore, current_registration, registration_at};

#[cfg(test)]
pub(crate) mod tests;
mod worker;

#[derive(Clone)]
pub enum PairingProgress {
    Preparing,
    Waiting { code: Arc<QrCode>, seconds: u64 },
    Confirming,
    CredentialReady,
    Checking,
    Connecting,
    Completed { pairing_id: String },
    RecoveryConnected,
    Finished(PairingOutcome),
}

pub(super) enum Progress {
    Waiting(PairingObserver),
    Display(PairingProgress),
}

type Worker = (oneshot::Sender<()>, JoinHandle<Option<Arc<Core>>>);

pub struct PairingOperation {
    progress: watch::Receiver<Progress>,
    delivery: watch::Receiver<DeliveryStatus>,
    worker: Option<Worker>,
    inbox: Arc<Mutex<Inbox>>,
    store: Option<RegistrationStore>,
    #[cfg(windows)]
    pub(crate) recovering_receiver: bool,
}

#[derive(Clone)]
pub enum PairingStart {
    PairOrResume,
    ResumePending,
    StartupUnavailable,
    Fresh,
    RecoverReceiver,
    Registered,
    AddSender,
}

impl PairingStart {
    fn resolve_open(self, store: Option<&RegistrationStore>) -> (Self, bool) {
        if matches!(self, Self::PairOrResume)
            && let Some(decision) = Self::enrollment_startup(Self::stored_startup(store))
        {
            decision
        } else {
            (self, false)
        }
    }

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

type SmsReceiver = Arc<dyn Fn(ReceivedSms) + Send + Sync>;

#[derive(Clone)]
pub(super) struct ProgressUpdates {
    snapshot: watch::Sender<Progress>,
    pub(super) delivery: watch::Sender<DeliveryStatus>,
    pub(super) delivery_observer: Option<Arc<DeliveryObserver>>,
    notify: Arc<dyn Fn() + Send + Sync>,
    pub(super) unlocked_epoch: fn() -> Option<u64>,
    pub(super) inbox: Arc<Mutex<Inbox>>,
    pub(super) original_target: OriginalTarget,
}

fn pairing_progress(status: Option<PairingStatus>) -> PairingProgress {
    match status {
        Some(PairingStatus::Confirming) => PairingProgress::Confirming,
        Some(PairingStatus::Finished(outcome)) => PairingProgress::Finished(outcome),
        _ => PairingProgress::Finished(PairingOutcome::Canceled),
    }
}

impl ProgressUpdates {
    pub(super) async fn receive(
        &self,
        receiver: &mut Reception,
        store: &RegistrationStore,
        first: Option<DeliveryConnection>,
        stopping: impl Future<Output = ()>,
    ) {
        if let Some(observer) = &self.delivery_observer {
            observer.attach_inbox(&self.inbox);
        }
        receiver
            .receive(
                store,
                first,
                self,
                self.inbox.clone(),
                self.original_target.clone(),
                stopping,
            )
            .await;
    }

    pub(super) fn registration_failed(&self, attempt: &PairingAttempt, outcome: PairingOutcome) {
        let outcome = attempt.finish_registration(outcome);
        match outcome {
            PairingOutcome::Canceled => self.delivery_status(DeliveryStatus::Unregistered),
            PairingOutcome::EnrollmentUnavailable => {
                self.delivery_status(DeliveryStatus::RegistrationUnavailable)
            }
            _ => {}
        }
        self.publish(PairingProgress::Finished(outcome));
    }

    pub(super) fn refresh_delivery(&self) {
        (self.notify)();
    }

    pub(super) fn delivery_status(&self, status: DeliveryStatus) {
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
            (self.notify)();
        }
    }

    fn pairing_changed(&self, observer: PairingObserver) {
        match observer.status() {
            Some(PairingStatus::Waiting { .. }) => {
                self.snapshot.send_replace(Progress::Waiting(observer));
                (self.notify)();
            }
            None => {}
            status => self.publish(pairing_progress(status)),
        }
    }

    pub(super) fn publish(&self, progress: PairingProgress) {
        self.snapshot.send_replace(Progress::Display(progress));
        (self.notify)();
    }
}

impl PairingOperation {
    pub fn start(
        connect: impl FnOnce() -> Option<Service> + Send + 'static,
        notify: fn(),
        start: PairingStart,
    ) -> Self {
        Self::start_receiving(connect, notify, start, drop)
    }

    pub(crate) fn start_receiving(
        connect: impl FnOnce() -> Option<Service> + Send + 'static,
        notify: fn(),
        start: PairingStart,
        notify_sms: fn(ReceivedSms),
    ) -> Self {
        Self::spawn(
            connect,
            notify,
            current_registration().ok(),
            start,
            notify_sms,
        )
    }

    pub fn start_with_registration(
        connect: impl FnOnce() -> Option<Service> + Send + 'static,
        notify: fn(),
        path: PathBuf,
        start: PairingStart,
    ) -> Self {
        let store = registration_at(path);
        Self::spawn(connect, notify, Some(store), start, drop)
    }

    pub fn start_receiving_with_registration(
        connect: impl FnOnce() -> Option<Service> + Send + 'static,
        path: PathBuf,
        receive: impl Fn(Sms) + Send + Sync + 'static,
    ) -> Self {
        worker::spawn(
            connect,
            Arc::new(|| {}),
            Some(registration_at(path)),
            PairingStart::Registered,
            Arc::new(move |message| receive(message.original.into())),
            None,
            || Some(0),
        )
    }

    pub fn start_on(
        core: &Arc<Core>,
        unlocked_epoch: fn() -> Option<u64>,
        connect: impl FnOnce() -> Option<Service> + Send + 'static,
        start: PairingStart,
    ) -> Self {
        let progress = core.commands.clone();
        worker::spawn(
            connect,
            Arc::new(move || {
                let _ = progress.submit(Command::Refresh);
            }),
            Some(core.registration().clone()),
            start,
            Arc::new(drop),
            Some(core.clone()),
            unlocked_epoch,
        )
    }

    pub(crate) fn spawn(
        connect: impl FnOnce() -> Option<Service> + Send + 'static,
        notify: fn(),
        store: Option<RegistrationStore>,
        start: PairingStart,
        notify_sms: fn(ReceivedSms),
    ) -> Self {
        worker::spawn(
            connect,
            Arc::new(notify),
            store,
            start,
            Arc::new(notify_sms),
            None,
            #[cfg(windows)]
            crate::platform::popup_epoch,
            #[cfg(not(windows))]
            || Some(0),
        )
    }

    #[cfg(windows)]
    pub(crate) fn registration(&self) -> Option<&RegistrationStore> {
        self.store.as_ref()
    }

    #[cfg(windows)]
    pub fn sender_label(&self, pairing_id: &str) -> std::io::Result<Option<String>> {
        match self.registration() {
            Some(store) => super::delivery::sender_label(store, pairing_id),
            None => Ok(None),
        }
    }

    pub fn current(&self) -> PairingProgress {
        match &*self.progress.borrow() {
            Progress::Display(progress) => progress.clone(),
            Progress::Waiting(observer) => match observer.qr() {
                Some((code, seconds)) => PairingProgress::Waiting { code, seconds },
                None => pairing_progress(observer.status()),
            },
        }
    }

    pub fn delivery_status(&self) -> DeliveryStatus {
        *self.delivery.borrow()
    }

    pub fn latest_otp(&self) -> Option<Zeroizing<String>> {
        Some(Zeroizing::new(self.inbox.lock().ok()?.latest()?.to_owned()))
    }

    #[cfg(windows)]
    pub(crate) fn worker_finished(&self) -> bool {
        self.worker
            .as_ref()
            .is_none_or(|(_, worker)| worker.is_finished())
    }

    #[cfg(windows)]
    pub(crate) fn retire_credential(mut self) {
        worker::shutdown(self.worker.take(), self.store.as_ref());
        if let Ok(mut inbox) = self.inbox.lock() {
            inbox.revoke();
        }
    }

    pub fn shutdown(mut self) {
        worker::shutdown(self.worker.take(), self.store.as_ref());
    }
}
