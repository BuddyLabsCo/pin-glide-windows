use crate::delivery::{PopupClose, PopupUpdate, ReceivedSms};

#[cfg(any(test, feature = "test-support"))]
use super::DeliveryStatus;
use super::Snapshot;

pub enum Command {
    CancelPairing,
    SessionLocked,
    SessionUnlocked {
        epoch: u64,
    },
    PopupClosed {
        order: u64,
        reason: PopupClose,
    },
    Refresh,
    #[cfg(any(test, feature = "test-support"))]
    Delivery(DeliveryStatus),
    #[cfg(any(test, feature = "test-support"))]
    Received(ReceivedSms),
    #[cfg(any(test, feature = "test-support"))]
    PopupUpdate(PopupUpdate),
}

pub enum Event {
    Refresh,
    State(Snapshot),
    Original(ReceivedSms),
    PopupUpdate(PopupUpdate),
}

impl Event {
    pub(super) fn is_current(&self) -> bool {
        match self {
            Self::Original(message) => message.source.is_active(),
            Self::PopupUpdate(update) => update.is_current(),
            Self::State(_) | Self::Refresh => true,
        }
    }
}
