use std::{
    collections::BTreeMap,
    path::{Path, PathBuf},
    sync::{
        Arc, LazyLock, Mutex, Weak,
        atomic::{AtomicU64, Ordering},
    },
};

use tokio::sync::watch;

use super::{
    ReceiverCredential, RegistrationSnapshot, RegistrationStatus, RegistrationStore, SenderDevice,
};
use crate::{DeliveryStatus, delivery::usable_correlation, pairing::EnrollmentMode};

pub(super) struct RegistrationChanges {
    revision: watch::Sender<u64>,
    cleanup: AtomicU64,
}

static WATCHED: LazyLock<Mutex<BTreeMap<PathBuf, Weak<RegistrationChanges>>>> =
    LazyLock::new(|| Mutex::new(BTreeMap::new()));

pub enum ReceiverStartup {
    Unregistered,
    Registered(Box<ReceiverCredential>),
    UnusableCredential(DeliveryStatus),
    PendingEnrollment { recovering_receiver: bool },
    Unavailable,
}

pub(super) fn for_path(path: &Path) -> Arc<RegistrationChanges> {
    let mut watched = WATCHED
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    if let Some(changes) = watched.get(path).and_then(Weak::upgrade) {
        return changes;
    }
    watched.retain(|_, changes| changes.strong_count() != 0);
    let changes = Arc::new(RegistrationChanges {
        revision: watch::channel(0).0,
        cleanup: AtomicU64::new(0),
    });
    watched.insert(path.to_owned(), Arc::downgrade(&changes));
    changes
}

impl RegistrationStore {
    pub fn startup(&self) -> ReceiverStartup {
        match self.read_enrollment(EnrollmentMode::Resume) {
            Ok((Some(pending), _)) => ReceiverStartup::PendingEnrollment {
                recovering_receiver: pending.recovering_receiver,
            },
            Ok((None, active)) if active.has_registration() => active.credential(self).map_or_else(
                |_| {
                    ReceiverStartup::UnusableCredential(
                        active
                            .authorization_failure()
                            .unwrap_or(DeliveryStatus::MissingCredential),
                    )
                },
                |credential| ReceiverStartup::Registered(Box::new(credential)),
            ),
            Ok((None, _)) => ReceiverStartup::Unregistered,
            Err(_) => ReceiverStartup::Unavailable,
        }
    }

    #[cfg(feature = "test-support")]
    #[doc(hidden)]
    pub fn before_reconcile_for_test(&mut self, hook: impl Fn() + Send + Sync + 'static) {
        self.before_reconcile = Some(Arc::new(hook));
    }

    #[cfg(any(test, feature = "test-support"))]
    pub fn receiver_revoked(&self) -> bool {
        self.receiver_authorization_failure() == Some(crate::DeliveryStatus::Revoked)
    }

    pub fn snapshot(&self) -> std::io::Result<RegistrationSnapshot> {
        let stored = self.read()?;
        let status = if stored.receiver_revoked {
            RegistrationStatus::Revoked
        } else if !stored.has_registration() {
            RegistrationStatus::Unregistered
        } else if stored.credential(self).is_ok() {
            RegistrationStatus::Registered
        } else {
            RegistrationStatus::MissingCredential
        };
        let pairings = stored
            .active_pairings
            .into_iter()
            .filter(|_| !stored.recovery_refresh_pending)
            .map(|(pairing_id, pairing)| SenderDevice {
                pairing_id,
                needs_repair: pairing.key(&self.storage).is_none(),
                name: pairing.name.unwrap_or_default(),
            })
            .collect();
        Ok(RegistrationSnapshot { status, pairings })
    }

    /// Whether an active Pairing has recoverable key material.
    #[cfg(any(test, feature = "test-support"))]
    pub fn has_pairings(&self) -> std::io::Result<bool> {
        Ok(self.usable_pairings(&self.read()?))
    }

    pub(super) fn usable_pairings(&self, stored: &super::Registration) -> bool {
        !stored.recovery_refresh_pending
            && stored.active_pairings.values().any(|pairing| {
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
            Err(_) => DeliveryStatus::RegistrationUnavailable,
        }
    }

    pub(crate) fn watch_changes(&self) -> watch::Receiver<u64> {
        self.changes.revision.subscribe()
    }

    pub(super) fn revision(&self) -> u64 {
        *self.changes.revision.borrow()
    }

    pub(super) fn changed(&self) {
        self.changes
            .revision
            .send_modify(|revision| *revision = revision.wrapping_add(1));
    }

    pub(super) fn cleanup_revision(&self) -> u64 {
        self.changes.cleanup.load(Ordering::Acquire)
    }

    pub(super) fn cleanup_changed(&self) {
        self.changes.cleanup.fetch_add(1, Ordering::Release);
    }
}
