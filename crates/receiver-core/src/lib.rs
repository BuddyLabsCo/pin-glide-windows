#![forbid(unsafe_code)]

#[cfg(test)]
extern crate self as receiver_core;

pub mod delivery;
pub mod pairing;
#[cfg(test)]
#[path = "../tests/support/pairing_peer.rs"]
mod pairing_fixture;
mod process;
pub mod registration;
#[cfg(test)]
#[path = "../tests/support/registration_store.rs"]
mod registration_fixture;
pub mod service;
mod settings;
pub mod storage;

#[cfg(any(test, feature = "test-support"))]
pub use process::{Acquisition, BuiltInInference, ExtractionProvider, Inference};
pub use process::{
    Command, Commands, Core, DeliveryObserver, DeliveryStatus, Event, LatestOtp, PairingObserver,
    PairingOperation, PairingProgress, PairingSettings, PairingStart, PairingStatus,
    ReceptionStartup, Snapshot,
};
pub use settings::{CustomModel, ModelSource, SettingsSnapshot};
pub use storage::Storage;
