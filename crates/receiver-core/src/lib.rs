#![forbid(unsafe_code)]

#[cfg(test)]
extern crate self as receiver_core;

pub mod delivery;
pub mod pairing;
mod process;
pub mod registration;
pub mod service;
mod settings;
pub mod storage;

#[cfg(any(test, feature = "test-support"))]
pub use process::{Acquisition, BuiltInInference, ExtractionProvider, Inference};
pub use process::{
    Command, Commands, Core, DeliveryObserver, DeliveryStatus, Event, PairingObserver,
    PairingStatus, Snapshot,
};
pub use settings::{CustomModel, ModelSource, SettingsSnapshot};
pub use storage::Storage;
