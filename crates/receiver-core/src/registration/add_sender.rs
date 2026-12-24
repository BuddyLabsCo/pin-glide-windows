use std::io;

use super::{
    PairingReference, ProtectedPairing, ProvisionalPairing, Registration, RegistrationStore,
    pending_add,
};

impl RegistrationStore {
    pub(super) fn stage_add_sender(
        &self,
        reference: &PairingReference<'_>,
        pairing: ProvisionalPairing,
    ) -> io::Result<()> {
        self.update(
            |next| {
                if next.enrollment.is_some() {
                    return Err(io::ErrorKind::AlreadyExists.into());
                }
                next.validate_add_sender(&pairing)?;
                next.provisional_pairing = Some(pairing);
                Ok(())
            },
            |committed, ()| {
                pending_add::track_pending_add(self, reference);
                self.refresh_pairing_watch(committed, reference.receiver_id, None);
            },
        )
    }

    pub fn finish_add_sender(
        &self,
        session_id: &str,
        receiver_id: &str,
        completed: bool,
    ) -> io::Result<Option<String>> {
        let (pairing_id, _) = self.update(
            |next| next.finish_add_sender(session_id, receiver_id, completed),
            |committed, (pairing_id, replaced)| {
                self.refresh_pairing_watch(committed, receiver_id, replaced.as_deref());
                pending_add::finish_pending_add(self, session_id, pairing_id.is_some());
                if pairing_id.is_some() {
                    self.changed();
                }
            },
        )?;
        Ok(pairing_id)
    }
}

impl Registration {
    fn validate_add_sender(&self, pairing: &ProvisionalPairing) -> io::Result<()> {
        if self.receiver_id.as_ref() != Some(&pairing.receiver_id)
            || self.protected_receiver_token.is_none()
        {
            return Err(io::ErrorKind::NotFound.into());
        }
        if self.active_pairings.contains_key(&pairing.pairing_id) {
            return Err(io::ErrorKind::AlreadyExists.into());
        }
        Ok(())
    }

    fn finish_add_sender(
        &mut self,
        session_id: &str,
        receiver_id: &str,
        completed: bool,
    ) -> io::Result<(Option<String>, Option<String>)> {
        if self.enrollment.is_some() {
            return Err(io::ErrorKind::AlreadyExists.into());
        }
        let pairing = self
            .provisional_pairing
            .take()
            .filter(|pairing| {
                pairing.session_id == session_id && pairing.receiver_id == receiver_id
            })
            .ok_or(io::ErrorKind::NotFound)?;
        if !completed {
            return Ok((None, None));
        }
        self.validate_add_sender(&pairing)?;
        let replaced = self
            .active_pairings
            .iter()
            .find_map(|(id, active)| (active.sender_id == pairing.sender_id).then(|| id.clone()));
        let name = replaced
            .as_ref()
            .and_then(|id| self.active_pairings.remove(id))
            .and_then(|active| active.name)
            .unwrap_or_else(|| self.first_available_name());
        self.active_pairings.insert(
            pairing.pairing_id.clone(),
            ProtectedPairing {
                sender_id: pairing.sender_id,
                protected_key: pairing.protected_key,
                name: Some(name),
            },
        );
        Ok((Some(pairing.pairing_id), replaced))
    }
}
