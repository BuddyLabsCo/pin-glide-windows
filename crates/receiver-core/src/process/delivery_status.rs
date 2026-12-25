use std::sync::{Arc, Mutex, MutexGuard, Weak};

use zeroize::Zeroizing;

use super::{Commands, Core, Event, PairingObserver, PairingStatus, State};
use crate::delivery::Inbox;

pub struct DeliveryObserver {
    commands: Arc<Commands>,
    generation: u64,
}

impl Commands {
    #[cfg(any(test, feature = "test-support"))]
    pub fn begin_delivery(self: &Arc<Self>) -> Option<DeliveryObserver> {
        let observer = self.reserve_delivery()?;
        observer.publish(DeliveryStatus::Unregistered);
        Some(observer)
    }

    #[cfg(any(test, feature = "test-support"))]
    pub(super) fn reserve_delivery(self: &Arc<Self>) -> Option<DeliveryObserver> {
        let mut state = self.state.lock().unwrap();
        if *self.stopping.borrow() {
            return None;
        }
        Some(self.reserve_delivery_generation(&mut state))
    }

    pub(super) fn reserve_delivery_generation(
        self: &Arc<Self>,
        state: &mut State,
    ) -> DeliveryObserver {
        if let Some(previous) = state.delivery_inbox.take() {
            previous.lock().unwrap().revoke();
            state.pending.retain(Event::is_current);
        }
        state.delivery_generation = state.delivery_generation.wrapping_add(1);
        self.observe_delivery(state)
    }

    pub(super) fn observe_delivery(self: &Arc<Self>, state: &State) -> DeliveryObserver {
        DeliveryObserver {
            commands: self.clone(),
            generation: state.delivery_generation,
        }
    }

    pub(super) fn set_delivery(&self, mut state: MutexGuard<'_, State>, status: DeliveryStatus) {
        if state.snapshot.delivery != status {
            state.snapshot.delivery = status;
            let snapshot = state.snapshot();
            self.enqueue(state, Event::State(snapshot));
        }
    }
}

impl DeliveryObserver {
    pub(super) fn is_current(&self, commands: &Arc<Commands>) -> bool {
        Arc::ptr_eq(&self.commands, commands)
            && self.commands.state.lock().unwrap().delivery_generation == self.generation
            && !*self.commands.stopping.borrow()
    }

    pub(super) fn refresh_registration(&self) {
        let mut state = self.commands.state.lock().unwrap();
        if state.delivery_generation == self.generation && !*self.commands.stopping.borrow() {
            state.pending.retain(Event::is_current);
            self.commands.enqueue(state, Event::Refresh);
        }
    }

    pub(crate) fn accept_revocation(
        &self,
        receiver_id: &str,
        inbox: &Arc<Mutex<Inbox>>,
        revoke: impl FnOnce(),
    ) -> bool {
        let state = self.commands.state.lock().unwrap();
        if state.delivery_generation != self.generation
            || !state
                .delivery_inbox
                .as_ref()
                .is_some_and(|current| Arc::ptr_eq(current, inbox))
        {
            return false;
        }
        // Accept revocation and cancel under the same lock used to promote or replace an attempt.
        revoke();
        if state.add_sender_receiver.as_deref() == Some(receiver_id)
            && !matches!(state.snapshot.pairing, Some(PairingStatus::Finished(_)))
            && let Some(cancel) = &state.pairing
        {
            cancel.send_replace(true);
        }
        true
    }

    pub(super) fn retire_inbox(&self) {
        let mut state = self.commands.state.lock().unwrap();
        if state.delivery_generation == self.generation {
            if let Some(inbox) = state.delivery_inbox.take() {
                inbox.lock().unwrap().revoke();
            }
            state.pending.retain(Event::is_current);
        }
    }

    pub fn attach_inbox(&self, inbox: &Arc<Mutex<Inbox>>) {
        let mut state = self.commands.state.lock().unwrap();
        if state.delivery_generation == self.generation
            && !*self.commands.stopping.borrow()
            && let Some(previous) = state.delivery_inbox.replace(inbox.clone())
            && !Arc::ptr_eq(&previous, inbox)
        {
            previous.lock().unwrap().revoke();
        }
    }

    pub fn publish(&self, status: DeliveryStatus) {
        self.publish_changed(status);
    }

    pub(super) fn publish_enrollment_status(
        &self,
        pairing: &PairingObserver,
        status: DeliveryStatus,
    ) {
        let state = self.commands.state.lock().unwrap();
        if state.delivery_generation == self.generation
            && state
                .pairing
                .as_ref()
                .is_some_and(|current| Arc::ptr_eq(current, &pairing.cancel))
            && !*self.commands.stopping.borrow()
        {
            self.commands.set_delivery(state, status);
        }
    }

    pub(super) fn publish_changed(&self, status: DeliveryStatus) -> bool {
        let state = self.commands.state.lock().unwrap();
        if state.delivery_generation == self.generation
            && !*self.commands.stopping.borrow()
            && state.snapshot.delivery != status
        {
            self.commands.set_delivery(state, status);
            return true;
        }
        false
    }
}

pub struct LatestOtp {
    inbox: Weak<Mutex<Inbox>>,
    order: u64,
    code: Zeroizing<String>,
}

impl LatestOtp {
    pub fn code(&self) -> &str {
        &self.code
    }

    pub fn is_current(&self) -> bool {
        self.with_current(|| ()).is_some()
    }

    /// Run a final publication under the inbox lock. The callback must not reenter Core.
    pub fn with_current<T>(&self, publish: impl FnOnce() -> T) -> Option<T> {
        let inbox = self.inbox.upgrade()?;
        let inbox = inbox.lock().ok()?;
        let (_, order) = inbox.latest_with_order()?;
        (order == self.order).then(publish)
    }
}

impl Core {
    pub fn latest_otp(&self) -> Option<LatestOtp> {
        let inbox = self.commands.state.lock().ok()?.delivery_inbox.clone()?;
        let current = inbox.lock().ok()?;
        let (code, order) = current.latest_with_order()?;
        Some(LatestOtp {
            inbox: Arc::downgrade(&inbox),
            order,
            code: Zeroizing::new(code.to_owned()),
        })
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum DeliveryStatus {
    Unregistered,
    Connecting,
    Ready,
    Disconnected,
    Occupied,
    Protocol,
    Heartbeat,
    Suspended,
    Credential,
    MissingCredential,
    RegistrationUnavailable,
    Revoked,
    Unconfigured,
}
