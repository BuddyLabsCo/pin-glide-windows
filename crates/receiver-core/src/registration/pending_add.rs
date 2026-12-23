use std::{collections::BTreeMap, path::PathBuf, sync::LazyLock};

use tokio::sync::watch;

use super::{PairingReference, RegistrationStore};

#[derive(Clone, PartialEq)]
pub(crate) struct PendingAdd {
    session_id: String,
    receiver_id: String,
    sender_id: String,
    pairing_id: String,
}

type PendingAdds = BTreeMap<PathBuf, PendingAdd>;
static PENDING: LazyLock<watch::Sender<PendingAdds>> =
    LazyLock::new(|| watch::channel(BTreeMap::new()).0);

pub struct AddSenderGuard {
    path: PathBuf,
    session_id: String,
}

pub(crate) fn watch_pending_adds() -> watch::Receiver<PendingAdds> {
    PENDING.subscribe()
}

pub(crate) fn current_pending_add(store: &RegistrationStore) -> Option<PendingAdd> {
    PENDING.borrow().get(store.path()).cloned()
}

pub fn track_pending_add(store: &RegistrationStore, reference: &PairingReference<'_>) {
    PENDING.send_modify(|pending| {
        pending.insert(
            store.path().to_owned(),
            PendingAdd {
                session_id: reference.session_id.into(),
                receiver_id: reference.receiver_id.into(),
                sender_id: reference.sender_id.into(),
                pairing_id: reference.pairing_id.into(),
            },
        );
    });
}

impl AddSenderGuard {
    pub fn new(store: &RegistrationStore, session_id: &str) -> Self {
        Self {
            path: store.path().to_owned(),
            session_id: session_id.into(),
        }
    }
}

impl PendingAdd {
    pub(crate) fn matches(&self, receiver_id: &str, sender_id: &str, pairing_id: &str) -> bool {
        self.receiver_id == receiver_id
            && self.sender_id == sender_id
            && self.pairing_id == pairing_id
    }
}

impl Drop for AddSenderGuard {
    fn drop(&mut self) {
        PENDING.send_if_modified(|pending| {
            let current = pending
                .get(&self.path)
                .is_some_and(|entry| entry.session_id == self.session_id);
            if current {
                pending.remove(&self.path);
            }
            current
        });
    }
}
