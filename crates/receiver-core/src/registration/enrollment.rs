use std::{fs, io, path::Path, time::SystemTime};

use serde::{Deserialize, Serialize};

use crate::{
    pairing::{EnrollmentEvent, EnrollmentPhase, PairingOutcome},
    service::{Redemption, Service},
};

use super::{
    Cleanup, ProtectedPairing, ProvisionalPairing, ReceiverCredential, Registration,
    RegistrationStore, registration_writer, remove_file_if_present, replace_json,
};

#[derive(Clone, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Enrollment {
    pub origin: String,
    pub session_id: String,
    pub receiver_id: String,
    pub operation_id: String,
    pub expires_at: SystemTime,
    pub phase: EnrollmentPhase<Vec<u8>>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub recovering_receiver: bool,
}

impl Enrollment {
    pub fn new(
        origin: String,
        session_id: String,
        receiver_id: String,
        operation_id: String,
        expires_at: SystemTime,
        protected_token: Vec<u8>,
    ) -> Self {
        Self {
            origin,
            session_id,
            receiver_id,
            operation_id,
            expires_at,
            phase: EnrollmentPhase::Attempt0(protected_token),
            recovering_receiver: false,
        }
    }

    pub fn issued_credential(&self, store: &RegistrationStore) -> io::Result<ReceiverCredential> {
        let EnrollmentPhase::Issued(blob) = &self.phase else {
            return Err(io::ErrorKind::InvalidData.into());
        };
        ReceiverCredential::recover(
            store,
            &self.receiver_id,
            blob,
            true,
            self.recovering_receiver,
        )
    }

    pub async fn redeem(
        &self,
        service: &Service,
        store: &RegistrationStore,
    ) -> Result<EnrollmentEvent<Vec<u8>>, PairingOutcome> {
        if !self.phase.can_redeem_at(SystemTime::now(), self.expires_at)
            || self.origin != service.origin()
        {
            return Ok(EnrollmentEvent::Rejected);
        }
        let (attempt, blob) = match &self.phase {
            EnrollmentPhase::Attempt0(blob) => (0, blob),
            EnrollmentPhase::Attempt1(blob) => (1, blob),
            EnrollmentPhase::Issued(_) => return Ok(EnrollmentEvent::Rejected),
        };
        let Ok(bytes) = (store.storage.unprotect)(blob) else {
            return Ok(EnrollmentEvent::Rejected);
        };
        let Ok(token) = std::str::from_utf8(&bytes) else {
            return Ok(EnrollmentEvent::Rejected);
        };
        service
            .redeem(
                Redemption {
                    session_id: &self.session_id,
                    receiver_id: &self.receiver_id,
                    token,
                    operation_id: &self.operation_id,
                    attempt,
                },
                &store.storage,
            )
            .await
    }

    pub(super) fn matches_staging(&self, pairing: Option<&ProvisionalPairing>) -> bool {
        match pairing {
            Some(pairing) => {
                !self.recovering_receiver
                    && pairing.session_id == self.session_id
                    && pairing.receiver_id == self.receiver_id
            }
            None => self.recovering_receiver,
        }
    }
}

impl RegistrationStore {
    pub fn recovery_target(&self) -> io::Result<String> {
        let active = self.read()?;
        if active.receiver_revoked || active.credential(self).is_ok() {
            return Err(io::ErrorKind::PermissionDenied.into());
        }
        active
            .receiver_id
            .filter(|id| crate::pairing::valid_id(id))
            .ok_or(io::ErrorKind::NotFound.into())
    }

    pub(crate) fn retained_pairing_ids(&self, receiver_id: &str) -> io::Result<Vec<String>> {
        let active = self.read()?;
        if !active.is_recovery_target(receiver_id) {
            return Err(io::ErrorKind::PermissionDenied.into());
        }
        Ok(active
            .active_pairings
            .iter()
            .filter(|(id, pairing)| {
                crate::delivery::usable_correlation(id)
                    && crate::delivery::usable_correlation(&pairing.sender_id)
                    && pairing.key(&self.storage).is_some()
            })
            .map(|(id, _)| id.clone())
            .collect())
    }

