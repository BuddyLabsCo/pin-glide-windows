use std::sync::{Arc, MutexGuard, Weak};

use super::{Commands, State};
use crate::delivery::Arrival;

#[derive(Default)]
pub(super) struct Session {
    generation: u64,
    pending: usize,
    pending_revision: u64,
    locked: bool,
    epoch: Option<u64>,
}

impl Session {
    pub(super) fn lock(&mut self) -> bool {
        if self.locked {
            return false;
        }
        self.generation = self.generation.wrapping_add(1);
        self.locked = true;
        self.pending = 0;
        true
    }

    pub(super) fn unlock(&mut self, epoch: u64) {
        self.locked = false;
        self.epoch = Some(epoch);
    }

    pub(super) fn can_display(&self, epoch: u64) -> bool {
        !self.locked && self.epoch.is_none_or(|current| current == epoch)
    }

    pub(super) fn tracks(&self, delivery: &LockedDelivery) -> bool {
        self.generation == delivery.generation
    }
}

// The same guard follows the frame through Receipt, authentication and extraction.
pub(crate) struct LockedDelivery {
    commands: Weak<Commands>,
    generation: u64,
}

impl Drop for LockedDelivery {
    fn drop(&mut self) {
        if let Some(commands) = self.commands.upgrade() {
            let mut state = commands.state.lock().unwrap();
            if state.session.tracks(self) {
                state.session.pending -= 1;
                commands.release_unlock_popup(state);
            }
        }
    }
}

impl Commands {
    pub(crate) fn capture_delivery(
        self: &Arc<Self>,
        unlocked_epoch: impl FnOnce() -> Option<u64>,
        extraction_revision: Option<u64>,
    ) -> (Arrival, Option<LockedDelivery>) {
        let mut state = self.state.lock().unwrap();
        let session = &mut state.session;
        if !session.locked {
            let epoch = unlocked_epoch().map(|host_epoch| session.epoch.unwrap_or(host_epoch));
            return (Arrival::capture(epoch), None);
        }
        let revision = *self.settings.cancellations().borrow();
        let locked = (extraction_revision == Some(revision)).then(|| {
            // Work canceled by an earlier consent change cannot hold the popup back.
            if session.pending_revision != revision {
                session.generation = session.generation.wrapping_add(1);
                session.pending_revision = revision;
                session.pending = 0;
            }
            session.pending += 1;
            LockedDelivery {
                commands: Arc::downgrade(self),
                generation: session.generation,
            }
        });
        (Arrival::capture(None), locked)
    }

    pub(super) fn release_unlock_popup(&self, state: MutexGuard<'_, State>) {
        if state.session.locked
            || (state.session.pending != 0
                && state.session.pending_revision == *self.settings.cancellations().borrow())
        {
            return;
        }
        if let Some(epoch) = state.session.epoch
            && let Some(inbox) = &state.delivery_inbox
        {
            let candidate = inbox.lock().unwrap().unlock_popup.take();
            if let Some(mut message) = candidate {
                message.display_epoch = Some(epoch);
                let _ = self.enqueue_original(state, message, None);
            }
        }
    }
}
