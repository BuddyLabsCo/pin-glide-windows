use std::io;

use super::{
    CURRENT_VERSION, ProtectedPairing, ProvisionalPairing, Registration, RegistrationStore,
    registration_writer, replace_json,
};

impl RegistrationStore {
    pub(super) fn stage_add_sender(&self, pairing: ProvisionalPairing) -> io::Result<()> {
        let _writer = registration_writer()?;
        let mut next = self.read()?;
        if next.enrollment.is_some() {
            return Err(io::ErrorKind::AlreadyExists.into());
        }
        next.validate_add_sender(&pairing)?;
        let receiver_id = pairing.receiver_id.clone();
        next.provisional_pairing = Some(pairing);
        next.version = CURRENT_VERSION;
        replace_json(&self.path, &next)?;
        self.refresh_pairing_watch(&next, &receiver_id, None);
        Ok(())
    }

    pub fn finish_add_sender(
        &self,
        session_id: &str,
        receiver_id: &str,
        completed: bool,
    ) -> io::Result<Option<String>> {
        let _writer = registration_writer()?;
        let mut next = self.read()?;
        let (pairing_id, replaced) = next.finish_add_sender(session_id, receiver_id, completed)?;
        next.version = CURRENT_VERSION;
        replace_json(&self.path, &next)?;
        self.refresh_pairing_watch(&next, receiver_id, replaced);
        if pairing_id.is_some() {
            self.changed();
        }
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
