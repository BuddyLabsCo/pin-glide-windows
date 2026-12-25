use std::{io, sync::Arc};

use super::{RegistrationSnapshot, RegistrationStatus, RegistrationStore, SenderNameError};
use crate::{Commands, DeliveryStatus, PairingProgress, PairingStart};

/// Read Sender state and submit Sender edits without handling registration material.
#[derive(Clone)]
pub struct ReceiverRegistration {
    store: RegistrationStore,
    commands: Option<Arc<Commands>>,
}

impl ReceiverRegistration {
    pub(crate) fn from(store: RegistrationStore, commands: Arc<Commands>) -> Self {
        Self {
            store,
            commands: Some(commands),
        }
    }

    #[cfg(feature = "test-support")]
    pub fn for_test(store: RegistrationStore) -> Self {
        Self {
            store,
            commands: None,
        }
    }

    pub fn snapshot(&self) -> RegistrationSnapshot {
        if self
            .commands
            .as_ref()
            .is_some_and(|commands| commands.delivery_status() == DeliveryStatus::Revoked)
        {
            return Self::empty_snapshot(RegistrationStatus::Revoked);
        }
        use super::changes::{ReadFailure, malformed_record};
        match self.store.read_committed(RegistrationStore::read_file) {
            Ok(stored) => self.store.snapshot_of(stored),
            Err(ReadFailure::Record(error))
                if malformed_record(&error)
                    && self.store.staged_work().is_ok_and(|(_, pending)| {
                        pending.is_none_or(|pending| !pending.recovering_receiver)
                    }) =>
            {
                Self::empty_snapshot(RegistrationStatus::Malformed)
            }
            Err(_) => Self::empty_snapshot(RegistrationStatus::Unavailable),
        }
    }

    fn empty_snapshot(status: RegistrationStatus) -> RegistrationSnapshot {
        RegistrationSnapshot {
            status,
            pairings: Vec::new(),
        }
    }

    pub fn pairing_action(&self) -> Option<PairingStart> {
        if self
            .commands
            .as_ref()
            .is_some_and(|commands| commands.enrollment_active())
        {
            return Some(PairingStart::PairOrResume);
        }
        match self.snapshot().status {
            RegistrationStatus::Registered => self.reconciled().then_some(PairingStart::AddSender),
            RegistrationStatus::MissingCredential if self.store.recovery_target().is_ok() => {
                Some(PairingStart::RecoverReceiver)
            }
            RegistrationStatus::Unregistered => Some(PairingStart::PairOrResume),
            RegistrationStatus::Unavailable => Some(PairingStart::StartupUnavailable),
            RegistrationStatus::Malformed
                if matches!(
                    self.store.startup(),
                    super::ReceiverStartup::PendingEnrollment { .. }
                ) =>
            {
                Some(PairingStart::PairOrResume)
            }
            RegistrationStatus::MissingCredential
            | RegistrationStatus::Malformed
            | RegistrationStatus::Revoked => Some(PairingStart::Fresh),
        }
    }

    pub fn reconciled(&self) -> bool {
        !self.store.recovery_refresh_pending().unwrap_or(true)
    }

    pub fn pairing_unavailable(
        &self,
        delivery: DeliveryStatus,
        adding: bool,
        progress: &PairingProgress,
    ) -> bool {
        if delivery == DeliveryStatus::Revoked {
            return true;
        }
        match self
            .store
            .receiver_authorization_failure()
            .unwrap_or(delivery)
        {
            DeliveryStatus::Revoked => adding,
            DeliveryStatus::Credential if adding => {
                matches!(progress, PairingProgress::Finished(_))
            }
            DeliveryStatus::Credential => matches!(
                progress,
                PairingProgress::Completed { .. } | PairingProgress::RecoveryConnected
            ),
            _ => false,
        }
    }

    pub fn sender_label(&self, pairing_id: &str) -> io::Result<Option<String>> {
        Ok(self
            .store
            .metadata()?
            .sender_name(pairing_id)
            .map(str::to_owned))
    }

    pub fn rename_sender(&self, pairing_id: &str, name: &[u16]) -> Result<String, SenderNameError> {
        let _admitted = self
            .commands
            .as_ref()
            .map(|commands| commands.lock_sender_edits())
            .transpose()?;
        self.store.rename_sender(pairing_id, name)
    }

    pub fn delete_unreadable_pairing(&self, pairing_id: &str) -> io::Result<()> {
        let _admitted = self
            .commands
            .as_ref()
            .map(|commands| commands.lock_sender_edits())
            .transpose()?;
        self.store.delete_unreadable_pairing(pairing_id)
    }

    #[cfg(feature = "test-support")]
    pub fn stored_startup(&self) -> (crate::ReceptionStartup, Option<PairingStart>) {
        let startup = PairingStart::stored_startup(Some(&self.store));
        (
            startup,
            PairingStart::enrollment_startup(startup).map(|(start, _)| start),
        )
    }
}