    pub fn recovery_refresh_pending(&self) -> io::Result<bool> {
        Ok(self.read()?.recovery_refresh_pending)
    }

    pub(super) fn enrollment_path(&self) -> std::path::PathBuf {
        self.path.with_extension("pending.json")
    }

    pub(super) fn stage_enrollment_key(&self, pairing: ProvisionalPairing) -> io::Result<()> {
        let _writer = registration_writer()?;
        if self.enrollment()?.is_some() {
            return Err(io::ErrorKind::AlreadyExists.into());
        }
        replace_json(
            &self.enrollment_path(),
            &Registration {
                provisional_pairing: Some(pairing),
                ..Registration::default()
            },
        )
    }

    pub fn discard_enrollment_key(&self, session_id: &str) -> io::Result<()> {
        let _writer = registration_writer()?;
        let path = self.enrollment_path();
        let staged = Self::read_file(&path)?;
        if staged.enrollment.is_none()
            && staged
                .provisional_pairing
                .is_some_and(|pairing| pairing.session_id == session_id)
        {
            remove_file_if_present(&path)?;
        }
        Ok(())
    }

    fn staged_enrollment(&self) -> io::Result<Registration> {
        self.read_with_cleanup(&self.enrollment_path(), |staged, cleanup| {
            if staged.enrollment_invalidated_by(&cleanup) {
                *staged = Registration::default();
            }
        })
    }

    pub fn has_pending_enrollment(&self) -> bool {
        self.enrollment().is_ok_and(|entry| entry.is_some())
    }

    /// Read pending work, including staged replacement of a malformed committed record.
    pub fn enrollment(&self) -> io::Result<Option<Enrollment>> {
        self.read_enrollment(true).map(|(pending, _)| pending)
    }

    pub(crate) fn resumable_enrollment(&self) -> io::Result<Option<Enrollment>> {
        self.read_enrollment(false).map(|(pending, _)| pending)
    }

    pub(super) fn read_enrollment(
        &self,
        replacing: bool,
    ) -> io::Result<(Option<Enrollment>, Registration)> {
        let staged = self.staged_enrollment()?;
        let active = self.read_for_enrollment(replacing)?;
        Ok((self.pending_from(&staged, &active)?, active))
    }

    fn read_for_enrollment(&self, replacing: bool) -> io::Result<Registration> {
        match self.read() {
            Err(error)
                if replacing
                    && matches!(
                        error.kind(),
                        io::ErrorKind::InvalidData | io::ErrorKind::UnexpectedEof
                    ) =>
            {
                Ok(Registration::default())
            }
            result => result,
        }
    }

    fn pending_from(
        &self,
        staged: &Registration,
        active: &Registration,
    ) -> io::Result<Option<Enrollment>> {
        if let Some(pending) = staged.checked_enrollment(&self.enrollment_path())? {
            let promoted = active.receiver_id.as_ref() == Some(&pending.receiver_id)
                && matches!(&pending.phase, EnrollmentPhase::Issued(token)
                    if active.protected_receiver_token.as_ref() == Some(token));
            Ok((!promoted).then_some(pending))
        } else if staged.provisional_pairing.is_none() {
            active.checked_enrollment(&self.path)
        } else {
            Ok(None)
        }
    }

    /// Save an initial attempt or a transition from the supplied enrollment snapshot.
    pub fn save_enrollment(
        &self,
        expected: &Enrollment,
        phase: &EnrollmentPhase<Vec<u8>>,
    ) -> io::Result<()> {
        self.save_enrollment_phase(expected, phase, false)
    }

    pub fn save_resumed_enrollment(
        &self,
        expected: &Enrollment,
        phase: &EnrollmentPhase<Vec<u8>>,
    ) -> io::Result<()> {
        self.save_enrollment_phase(expected, phase, true)
    }

