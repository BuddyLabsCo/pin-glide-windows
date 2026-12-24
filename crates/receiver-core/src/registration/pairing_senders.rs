use std::{
    collections::BTreeMap,
    io,
    path::PathBuf,
    sync::{Arc, LazyLock, Mutex, PoisonError, Weak},
};

use super::{Registration, RegistrationStore};
use crate::{DeliveryStatus, delivery::Inbox};

type Senders = BTreeMap<String, String>;
static WATCHED: LazyLock<Mutex<BTreeMap<PathBuf, Vec<PairingWatch>>>> =
    LazyLock::new(|| Mutex::new(BTreeMap::new()));

struct PairingWatch {
    receiver_id: String,
    inbox: Weak<Mutex<Inbox>>,
    senders: Weak<PairingSenders>,
}

pub struct PairingSenders(Mutex<SenderIndex>);

pub(crate) struct RegisteredSenderIndex {
    pub(crate) senders: Arc<PairingSenders>,
    registration: Registration,
}

impl RegisteredSenderIndex {
    pub(crate) fn delivery_status(&self, store: &RegistrationStore) -> DeliveryStatus {
        if store.usable_pairings(&self.registration) {
            DeliveryStatus::Ready
        } else {
            DeliveryStatus::Unregistered
        }
    }
}

struct SenderIndex {
    identities: Senders,
    recovery_refresh_pending: bool,
}

impl PairingSenders {
    #[cfg(any(test, feature = "test-support"))]
    pub fn matches(&self, pairing_id: &str, sender_id: &str) -> io::Result<Option<bool>> {
        self.lookup(pairing_id, sender_id, false)
    }

    pub(crate) fn matches_removal(
        &self,
        pairing_id: &str,
        sender_id: &str,
    ) -> io::Result<Option<bool>> {
        self.lookup(pairing_id, sender_id, true)
    }

    fn lookup(
        &self,
        pairing_id: &str,
        sender_id: &str,
        allow_pending: bool,
    ) -> io::Result<Option<bool>> {
        let senders = self
            .0
            .lock()
            .map_err(|_| io::Error::other("Pairing sender identities are unavailable"))?;
        if senders.recovery_refresh_pending && !allow_pending {
            return Ok(None);
        }
        Ok(senders
            .identities
            .get(pairing_id)
            .map(|sender| sender == sender_id))
    }
}

impl RegistrationStore {
    #[cfg(any(test, feature = "test-support"))]
    pub fn watch_pairing_senders(
        &self,
        receiver_id: &str,
        inbox: &Arc<Mutex<Inbox>>,
    ) -> io::Result<Arc<PairingSenders>> {
        self.watch_pairing_registration(receiver_id, inbox)
            .map(|(senders, _)| senders)
    }

    pub(crate) fn watch_registered_pairing_senders(
        &self,
        receiver_id: &str,
        inbox: &Arc<Mutex<Inbox>>,
    ) -> io::Result<Option<RegisteredSenderIndex>> {
        let (senders, registration) = self.watch_pairing_registration(receiver_id, inbox)?;
        Ok(
            (registration.receiver_id.as_deref() == Some(receiver_id)).then_some(
                RegisteredSenderIndex {
                    senders,
                    registration,
                },
            ),
        )
    }

    fn watch_pairing_registration(
        &self,
        receiver_id: &str,
        inbox: &Arc<Mutex<Inbox>>,
    ) -> io::Result<(Arc<PairingSenders>, Registration)> {
        let mut watched = WATCHED.lock().unwrap_or_else(PoisonError::into_inner);
        watched.retain(|_, watches| {
            watches.retain(|watch| watch.inbox.strong_count() != 0);
            !watches.is_empty()
        });
        let watches = watched.entry(self.path.clone()).or_default();
        let inbox = Arc::downgrade(inbox);
        watches.retain(|watch| watch.receiver_id != receiver_id || !watch.inbox.ptr_eq(&inbox));
        // Popup sources can outlive both the socket and its Sender index.
        watches.push(PairingWatch {
            receiver_id: receiver_id.into(),
            inbox,
            senders: Weak::new(),
        });
        let registration = self.read()?;
        let senders = Arc::new(PairingSenders(Mutex::new(
            registration.sender_index(receiver_id),
        )));
        watches.last_mut().unwrap().senders = Arc::downgrade(&senders);
        Ok((senders, registration))
    }

    pub(super) fn refresh_pairing_watch<'a>(
        &self,
        registration: &Registration,
        receiver_id: &str,
        retired: impl IntoIterator<Item = &'a str> + Clone,
    ) {
        let watched = WATCHED.lock().unwrap_or_else(PoisonError::into_inner);
        for watch in watched
            .get(&self.path)
            .into_iter()
            .flatten()
            .filter(|watch| watch.receiver_id == receiver_id)
        {
            if let Some(senders) = watch.senders.upgrade() {
                *senders.0.lock().unwrap_or_else(PoisonError::into_inner) =
                    registration.sender_index(receiver_id);
            }
            for pairing_id in retired.clone() {
                watch.retire(pairing_id);
            }
        }
    }
}

impl PairingWatch {
    fn retire(&self, pairing_id: &str) {
        if let Some(inbox) = self.inbox.upgrade() {
            inbox
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .remove_pairing(pairing_id.to_owned());
        }
    }
}

impl Registration {
    fn sender_index(&self, receiver_id: &str) -> SenderIndex {
        SenderIndex {
            identities: self.pairing_senders(receiver_id),
            recovery_refresh_pending: self.recovery_refresh_pending,
        }
    }

    fn pairing_senders(&self, receiver_id: &str) -> Senders {
        if self.receiver_id.as_deref() != Some(receiver_id) {
            return Senders::new();
        }
        let mut senders: Senders = self
            .active_pairings
            .iter()
            .map(|(id, pairing)| (id.clone(), pairing.sender_id.clone()))
            .collect();
        if let Some(pairing) = &self.provisional_pairing
            && pairing.receiver_id == receiver_id
        {
            senders
                .entry(pairing.pairing_id.clone())
                .or_insert_with(|| pairing.sender_id.clone());
        }
        senders
    }
}
