#![cfg(windows)]

#[path = "support/add_sender.rs"]
mod add_sender;
#[path = "support/dpapi.rs"]
mod dpapi;
#[path = "support/enrollment_restart.rs"]
mod enrollment_restart;
#[path = "support/pairing.rs"]
mod fixture;
#[path = "support/reconnect.rs"]
mod reconnect;
#[path = "support/recovery_cleanup.rs"]
mod recovery_cleanup;
#[path = "support/registration_races.rs"]
mod registration_races;
#[path = "support/mod.rs"]
mod support;
