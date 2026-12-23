use std::{
    path::PathBuf,
    sync::{Arc, Mutex},
    thread::JoinHandle,
};

use qrcode::QrCode;
use receiver_core::{
    Command, Core, PairingObserver, PairingStatus,
    delivery::{Inbox, ReceivedSms, Sms},
    pairing::PairingOutcome,
    service::{ClaimedPairing, PairingAttempt},
};
use tokio::sync::{oneshot, watch};
use zeroize::Zeroizing;

use super::{DeliveryStatus, Service};
use crate::storage::{
    PairingReference, RegistrationStore, current_registration, pending_add, registration_at,
};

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
}

#[derive(Clone, Copy)]
pub enum PairingStart {
    ResumePending,
    Fresh,
    Registered,
    AddSender,
}

type SmsReceiver = Arc<dyn Fn(ReceivedSms) + Send + Sync>;

pub(super) struct ProgressUpdates {
    snapshot: watch::Sender<Progress>,
    pub(super) delivery: watch::Sender<DeliveryStatus>,
    notify: Arc<dyn Fn() + Send + Sync>,
    pub(super) unlocked_epoch: fn() -> Option<u64>,
    pub(super) inbox: Arc<Mutex<Inbox>>,
    pub(super) notify_sms: SmsReceiver,
    pub(super) authentication: std::sync::OnceLock<tokio::task::JoinHandle<()>>,
    pub(super) cancel_authentication: watch::Sender<bool>,
}

fn pairing_progress(status: Option<PairingStatus>) -> PairingProgress {
    match status {
        Some(PairingStatus::Confirming) => PairingProgress::Confirming,
        Some(PairingStatus::Finished(outcome)) => PairingProgress::Finished(outcome),
        _ => PairingProgress::Finished(PairingOutcome::Canceled),
    }
}

impl ProgressUpdates {
    pub(super) fn registration_failed(&self, attempt: &PairingAttempt) {
        let outcome = attempt.fail_registration();
        if outcome == PairingOutcome::Canceled {
            self.delivery_status(DeliveryStatus::Unregistered);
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
        let receiver = core.commands.clone();
        worker::spawn(
            connect,
            Arc::new(move || {
                let _ = progress.submit(Command::Refresh);
            }),
            Some(core.registration().clone()),
            start,
            Arc::new(move |message| {
                let _ = receiver.submit(Command::Received(message));
            }),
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
        let status = *self.delivery.borrow();
        if status == DeliveryStatus::Ready
            && let Some(store) = &self.store
        {
            return super::reconnect::connected_status(store);
        }
        status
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

    pub fn shutdown(mut self) {
        worker::shutdown(self.worker.take(), self.store.as_ref());
    }
}

async fn verify_and_save(
    pairing: &mut ClaimedPairing,
    store: Option<&RegistrationStore>,
) -> Result<(), PairingOutcome> {
    let init = pairing.next_relay().await?;
    let (pending, reply) = pairing.begin_confirmation(&init)?;
    pairing.send_relay(reply).await?;
    let reply = pairing.next_relay().await?;
    let key = pending.verify(&reply).map_err(|_| PairingOutcome::Failed)?;
    let session = pairing.session();
    let claim = pairing.claim();
    let reference = PairingReference {
        session_id: &session.session_id,
        receiver_id: &session.receiver_id,
        pairing_id: &claim.pairing_id,
        sender_id: &claim.sender_id,
    };
    let store = store.ok_or(PairingOutcome::Failed)?;
    let adding_sender = session.adding_sender();
    store
        .commit_provisional(&reference, key.as_bytes(), adding_sender)
        .map_err(|_| PairingOutcome::Failed)?;
    if adding_sender {
        pending_add::track_pending_add(store, &reference);
    }
    Ok(())
}
