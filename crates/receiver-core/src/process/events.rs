use crate::delivery::{PopupClose, PopupUpdate, ReceivedSms};

use super::{DeliveryStatus, Snapshot};

pub enum Command {
    CancelPairing,
    SessionLocked,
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

pub(super) struct QueuedEvent {
    pub(super) event: Event,
    pub(super) extraction_revision: Option<u64>,
}

impl From<Event> for QueuedEvent {
    fn from(event: Event) -> Self {
        Self {
            event,
            extraction_revision: None,
        }
    }
}

impl QueuedEvent {
    pub(super) fn is_current(&self) -> bool {
        self.event.is_current()
    }
}

impl Event {
    pub(super) fn is_current(&self) -> bool {
        match self {
            Self::Original(message) => message.source.is_active(),
            Self::PopupUpdate(update) => update.source.is_active(),
            Self::State(_) | Self::Refresh => true,
        }
    }
}
