use std::{path::PathBuf, sync::Arc};

use qrcode::QrCode;
use receiver_core::{
    Core, PairingSettings,
    delivery::{ReceivedSms, Sms},
    pairing::PairingOutcome,
};
use zeroize::Zeroizing;

use super::{DeliveryStatus, Service, connectivity_source, test_code};
use crate::storage::{RegistrationStore, current_registration, registration_at};

pub use receiver_core::PairingStart;

#[cfg(test)]
pub(crate) mod tests;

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

pub struct PairingOperation {
    operation: Option<receiver_core::PairingOperation>,
    standalone_core: Option<Arc<Core>>,
    store: Option<RegistrationStore>,
    #[cfg(windows)]
    pub(crate) recovering_receiver: bool,
    failure: PairingOutcome,
    #[cfg(windows)]
    start: PairingStart,
    delivery: DeliveryStatus,
}

pub(crate) fn pairing_settings(unlocked_epoch: fn() -> Option<u64>) -> PairingSettings {
    PairingSettings {
        connectivity: connectivity_source().clone(),
        unlocked_epoch,
        test_code,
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
        Self::spawn(connect, notify, Some(registration_at(path)), start, drop)
    }

    pub fn start_receiving_with_registration(
        connect: impl FnOnce() -> Option<Service> + Send + 'static,
        path: PathBuf,
        receive: impl Fn(Sms) + Send + Sync + 'static,
    ) -> Self {
        Self::standalone(
            connect,
            || {},
            Some(registration_at(path)),
            PairingStart::Registered,
            Arc::new(move |message| receive(message.original.into())),
            || Some(0),
        )
    }

    pub fn start_on(
        core: &Arc<Core>,
        unlocked_epoch: fn() -> Option<u64>,
        connect: impl FnOnce() -> Option<Service> + Send + 'static,
        start: PairingStart,
    ) -> Self {
        Self::from_core(
            None,
            Some(core.registration().clone()),
            start,
            core.start_host_pairing(connect, start, pairing_settings(unlocked_epoch), None)
                .ok(),
        )
    }

    #[cfg(windows)]
    pub(crate) fn managed(core: &Core, service: Option<Service>, start: PairingStart) -> Self {
        let operation = if start == PairingStart::ResumePending {
            core.enrollment_operation()
        } else {
            None
        };
        let operation = operation.or_else(|| {
            core.start_pairing(
                service,
                start,
                pairing_settings(crate::platform::popup_epoch),
            )
            .ok()
        });
        Self::from_core(None, Some(core.registration().clone()), start, operation)
    }

    #[cfg(windows)]
    pub(crate) fn enrollment_active(&self) -> bool {
        !matches!(
            self.start,
            PairingStart::AddSender | PairingStart::Registered
        ) && !matches!(
            self.current(),
            PairingProgress::Finished(_)
                | PairingProgress::Completed { .. }
                | PairingProgress::RecoveryConnected
        )
    }

    #[cfg(windows)]
    pub(crate) fn is_startup(&self) -> bool {
        matches!(
            self.start,
            PairingStart::StartupUnavailable
                | PairingStart::ResumePending
                | PairingStart::PairOrResume
        )
    }

    #[cfg(windows)]
    pub(crate) fn is_standalone(&self) -> bool {
        self.standalone_core.is_some()
    }

    #[cfg(windows)]
    pub(crate) fn refresh(&self, core: &Core, service: Option<Service>) -> Option<Self> {
        let Some(previous) = &self.operation else {
            return Some(Self::managed(core, service, self.start));
        };
        let operation = core
            .refresh_pairing(
                previous,
                service,
                pairing_settings(crate::platform::popup_epoch),
            )
            .ok()?;
        Some(Self::from_core(
            None,
            self.store.clone(),
            self.start,
            Some(operation),
        ))
    }

    pub(crate) fn spawn(
        connect: impl FnOnce() -> Option<Service> + Send + 'static,
        notify: fn(),
        store: Option<RegistrationStore>,
        start: PairingStart,
        notify_sms: fn(ReceivedSms),
    ) -> Self {
        Self::standalone(
            connect,
            notify,
            store,
            start,
            Arc::new(notify_sms),
            #[cfg(windows)]
            crate::platform::popup_epoch,
            #[cfg(not(windows))]
            || Some(0),
        )
    }

    fn standalone(
        connect: impl FnOnce() -> Option<Service> + Send + 'static,
        notify: fn(),
        store: Option<RegistrationStore>,
        start: PairingStart,
        receive: Arc<dyn Fn(ReceivedSms) + Send + Sync>,
        unlocked_epoch: fn() -> Option<u64>,
    ) -> Self {
        let core = store
            .clone()
            .and_then(|store| Core::start_with_registration(store, true, notify).ok())
            .map(Arc::new);
        let operation = core.as_ref().and_then(|core| {
            core.start_host_pairing(
                connect,
                start,
                pairing_settings(unlocked_epoch),
                Some(receive),
            )
            .ok()
        });
        if operation.is_none() {
            notify();
        }
        Self::from_core(core, store, start, operation)
    }

    fn from_core(
        core: Option<Arc<Core>>,
        store: Option<RegistrationStore>,
        start: PairingStart,
        operation: Option<receiver_core::PairingOperation>,
    ) -> Self {
        let failure = if matches!(
            start,
            PairingStart::ResumePending | PairingStart::StartupUnavailable
        ) {
            PairingOutcome::EnrollmentUnavailable
        } else {
            PairingOutcome::CreateFailed
        };
        let delivery = if start == PairingStart::Registered && store.is_none() {
            DeliveryStatus::MissingCredential
        } else {
            DeliveryStatus::Unconfigured
        };
        Self {
            #[cfg(windows)]
            recovering_receiver: operation
                .as_ref()
                .map_or(start == PairingStart::RecoverReceiver, |operation| {
                    operation.recovering_receiver
                }),
            #[cfg(windows)]
            start,
            operation,
            standalone_core: core,
            store,
            failure,
            delivery,
        }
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
        use receiver_core::PairingProgress as Progress;

        self.drain_standalone_events();

        let Some(operation) = &self.operation else {
            return PairingProgress::Finished(self.failure);
        };
        match operation.progress() {
            Progress::Preparing => PairingProgress::Preparing,
            Progress::Waiting { .. } => match operation.qr() {
                Some((code, seconds)) => PairingProgress::Waiting { code, seconds },
                None => PairingProgress::Preparing,
            },
            Progress::Confirming => PairingProgress::Confirming,
            Progress::CredentialReady => PairingProgress::CredentialReady,
            Progress::Checking => PairingProgress::Checking,
            Progress::Connecting => PairingProgress::Connecting,
            Progress::Completed { pairing_id } => PairingProgress::Completed { pairing_id },
            Progress::RecoveryConnected => PairingProgress::RecoveryConnected,
            Progress::Finished(outcome) => PairingProgress::Finished(outcome),
        }
    }

    pub fn delivery_status(&self) -> DeliveryStatus {
        self.drain_standalone_events();
        self.operation.as_ref().map_or(
            self.delivery,
            receiver_core::PairingOperation::delivery_status,
        )
    }

    fn drain_standalone_events(&self) {
        if let Some(core) = &self.standalone_core {
            while core.next_event().is_some() {}
        }
    }

    pub fn latest_otp(&self) -> Option<Zeroizing<String>> {
        self.operation.as_ref()?.latest_otp()
    }

    #[cfg(all(test, windows))]
    pub(crate) fn worker_finished(&self) -> bool {
        self.operation
            .as_ref()
            .is_none_or(receiver_core::PairingOperation::worker_finished)
    }

    pub fn shutdown(self) {
        if let Some(operation) = self.operation {
            operation.shutdown();
        }
        if let Some(store) = &self.store {
            store.flush_cleanup_on_shutdown();
        }
    }
}