    fn save_enrollment_phase(
        &self,
        expected: &Enrollment,
        phase: &EnrollmentPhase<Vec<u8>>,
        resuming: bool,
    ) -> io::Result<()> {
        let _writer = registration_writer()?;
        let mut staged = self.staged_enrollment()?;
        let active = self.read_for_enrollment(!resuming && !expected.recovering_receiver)?;
        if resuming && self.pending_from(&staged, &active)?.as_ref() != Some(expected) {
            return Err(io::ErrorKind::NotFound.into());
        }
        if expected.recovering_receiver {
            if !active.is_recovery_target(&expected.receiver_id) {
                return Err(io::ErrorKind::PermissionDenied.into());
            }
            // The current pairing attempt replaces staging abandoned before enrollment was saved.
            if staged.enrollment.is_none() {
                staged.provisional_pairing = None;
            }
        }
        let (mut registration, path) =
            if expected.recovering_receiver || staged.provisional_pairing.is_some() {
                (staged, self.enrollment_path())
            } else {
                (active, self.path.clone())
            };
        if rejected(&path, &expected.operation_id)? {
            return Err(io::ErrorKind::InvalidData.into());
        }
        if registration.save_enrollment(expected, phase)? {
            replace_json(&path, &registration)?;
        }
        Ok(())
    }

    pub fn finish_enrollment(
        &self,
        operation_id: &str,
        completed: bool,
    ) -> io::Result<Option<String>> {
        self.finish_enrollment_phase(operation_id, completed, false)
    }

    pub fn finish_resumed_enrollment(
        &self,
        operation_id: &str,
        completed: bool,
    ) -> io::Result<Option<String>> {
        self.finish_enrollment_phase(operation_id, completed, true)
    }

    fn finish_enrollment_phase(
        &self,
        operation_id: &str,
        completed: bool,
        resuming: bool,
    ) -> io::Result<Option<String>> {
        let _writer = registration_writer()?;
        let resumed = resuming.then(|| self.read()).transpose()?;
        let path = self.enrollment_path();
        let mut staged = if completed {
            self.staged_enrollment()?
        } else {
            RegistrationStore::read_file(&path)?
        };
        if staged.enrollment.is_some() {
            let (enrollment, pairing) = staged.take_enrollment(operation_id)?;
            if !completed {
                let recorded = remember_rejection(&path, operation_id);
                remove_file_if_present(&path).or(recorded)?;
                return Ok(None);
            }
            if rejected(&path, operation_id)? {
                return Err(io::ErrorKind::InvalidData.into());
            }
            let mut active = match resumed {
                Some(active) => active,
                None => self.read_for_enrollment(!enrollment.recovering_receiver)?,
            };
            let pairing_id = active.promote(enrollment, pairing)?;
            replace_json(&self.path, &active)?;
            if active.recovery_refresh_pending
                && let Some(receiver_id) = &active.receiver_id
            {
                self.refresh_pairing_watch(&active, receiver_id, []);
            }
            self.changed();
            let _ = remove_file_if_present(&path);
            return Ok(pairing_id);
        }
        if !completed {
            // The credential cleanup overlay can hide the issued legacy attempt.
            Self::read_file(&self.path)?.take_enrollment(operation_id)?;
            let recorded = remember_rejection(&self.path, operation_id);
            let cleaned = self.read().and_then(|mut active| {
                if active.enrollment.is_some() {
                    active.take_enrollment(operation_id)?;
                }
                replace_json(&self.path, &active)
            });
            if cleaned.is_ok() {
                self.changed();
            }
            cleaned.or(recorded)?;
            return Ok(None);
        }
        let mut active = self.read()?;
        let (enrollment, pairing) = active.take_enrollment(operation_id)?;
        if rejected(&self.path, operation_id)? {
            return Err(io::ErrorKind::InvalidData.into());
        }
        let pairing_id = active.promote(enrollment, pairing)?;
        replace_json(&self.path, &active)?;
        self.changed();
        Ok(pairing_id)
    }
}

pub(super) fn remember_rejection(path: &Path, operation_id: &str) -> io::Result<()> {
    if !rejected(path, operation_id)? {
        replace_json(&path.with_extension("rejected.json"), &operation_id)?;
    }
    Ok(())
}

fn rejected(path: &Path, operation_id: &str) -> io::Result<bool> {
    match fs::read(path.with_extension("rejected.json")) {
        Ok(bytes) => Ok(serde_json::from_slice::<String>(&bytes)? == operation_id),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(false),
        Err(error) => Err(error),
    }
}

