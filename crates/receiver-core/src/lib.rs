#![forbid(unsafe_code)]

#[cfg(test)]
extern crate self as receiver_core;

#[cfg(any(test, feature = "test-support"))]
pub mod delivery;
#[cfg(not(any(test, feature = "test-support")))]
mod delivery;
#[cfg(any(test, feature = "test-support"))]
pub mod pairing;
#[cfg(not(any(test, feature = "test-support")))]
mod pairing;
#[cfg(test)]
#[path = "../tests/support/pairing_peer.rs"]
mod pairing_fixture;
mod process;
#[cfg(any(test, feature = "test-support"))]
pub mod registration;
#[cfg(not(any(test, feature = "test-support")))]
mod registration;
#[cfg(test)]
#[path = "../tests/support/registration_store.rs"]
mod registration_fixture;
#[cfg(any(test, feature = "test-support"))]
pub mod service;
#[cfg(not(any(test, feature = "test-support")))]
mod service;
mod settings;
pub mod storage;

pub use delivery::{
    Arrival, ExtractionState, Original, PopupClose, PopupSource, PopupUpdate, ReceivedSms, Sms,
};
pub use pairing::{PairingOutcome, SessionState};
#[cfg(any(test, feature = "test-support"))]
pub use process::{Acquisition, BuiltInInference, ExtractionProvider, Inference};
pub use process::{
    Command, Commands, Core, DeliveryStatus, Event, LatestOtp, PairingOperation, PairingProgress,
    PairingSettings, PairingStart, PairingStatus, ReceptionStartup, Snapshot,
};
pub use registration::{
    ReceiverRegistration, RegistrationSnapshot, RegistrationStatus, SenderDevice, SenderNameError,
};
pub use service::{
    CreateError, Service,
    delivery::{Connectivity, ConnectivitySource},
};
pub use settings::{CustomModel, ModelSource, SettingsSnapshot};
pub use storage::Storage;

#[cfg(not(any(test, feature = "test-support")))]
pub(crate) use process::PairingObserver;
#[cfg(any(test, feature = "test-support"))]
pub use process::{DeliveryObserver, PairingObserver};
