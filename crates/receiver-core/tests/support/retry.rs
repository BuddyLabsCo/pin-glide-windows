use std::cell::Cell;

use receiver_core::service::SubscriptionError;

pub fn fail_then_deny(attempts: &Cell<usize>) -> SubscriptionError {
    attempts.set(attempts.get() + 1);
    if attempts.get() == 1 {
        SubscriptionError::Transport
    } else {
        SubscriptionError::Rejected {
            status: 403,
            code: None,
        }
    }
}
