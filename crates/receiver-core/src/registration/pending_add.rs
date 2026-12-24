use std::{
    collections::BTreeMap,
    path::PathBuf,
    sync::{
        Arc, LazyLock,
        atomic::{AtomicBool, Ordering},
    },
};

use tokio::sync::watch;

use super::{Cleanup, PairingReference, ProvisionalPairing, RegistrationStore};

#[derive(Clone)]
pub(crate) struct PendingAdd {
    pub(crate) attempt: Arc<AddSenderAttempt>,
    pub(crate) removed: bool,
}

pub(crate) struct AddSenderAttempt {
    session_id: String,
    receiver_id: String,
    sender_id: String,
    pairing_id: String,
    // Accepted deliveries can still reference the attempt after it leaves the watch.
    promoted: AtomicBool,
}

impl PartialEq for PendingAdd {
    fn eq(&self, other: &Self) -> bool {
        self.removed == other.removed && Arc::ptr_eq(&self.attempt, &other.attempt)
    }
}

type PendingAdds = BTreeMap<PathBuf, PendingAdd>;
static PENDING: LazyLock<watch::Sender<PendingAdds>> =
    LazyLock::new(|| watch::channel(BTreeMap::new()).0);

pub struct AddSenderGuard {
    store: RegistrationStore,
    session_id: String,
    receiver_id: Option<String>,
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
                attempt: Arc::new(AddSenderAttempt {
                    session_id: reference.session_id.into(),
                    receiver_id: reference.receiver_id.into(),
                    sender_id: reference.sender_id.into(),
                    pairing_id: reference.pairing_id.into(),
                    promoted: AtomicBool::default(),
                }),
                removed: false,
            },
        );
    });
}

impl AddSenderGuard {
    pub fn new(store: &RegistrationStore, session_id: &str) -> Self {
        Self {
            store: store.clone(),
            session_id: session_id.into(),
            receiver_id: None,
        }
    }

    pub(crate) fn staged(store: &RegistrationStore, session: &str, receiver: &str) -> Self {
        let mut guard = Self::new(store, session);
        guard.receiver_id = Some(receiver.into());
        guard
    }

    pub(crate) fn disarm(&mut self) {
        self.receiver_id = None;
    }

    pub(crate) fn rollback(mut self) -> bool {
        self.rollback_staged()
    }

    fn rollback_staged(&mut self) -> bool {
        let Some(receiver_id) = self.receiver_id.take() else {
            return true;
        };
        if self
            .store
            .discard_add_sender(&self.session_id, &receiver_id)
            .is_ok()
        {
            return true;
        }
        self.store.record_cleanup(Cleanup::AddSenderRollback {
            session_id: self.session_id.clone(),
            receiver_id,
        });
        false
    }

    pub(crate) async fn retired(&self) {
        let mut pending = watch_pending_adds();
        let _ = pending
            .wait_for(|entries| {
                entries.get(self.store.path()).is_none_or(|entry| {
                    entry.attempt.session_id != self.session_id || entry.removed
                })
            })
            .await;
    }
}

pub(super) fn finish_pending_add(store: &RegistrationStore, session_id: &str, promoted: bool) {
    PENDING.send_if_modified(|pending| {
        if let Some(entry) = pending.get(store.path())
            && entry.attempt.session_id == session_id
            && !entry.removed
        {
            entry.attempt.promoted.store(promoted, Ordering::Release);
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

impl AddSenderAttempt {
    pub(crate) fn promoted(&self) -> bool {
        self.promoted.load(Ordering::Acquire)
    }
}

impl PendingAdd {
    pub(super) fn owns(&self, pairing: &ProvisionalPairing) -> bool {
        !self.removed
            && self.attempt.session_id == pairing.session_id
            && self.matches(
                &pairing.receiver_id,
                &pairing.sender_id,
                &pairing.pairing_id,
            )
    }

    pub(crate) fn matches(&self, receiver_id: &str, sender_id: &str, pairing_id: &str) -> bool {
        self.attempt.receiver_id == receiver_id
            && self.attempt.sender_id == sender_id
            && self.attempt.pairing_id == pairing_id
    }
}

impl Drop for AddSenderGuard {
    fn drop(&mut self) {
        self.rollback_staged();
        PENDING.send_if_modified(|pending| {
            let current = pending
                .get(self.store.path())
                .is_some_and(|entry| entry.attempt.session_id == self.session_id);
            if current {
                pending.remove(self.store.path());
            }
            current
        });
    }
}