impl Registration {
    fn is_recovery_target(&self, receiver_id: &str) -> bool {
        !self.receiver_revoked && self.receiver_id.as_deref() == Some(receiver_id)
    }

    pub(super) fn enrollment_invalidated_by(&self, cleanup: &[Cleanup]) -> bool {
        cleanup.iter().any(|event| {
            self.provisional_pairing
                .as_ref()
                .is_some_and(|pairing| event.revokes(&pairing.receiver_id))
                || self.enrollment.as_ref().is_some_and(|entry| {
                    event.revokes(&entry.receiver_id) || event.rejects_enrollment(entry)
                })
        })
    }

    pub(super) fn checked_enrollment(&self, path: &Path) -> io::Result<Option<Enrollment>> {
        let Some(enrollment) = &self.enrollment else {
            return Ok(None);
        };
        if !enrollment.matches_staging(self.provisional_pairing.as_ref()) {
            return Err(io::ErrorKind::InvalidData.into());
        }
        Ok((!rejected(path, &enrollment.operation_id)?).then(|| enrollment.clone()))
    }

    fn save_enrollment(
        &mut self,
        expected: &Enrollment,
        phase: &EnrollmentPhase<Vec<u8>>,
    ) -> io::Result<bool> {
        if !expected.matches_staging(self.provisional_pairing.as_ref()) {
            return Err(io::ErrorKind::InvalidData.into());
        }
        let next = Enrollment {
            phase: phase.clone(),
            ..expected.clone()
        };
        let permitted = match &self.enrollment {
            Some(stored) if stored == &next => return Ok(false),
            Some(stored) => {
                stored == expected && phase.can_save_after(Some(&stored.phase), stored.expires_at)
            }
            None => &expected.phase == phase && phase.can_save_after(None, expected.expires_at),
        };
        if !permitted {
            return Err(io::ErrorKind::InvalidData.into());
        }
        self.version = super::CURRENT_VERSION;
        self.enrollment = Some(next);
        Ok(true)
    }

    fn take_enrollment(
        &mut self,
        operation_id: &str,
    ) -> io::Result<(Enrollment, Option<ProvisionalPairing>)> {
        let enrollment = self
            .enrollment
            .take()
            .filter(|pending| pending.operation_id == operation_id)
            .ok_or(io::ErrorKind::InvalidData)?;
        if !enrollment.matches_staging(self.provisional_pairing.as_ref()) {
            return Err(io::ErrorKind::InvalidData.into());
        }
        Ok((enrollment, self.provisional_pairing.take()))
    }

    fn promote(
        &mut self,
        enrollment: Enrollment,
        pairing: Option<ProvisionalPairing>,
    ) -> io::Result<Option<String>> {
        let EnrollmentPhase::Issued(token) = enrollment.phase else {
            return Err(io::ErrorKind::InvalidData.into());
        };
        if enrollment.recovering_receiver && !self.is_recovery_target(&enrollment.receiver_id) {
            return Err(io::ErrorKind::PermissionDenied.into());
        }
        if self.receiver_id.as_ref() != Some(&enrollment.receiver_id) {
            self.active_pairings.clear();
        }
        self.version = super::CURRENT_VERSION;
        self.receiver_id = Some(enrollment.receiver_id);
        self.protected_receiver_token = Some(token);
        self.receiver_revoked = false;
        self.receiver_credential_rejected = false;
        self.recovery_refresh_pending = enrollment.recovering_receiver;
        self.provisional_pairing = None;
        self.enrollment = None;
        let Some(pairing) = pairing else {
            return Ok(None);
        };
        let name = self
            .active_pairings
            .get(&pairing.pairing_id)
            .and_then(|stored| stored.name.clone())
            .unwrap_or_else(|| self.first_available_name());
        self.active_pairings.insert(
            pairing.pairing_id.clone(),
            ProtectedPairing {
                sender_id: pairing.sender_id,
                protected_key: pairing.protected_key,
                name: Some(name),
            },
        );
        Ok(Some(pairing.pairing_id))
    }
}
