use crate::delivery::{PopupClose, PopupUpdate, ReceivedSms};

use super::{DeliveryStatus, Snapshot};

pub enum Command {
    CancelPairing,
    SessionLocked,
    SessionUnlocked { epoch: u64 },
    PopupClosed { order: u64, reason: PopupClose },
    Refresh,
    Delivery(DeliveryStatus),
    Received(ReceivedSms),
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
