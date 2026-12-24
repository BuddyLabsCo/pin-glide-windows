use std::{
    collections::BTreeMap,
    io,
    path::PathBuf,
    sync::{Arc, LazyLock, Mutex, PoisonError, Weak},
};

use super::{PairingReference, ProtectedPairing, RegistrationStore};
use crate::delivery::Inbox;

type Senders = BTreeMap<String, String>;
static WATCHED: LazyLock<Mutex<BTreeMap<PathBuf, Weak<PairingSenders>>>> =
    LazyLock::new(|| Mutex::new(BTreeMap::new()));

pub struct PairingSenders {
    receiver_id: String,
    senders: Mutex<Senders>,
    inbox: Weak<Mutex<Inbox>>,
}

impl PairingSenders {
    pub fn matches(&self, pairing_id: &str, sender_id: &str) -> io::Result<Option<bool>> {
        let senders = self
            .senders
            .lock()
            .map_err(|_| io::Error::other("Pairing sender identities are unavailable"))?;
        Ok(senders.get(pairing_id).map(|sender| sender == sender_id))
    }
}

impl RegistrationStore {
    pub fn finish_add_sender(
        &self,
        session_id: &str,
        receiver_id: &str,
        completed: bool,
    ) -> io::Result<Option<String>> {
        let result = self.update(|next| {
            if next.enrollment.is_some() {
                return Err(io::ErrorKind::AlreadyExists.into());
            }
            let pairing = next
                .provisional_pairing
                .take()
                .filter(|pairing| {
                    pairing.session_id == session_id && pairing.receiver_id == receiver_id
                })
                .ok_or(io::ErrorKind::NotFound)?;
            if !completed {
                return Ok(None);
            }
            next.validate_add_sender(&pairing)?;
            let replaced = next.active_pairings.iter().find_map(|(id, active)| {
                (active.sender_id == pairing.sender_id).then(|| id.clone())
            });
            let name = replaced
                .as_ref()
                .and_then(|id| next.active_pairings.remove(id))
                .and_then(|active| active.name)
                .unwrap_or_else(|| next.first_available_name());
            let pairing_id = pairing.pairing_id;
            next.active_pairings.insert(
                pairing_id.clone(),
                ProtectedPairing {
                    sender_id: pairing.sender_id,
                    protected_key: pairing.protected_key,
                    name: Some(name),
                },
            );
            Ok::<_, io::Error>(Some((pairing_id, replaced)))
        })?;
        let Some((pairing_id, replaced)) = result else {
            return Ok(None);
        };
        if let Some(replaced) = replaced {
            self.retire_pairing(receiver_id, replaced);
        }
        self.changed();
        Ok(Some(pairing_id))
    }

    pub fn watch_pairing_senders(
        &self,
        receiver_id: &str,
        inbox: &Arc<Mutex<Inbox>>,
    ) -> io::Result<Arc<PairingSenders>> {
        let mut watched = WATCHED.lock().unwrap_or_else(PoisonError::into_inner);
        let registration = self.read()?;
        let mut senders = Senders::new();
        if registration.receiver_id.as_deref() == Some(receiver_id) {
            senders.extend(
                registration
                    .active_pairings
                    .into_iter()
                    .map(|(id, pairing)| (id, pairing.sender_id)),
            );
            if let Some(pairing) = registration.provisional_pairing
                && pairing.receiver_id == receiver_id
            {
                senders
                    .entry(pairing.pairing_id)
                    .or_insert(pairing.sender_id);
            }
        }
        let view = Arc::new(PairingSenders {
            receiver_id: receiver_id.into(),
            senders: Mutex::new(senders),
            inbox: Arc::downgrade(inbox),
        });
        watched.retain(|_, view| view.strong_count() > 0);
        watched.insert(self.path.clone(), Arc::downgrade(&view));
        Ok(view)
    }

    pub(super) fn remember_pairing_sender(&self, reference: &PairingReference<'_>) {
        let watched = WATCHED.lock().unwrap_or_else(PoisonError::into_inner);
        if let Some(view) = watched.get(&self.path).and_then(Weak::upgrade)
            && view.receiver_id == reference.receiver_id
        {
            view.senders
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .insert(reference.pairing_id.into(), reference.sender_id.into());
        }
    }

    fn retire_pairing(&self, receiver_id: &str, pairing_id: String) {
        let watched = WATCHED.lock().unwrap_or_else(PoisonError::into_inner);
        if let Some(view) = watched.get(&self.path).and_then(Weak::upgrade)
            && view.receiver_id == receiver_id
        {
            view.senders
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .remove(&pairing_id);
            if let Some(inbox) = view.inbox.upgrade() {
                inbox
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner)
                    .remove_pairing(pairing_id);
            }
        }
    }
}
