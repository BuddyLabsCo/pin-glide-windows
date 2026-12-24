use std::sync::{Arc, MutexGuard};

use super::{Commands, Event, State};

pub struct DeliveryObserver {
    commands: Arc<Commands>,
    generation: u64,
}

impl Commands {
    pub fn begin_delivery(self: &Arc<Self>) -> Option<DeliveryObserver> {
        let mut state = self.state.lock().unwrap();
        if *self.stopping.borrow() {
            return None;
        }
        state.delivery_generation = state.delivery_generation.wrapping_add(1);
        let observer = DeliveryObserver {
            commands: self.clone(),
            generation: state.delivery_generation,
        };
        self.set_delivery(state, DeliveryStatus::Unregistered);
        Some(observer)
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
    pub fn publish(&self, status: DeliveryStatus) {
        let state = self.commands.state.lock().unwrap();
        if state.delivery_generation == self.generation && !*self.commands.stopping.borrow() {
            self.commands.set_delivery(state, status);
        }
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
