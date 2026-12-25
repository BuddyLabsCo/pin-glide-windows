#![cfg(feature = "test-support")]

#[path = "pairing_operation/add_sender.rs"]
mod add_sender;
#[path = "pairing_operation/delivery.rs"]
mod delivery;
#[path = "support/pairing_peer.rs"]
mod fixture;
#[path = "pairing_operation/ownership.rs"]
mod ownership;
#[path = "pairing_operation/restart.rs"]
mod restart;
#[path = "support/storage.rs"]
mod test_storage;

use std::{fs, io::BufReader, path::PathBuf, sync::mpsc, time::Duration};

use fixture::*;
use receiver_core::{
    Core, PairingProgress, PairingSettings, PairingStart, PairingStatus,
    pairing::{PairingOutcome, SessionState},
    service::{Service, delivery::ConnectivitySource},
};
use serde_json::{Value, json};
use tempfile::tempdir;
use tokio_tungstenite::tungstenite::protocol::{CloseFrame, frame::coding::CloseCode};

#[derive(Clone, Copy)]
enum Scenario {
    Ready,
    MalformedRegistration,
    Occupied,
    TransientUpgrade,
    WriteRejected,
    ClosedBeforeCancellation,
    ClosedWithoutTerminalState,
    UnexpectedCloseDuringReport,
    MissingHttpSenderConfirmation,
    MissingWssSenderConfirmation,
    ResumeUncertain,
    RejectRedemption,
    RejectUpgrade,
}

impl Scenario {
    fn definitive_rejection(self) -> bool {
        matches!(self, Self::RejectRedemption | Self::RejectUpgrade)
    }
}

#[test]
fn completes_only_after_the_exported_key_is_committed() {
    exercise(
        Scenario::Ready,
        PairingOutcome::KeyConfirmed(SessionState::Completed),
    );
    exercise(Scenario::WriteRejected, PairingOutcome::Failed);
}

#[test]
fn resumes_the_uncertain_redemption_once_after_restart() {
    exercise(
        Scenario::ResumeUncertain,
        PairingOutcome::KeyConfirmed(SessionState::Completed),
    );
}

#[test]
fn retries_an_occupied_delivery_slot_without_redeeming_again() {
    exercise(
        Scenario::Occupied,
        PairingOutcome::KeyConfirmed(SessionState::Completed),
    );
}

#[test]
fn transient_upgrade_responses_retry_the_saved_r_without_redeeming_again() {
    exercise(
        Scenario::TransientUpgrade,
        PairingOutcome::KeyConfirmed(SessionState::Completed),
    );
}

#[test]
fn rejects_definitive_failures_during_enrollment() {
    for scenario in [Scenario::RejectRedemption, Scenario::RejectUpgrade] {
        exercise(scenario, PairingOutcome::Failed);
    }
}

#[test]
fn replaces_malformed_registration_after_the_delivery_upgrade() {
    exercise(
        Scenario::MalformedRegistration,
        PairingOutcome::KeyConfirmed(SessionState::Completed),
    );
}

#[test]
fn post_claim_cancellation_overrides_an_earlier_http_410() {
    exercise(Scenario::ClosedBeforeCancellation, PairingOutcome::Canceled);
}

#[test]
fn expires_at_the_session_deadline_without_a_terminal_state() {
    exercise(
        Scenario::ClosedWithoutTerminalState,
        PairingOutcome::Expired,
    );
}

#[test]
fn fails_when_wss_closes_without_a_terminal_state_during_completion() {
    exercise(
        Scenario::UnexpectedCloseDuringReport,
        PairingOutcome::Failed,
    );
}

#[test]
fn an_activated_snapshot_requires_both_confirmations_on_each_transport() {
    exercise(
        Scenario::MissingHttpSenderConfirmation,
        PairingOutcome::Failed,
    );
    exercise(
        Scenario::MissingWssSenderConfirmation,
        PairingOutcome::Failed,
    );
}

