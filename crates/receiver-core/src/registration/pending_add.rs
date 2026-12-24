use std::{collections::BTreeMap, path::PathBuf, sync::LazyLock};

use tokio::sync::watch;

use super::{PairingReference, ProvisionalPairing, RegistrationStore};

#[derive(Clone, PartialEq)]
pub(crate) struct PendingAdd {
    session_id: String,
    receiver_id: String,
    sender_id: String,
    pairing_id: String,
    pub(crate) removed: bool,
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

pub(crate) fn track_pending_add(store: &RegistrationStore, reference: &PairingReference<'_>) {
    PENDING.send_modify(|pending| {
        pending.insert(
            store.path().to_owned(),
            PendingAdd {
                session_id: reference.session_id.into(),
                receiver_id: reference.receiver_id.into(),
                sender_id: reference.sender_id.into(),
                pairing_id: reference.pairing_id.into(),
                removed: false,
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

    pub(crate) async fn retired(&self) {
        let mut pending = watch_pending_adds();
        let _ = pending
            .wait_for(|entries| {
                entries
                    .get(&self.path)
                    .is_none_or(|entry| entry.session_id != self.session_id || entry.removed)
            })
            .await;
    }
}

pub(super) fn finish_pending_add(store: &RegistrationStore, session_id: &str) {
    PENDING.send_if_modified(|pending| {
        if pending
            .get(store.path())
            .is_some_and(|entry| entry.session_id == session_id && !entry.removed)
        {
            pending.remove(store.path());
            return true;
        }
        false
    });
}

pub(crate) fn remove_pending_add(
    store: &RegistrationStore,
    receiver: &str,
    sender: &str,
    pairing: &str,
) {
    PENDING.send_if_modified(|pending| {
        let Some(entry) = pending.get_mut(store.path()) else {
            return false;
        };
        if !entry.matches(receiver, sender, pairing) || entry.removed {
            return false;
        }
        entry.removed = true;
        true
    });
}

impl PendingAdd {
    pub(super) fn owns(&self, pairing: &ProvisionalPairing) -> bool {
        !self.removed
            && self.session_id == pairing.session_id
            && self.matches(
                &pairing.receiver_id,
                &pairing.sender_id,
                &pairing.pairing_id,
            )
    }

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
