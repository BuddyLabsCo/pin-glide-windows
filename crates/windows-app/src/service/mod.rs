mod delivery;
mod enrollment;
pub(crate) mod pairing_operation;
mod reconnect;
pub use pairing_operation::{PairingOperation, PairingProgress, PairingStart};
#[cfg(windows)]
pub(crate) use receiver_core::delivery::{PopupSource, ReceivedSms};
pub use receiver_core::pairing::{PairingOutcome, SessionState};
pub use receiver_core::{DeliveryStatus, service::Service};
#[cfg(windows)]
pub(crate) use reconnect::{connectivity_improved, power_changed};

#[cfg(test)]
pub(crate) mod tests;