fn exercise(scenario: Scenario, expected: PairingOutcome) {
    let directory = tempdir().unwrap();
    let path = directory.path().join("registration.json");
    let active = json!({
        "version": 4,
        "receiver_id": "previous-receiver",
        "protected_receiver_token": [66, 77],
        "active_pairings": {
            "previous-pairing": {"sender_id": "previous-sender", "protected_key": [55, 66], "name": "Previous"}
        },
        "provisional_pairing": {
            "session_id": "old-session", "receiver_id": "previous-receiver",
            "pairing_id": "old-provisional", "sender_id": "old-sender",
            "protected_key": protect(&[77; 32])
        }
    });
    if matches!(scenario, Scenario::MalformedRegistration) {
        fs::write(&path, br#"{"version":"#).unwrap();
    } else if scenario.definitive_rejection() {
        fs::write(&path, serde_json::to_vec(&active).unwrap()).unwrap();
    }
    let (send_qr, qr) = mpsc::channel();
    let (attempt_sent, first_attempt) = mpsc::channel();
    let (finished, terminal) = mpsc::channel();
    let (service, server) =
        confirmation_service(qr, path.clone(), scenario, attempt_sent, terminal);
    let storage = test_storage::storage(&directory);
    let mut core = Core::start(storage.clone(), true, || {}).unwrap();
    let start = |core: &Core, phase| {
        core.start_pairing(Some(service.clone()), phase, settings())
            .unwrap()
    };
    let mut operation = start(&core, PairingStart::Fresh);
    let until = std::time::Instant::now() + Duration::from_secs(10);
    let mut send_qr = Some(send_qr);
    let actual = loop {
        match operation.progress() {
            PairingProgress::Waiting { .. } if send_qr.is_some() => {
                let (code, _) = operation.qr().expect("QR after waiting progress");
                if matches!(scenario, Scenario::Ready) {
                    let connectivity = ConnectivitySource::default();
                    assert_eq!(
                        core.start_reception(
                            Some(service.clone()),
                            &connectivity,
                            || Some(7),
                            || None
                        )
                        .unwrap(),
                        receiver_core::ReceptionStartup::PendingEnrollment {
                            recovering_receiver: false
                        }
                    );
                }
                let (reopened, _) = core
                    .enrollment_operation()
                    .unwrap()
                    .qr()
                    .expect("same QR after reopening");
                assert!(std::sync::Arc::ptr_eq(&code, &reopened));
                send_qr.take().unwrap().send(decode_qr(&code)).unwrap();
            }
            PairingProgress::Finished(outcome) => break outcome,
            PairingProgress::Completed { pairing_id } => break completed_pairing(&pairing_id),
            _ => {}
        }
        if first_attempt.try_recv().is_ok() {
            assert_eq!(core.snapshot().pairing, Some(PairingStatus::Registering));
            core.stop();
            drop(core);
            core = Core::start(storage.clone(), true, || {}).unwrap();
            operation = start(&core, PairingStart::ResumePending);
        }
        assert!(std::time::Instant::now() < until, "pairing did not finish");
        std::thread::sleep(Duration::from_millis(10));
    };
    let _ = finished.send(());
    assert_eq!(actual, expected);
    assert_eq!(
        core.snapshot().pairing,
        Some(PairingStatus::Finished(expected))
    );
    if matches!(scenario, Scenario::WriteRejected) {
        assert_eq!(fs::read(&path).unwrap(), br#"{"version":99}"#);
    } else if scenario.definitive_rejection() {
        assert_rejection_preserves_registration(&path, &active);
    }
    server.join().unwrap();
    if matches!(
        scenario,
        Scenario::Ready
            | Scenario::Occupied
            | Scenario::ResumeUncertain
            | Scenario::TransientUpgrade
            | Scenario::MalformedRegistration
    ) {
        delivery::assert_original(&core, &path);
    }
    core.stop();
}

fn completed_pairing(pairing_id: &str) -> PairingOutcome {
    assert_eq!(pairing_id, "pairing-1");
    PairingOutcome::KeyConfirmed(SessionState::Completed)
}

fn assert_rejection_preserves_registration(path: &std::path::Path, active: &Value) {
    let stored = read_registration(path);
    assert!(stored["enrollment"].is_null());
    assert!(!path.with_extension("pending.json").exists());
    for field in [
        "receiver_id",
        "protected_receiver_token",
        "active_pairings",
        "provisional_pairing",
    ] {
        assert_eq!(stored[field], active[field]);
    }
}

#[path = "pairing_operation/confirmation_peer.rs"]
mod confirmation_peer;
use confirmation_peer::confirmation_service;

fn settings() -> PairingSettings {
    PairingSettings {
        connectivity: ConnectivitySource::default(),
        unlocked_epoch: || Some(7),
        test_code: || None,
    }
}

fn wait_for(mut ready: impl FnMut() -> bool, message: &str) {
    let deadline = std::time::Instant::now() + Duration::from_secs(10);
    while !ready() {
        assert!(std::time::Instant::now() < deadline, "{message}");
        std::thread::sleep(Duration::from_millis(10));
    }
}

fn read_registration(path: &std::path::Path) -> Value {
    serde_json::from_slice(&fs::read(path).unwrap()).unwrap()
}

fn protect(bytes: &[u8]) -> Vec<u8> {
    bytes.iter().map(|byte| !byte).collect()
}

fn unprotect(blob: &Value) -> Vec<u8> {
    protect(&serde_json::from_value::<Vec<u8>>(blob.clone()).unwrap())
}
