use std::sync::{Arc, MutexGuard, Weak};

use super::{Commands, Event, State};
use crate::delivery::{Arrival, PopupClose};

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
        self.reset_pending();
        self.locked = true;
        true
    }

    fn reset_pending(&mut self) {
        self.generation = self.generation.wrapping_add(1);
        self.pending = 0;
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
    /// Publish the host session state and apply it before another Delivery can be classified.
    /// The callback returns the unlocked epoch, or `None` for a confirmed lock. It must not reenter Core.
    pub fn update_session(&self, publish_epoch: impl FnOnce() -> Option<u64>) {
        let state = self.state.lock().unwrap();
        let epoch = publish_epoch();
        if *self.stopping.borrow() {
            return;
        }
        self.apply_session(state, epoch);
    }

    pub(super) fn apply_session(&self, mut state: MutexGuard<'_, State>, epoch: Option<u64>) {
        if let Some(epoch) = epoch {
            state.session.unlock(epoch);
            self.release_unlock_popup(state);
            return;
        }
        if state.session.lock()
            && let Some(inbox) = &state.delivery_inbox
        {
            inbox.lock().unwrap().unlock_popup = None;
        }
        for (_, target) in state.popups.drain() {
            if let Some(closed) = target.upgrade() {
                closed.send_replace(Some(PopupClose::Locked));
            }
        }
        state.pending.retain(Event::is_current);
    }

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
                session.reset_pending();
                session.pending_revision = revision;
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
