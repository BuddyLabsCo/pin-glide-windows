use std::{
    collections::BTreeMap,
    path::{Path, PathBuf},
    sync::{Arc, LazyLock, Mutex, Weak},
};

use tokio::sync::watch;

use super::RegistrationStore;
use crate::{DeliveryStatus, delivery::usable_correlation};

pub(super) type RegistrationChanges = Arc<watch::Sender<u64>>;
static WATCHED: LazyLock<Mutex<BTreeMap<PathBuf, Weak<watch::Sender<u64>>>>> =
    LazyLock::new(|| Mutex::new(BTreeMap::new()));

pub(super) fn for_path(path: &Path) -> RegistrationChanges {
    let mut watched = WATCHED
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    if let Some(changes) = watched.get(path).and_then(Weak::upgrade) {
        return changes;
    }
    watched.retain(|_, changes| changes.strong_count() != 0);
    let changes = Arc::new(watch::channel(0).0);
    watched.insert(path.to_owned(), Arc::downgrade(&changes));
    changes
}

impl RegistrationStore {
    /// Whether an active Pairing has recoverable key material.
    pub fn has_pairings(&self) -> std::io::Result<bool> {
        Ok(self.usable_pairings(&self.read()?))
    }

    fn usable_pairings(&self, stored: &super::Registration) -> bool {
        stored.active_pairings.values().any(|pairing| {
            usable_correlation(&pairing.sender_id) && pairing.key(&self.storage).is_some()
        })
    }

    /// Readiness for a live Delivery connection.
    pub fn connected_delivery_status(&self, receiver_id: &str) -> DeliveryStatus {
        match self.read() {
            Ok(stored)
                if stored.receiver_id.as_deref() == Some(receiver_id)
                    && self.usable_pairings(&stored) =>
            {
                DeliveryStatus::Ready
            }
            Ok(_) => DeliveryStatus::Unregistered,
            Err(_) => DeliveryStatus::Credential,
        }
    }

    pub(crate) fn watch_changes(&self) -> watch::Receiver<u64> {
        self.changes.subscribe()
    }

    pub(super) fn changed(&self) {
        self.changes
            .send_modify(|revision| *revision = revision.wrapping_add(1));
    }
}
