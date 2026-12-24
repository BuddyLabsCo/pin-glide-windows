#[cfg(feature = "test-support")]
use std::path::PathBuf;
use std::sync::Arc;

use qrcode::QrCode;
use receiver_core::{Core, PairingOutcome, PairingSettings, ReceiverRegistration};
#[cfg(feature = "test-support")]
use zeroize::Zeroizing;

use super::{DeliveryStatus, Service, connectivity_source, test_code};
#[cfg(feature = "test-support")]
use crate::storage::{RegistrationStore, current_registration, registration_at};
#[cfg(feature = "test-support")]
use receiver_core::{ReceivedSms, Sms};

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
    #[cfg(feature = "test-support")]
    standalone_core: Option<Arc<Core>>,
    #[cfg(feature = "test-support")]
    scoped: bool,
    store: Option<ReceiverRegistration>,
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
    #[cfg(feature = "test-support")]
    pub fn start(
        connect: impl FnOnce() -> Option<Service> + Send + 'static,
        notify: fn(),
        start: PairingStart,
    ) -> Self {
        Self::start_receiving(connect, notify, start, drop)
    }

    #[cfg(feature = "test-support")]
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

    #[cfg(feature = "test-support")]
    pub fn start_with_registration(
        connect: impl FnOnce() -> Option<Service> + Send + 'static,
        notify: fn(),
        path: PathBuf,
        start: PairingStart,
    ) -> Self {
        Self::spawn(connect, notify, Some(registration_at(path)), start, drop)
    }

    #[cfg(feature = "test-support")]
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

    #[cfg(feature = "test-support")]
    pub fn start_on(
        core: &Arc<Core>,
        unlocked_epoch: fn() -> Option<u64>,
        connect: impl FnOnce() -> Option<Service> + Send + 'static,
        start: PairingStart,
    ) -> Self {
        let mut adapter = Self::from_core(
            None,
            Some(core.receiver_registration()),
            start,
            core.start_host_pairing(connect, start, pairing_settings(unlocked_epoch), None)
                .ok(),
        );
        adapter.scoped = true;
        adapter
    }

    #[cfg(windows)]
    #[cfg(not(feature = "test-support"))]
    pub(crate) fn failed(start: PairingStart) -> Self {
        Self::from_core(None, None, start, None)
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
        Self::from_core(None, Some(core.receiver_registration()), start, operation)
    }

    #[cfg(windows)]
    pub(crate) fn enrollment_active(&self) -> bool {
        self.operation
            .as_ref()
            .is_some_and(receiver_core::PairingOperation::enrollment_active)
    }

    #[cfg(windows)]
    pub(crate) fn startup(
        core: &Core,
        service: Option<Service>,
    ) -> std::io::Result<(receiver_core::ReceptionStartup, Option<Self>)> {
        let (startup, operation) =
            core.start_receiver(service, pairing_settings(crate::platform::popup_epoch))?;
        let operation = operation.map(|operation| {
            let start = if startup == receiver_core::ReceptionStartup::Unavailable {
                PairingStart::StartupUnavailable
            } else {
                PairingStart::ResumePending
            };
            Self::from_core(
                None,
                Some(core.receiver_registration()),
                start,
                Some(operation),
            )
        });
        Ok((startup, operation))
    }

    #[cfg(windows)]
    pub(crate) fn unavailable(&self) -> bool {
        let (Some(operation), Some(store)) = (&self.operation, &self.store) else {
            return false;
        };
        store.pairing_unavailable(
            operation.delivery_status(),
            operation.adding_sender(),
            &operation.progress(),
        )
    }

    #[cfg(windows)]
    pub(crate) fn is_standalone(&self) -> bool {
        #[cfg(feature = "test-support")]
        return self.standalone_core.is_some();
        #[cfg(not(feature = "test-support"))]
        false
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
            .ok()??;
        Some(Self::from_core(
            None,
            self.store.clone(),
            self.start,
            Some(operation),
        ))
    }

    #[cfg(feature = "test-support")]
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

    #[cfg(feature = "test-support")]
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
        let registration = core
            .as_ref()
            .map(|core| core.receiver_registration())
            .or_else(|| store.map(ReceiverRegistration::for_test));
        Self::from_core(core, registration, start, operation)
    }

    fn from_core(
        _core: Option<Arc<Core>>,
        store: Option<ReceiverRegistration>,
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
        #[cfg(feature = "test-support")]
        let delivery = if start == PairingStart::Registered && store.is_none() {
            DeliveryStatus::MissingCredential
        } else {
            DeliveryStatus::Unconfigured
        };
        #[cfg(not(feature = "test-support"))]
        let delivery = DeliveryStatus::Unconfigured;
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
            #[cfg(feature = "test-support")]
            standalone_core: _core,
            #[cfg(feature = "test-support")]
            scoped: false,
            store,
            failure,
            delivery,
        }
    }

    #[cfg(windows)]
    pub(crate) fn registration(&self) -> Option<&ReceiverRegistration> {
        self.store.as_ref()
    }

    #[cfg(windows)]
    pub fn sender_label(&self, pairing_id: &str) -> std::io::Result<Option<String>> {
        match self.registration() {
            Some(store) => store.sender_label(pairing_id),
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
        #[cfg(feature = "test-support")]
        if let Some(core) = &self.standalone_core {
            while core.next_event().is_some() {}
        }
    }

    #[cfg(feature = "test-support")]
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
        #[cfg(feature = "test-support")]
        if let Some(core) = self.standalone_core {
            core.stop();
            return;
        }
        if let Some(operation) = self.operation {
            #[cfg(feature = "test-support")]
            if self.scoped {
                operation.shutdown();
                return;
            }
            if operation.adding_sender() {
                operation.cancel();
            }
        }
    }
}
