use std::io;

use zeroize::Zeroizing;

use super::{Cleanup, Registration, RegistrationStore};

#[derive(PartialEq, Eq)]
pub(crate) struct ModelAuthority(pub(super) Vec<u8>, pub(super) Vec<u8>);

#[derive(Clone)]
pub struct ReceiverCredential {
    receiver_id: String,
    pub(crate) token: Zeroizing<String>,
    saved: Option<SavedCredential>,
}

#[derive(Clone)]
struct SavedCredential {
    store: RegistrationStore,
    protected: Vec<u8>,
    issued: bool,
    recovery_refresh_pending: bool,
}

pub(crate) struct CredentialRejection {
    store: RegistrationStore,
    event: Cleanup,
}

impl CredentialRejection {
    pub(crate) fn reject(self) {
        self.store.record_cleanup(self.event);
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

    pub(crate) fn committed_authority(&self, credential: &ReceiverCredential) -> io::Result<bool> {
        Ok(credential.authorizes(&self.read()?))
    }

    pub(crate) fn has_model_receiver(&self, credential: &ReceiverCredential) -> bool {
        self.read().is_ok_and(|registration| {
            credential.authorizes(&registration)
                && !registration.recovery_refresh_pending
                && !registration.active_pairings.is_empty()
        })
    }

    pub(crate) fn model_authority(
        &self,
        receiver_id: &str,
        pairing_id: &str,
        sender_id: &str,
    ) -> Option<ModelAuthority> {
        #[cfg(test)]
        if let Some(pause) = &self.before_model_authority {
            pause();
        }
        let mut stored = self.read().ok()?;
        if stored.recovery_refresh_pending
            || stored.authorization_failure().is_some()
            || stored.receiver_id.as_deref() != Some(receiver_id)
        {
            return None;
        }
        let token = stored
            .protected_receiver_token
            .filter(|token| !token.is_empty())?;
        let pairing = stored.active_pairings.remove(pairing_id)?;
        (pairing.sender_id == sender_id).then_some(ModelAuthority(token, pairing.protected_key))
    }
}

impl ReceiverCredential {
    pub(super) fn recover(
        store: &RegistrationStore,
        receiver_id: &str,
        protected: &[u8],
        issued: bool,
        recovery_refresh_pending: bool,
    ) -> io::Result<Self> {
        let bytes = (store.storage.unprotect)(protected)?;
        let token = std::str::from_utf8(&bytes).map_err(io::Error::other)?;
        let mut credential = Self::new(receiver_id, token)?;
        credential.saved = Some(SavedCredential {
            store: store.clone(),
            protected: protected.to_vec(),
            issued,
            recovery_refresh_pending,
        });
        Ok(credential)
    }

    pub fn new(receiver_id: &str, token: &str) -> io::Result<Self> {
        if receiver_id.is_empty() || token.is_empty() {
            return Err(io::ErrorKind::InvalidData.into());
        }
        Ok(Self {
            receiver_id: receiver_id.into(),
            token: Zeroizing::new(token.into()),
            saved: None,
        })
    }

    pub fn receiver_id(&self) -> &str {
        &self.receiver_id
    }

    pub(crate) fn store(&self) -> Option<&RegistrationStore> {
        self.saved.as_ref().map(|saved| &saved.store)
    }

    pub(crate) fn recovery_refresh_pending(&self) -> bool {
        self.saved.as_ref().is_some_and(|saved| {
            saved.recovery_refresh_pending && saved.store.recovery_refresh_pending().unwrap_or(true)
        })
    }

    pub(crate) fn authorizes_model(&self, authority: &ModelAuthority) -> bool {
        self.saved
            .as_ref()
            .is_some_and(|saved| saved.protected == authority.0)
    }

    pub(super) fn authorizes(&self, registration: &Registration) -> bool {
        self.saved.as_ref().is_some_and(|saved| {
            registration.receiver_id.as_ref() == Some(&self.receiver_id)
                && registration.protected_receiver_token.as_ref() == Some(&saved.protected)
                && registration.authorization_failure().is_none()
        })
    }

    pub(crate) fn is_unavailable(&self) -> io::Result<bool> {
        let Some(SavedCredential {
            store,
            protected,
            issued,
            ..
        }) = &self.saved
        else {
            return Ok(false);
        };
        match store.read() {
            Ok(registration)
                if registration.receiver_id.as_ref() == Some(&self.receiver_id)
                    && registration.protected_receiver_token.as_ref() == Some(protected) =>
            {
                return Ok(registration.receiver_credential_rejected);
            }
            Err(error)
                if !issued
                    || !matches!(
                        error.kind(),
                        io::ErrorKind::InvalidData | io::ErrorKind::UnexpectedEof
                    ) =>
            {
                return Err(error);
            }
            _ => {}
        }
        Ok(!issued || !store.enrollment()?.is_some_and(|entry| {
            entry.receiver_id == self.receiver_id
                && matches!(entry.phase, crate::pairing::EnrollmentPhase::Issued(blob) if blob == *protected)
        }))
    }

    pub(crate) fn reject(&self) {
        if let Some(rejection) = self.rejection() {
            rejection.reject();
        }
    }

    pub(crate) fn rejection(&self) -> Option<CredentialRejection> {
        let saved = self.saved.as_ref()?;
        Some(CredentialRejection {
            store: saved.store.clone(),
            event: Cleanup::CredentialRejected {
                receiver_id: self.receiver_id.clone(),
                protected_token: saved.protected.clone(),
            },
        })
    }
}
