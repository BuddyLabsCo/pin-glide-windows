#![cfg(feature = "test-support")]

use std::{
    fs,
    path::PathBuf,
    time::{Duration, SystemTime},
};

use receiver_core::{
    Core, DeliveryStatus, PairingStatus,
    pairing::{
        EnrollmentAction as Action, EnrollmentEvent as Event, EnrollmentPhase as Phase,
        PairingOutcome,
    },
    registration::{PairingReference, ReceiverStartup, RegistrationStore},
};
use serde_json::{Value, json};

const NOW: SystemTime = SystemTime::UNIX_EPOCH;
const B: &str = "restricted credential";
const R: &str = "receiver credential";

#[test]
fn startup_distinguishes_absent_unreadable_pending_and_registered_storage() {
    let directory = tempfile::tempdir().unwrap();
    let core = Core::start(fixture::storage(&directory), true, || {}).unwrap();
    let store = core.registration();
    assert!(matches!(store.startup(), ReceiverStartup::Unregistered));
    assert!(matches!(
        core.resume_pending_enrollment(),
        Err(PairingOutcome::EnrollmentUnavailable)
    ));

    let path = store.path();
    let invalid = br#"{"version":99}"#;
    fs::write(path, invalid).unwrap();
    assert!(matches!(store.startup(), ReceiverStartup::Unavailable));
    assert!(matches!(
        core.resume_pending_enrollment(),
        Err(PairingOutcome::EnrollmentUnavailable)
    ));
    assert_eq!(
        core.snapshot().pairing,
        Some(PairingStatus::Finished(
            PairingOutcome::EnrollmentUnavailable
        ))
    );
    assert_eq!(fs::read(path).unwrap(), invalid);
    fs::remove_file(path).unwrap();

    save_pending_attempt(store, true);
    let legacy = fs::read(path).unwrap();
    assert!(matches!(
        store.startup(),
        ReceiverStartup::PendingEnrollment {
            recovering_receiver: false
        }
    ));
    let (attempt, enrollment) = core.resume_pending_enrollment().unwrap();
    assert_eq!(enrollment.operation_id, "operation");
    drop(attempt);
    assert_eq!(fs::read(path).unwrap(), legacy);
    store.finish_enrollment("operation", false).unwrap();
    let ReceiverStartup::Registered(credential) = store.startup() else {
        panic!("startup lost the committed Receiver");
    };
    assert_eq!(credential.receiver_id(), "receiver");
}

#[test]
fn startup_reports_why_a_saved_receiver_cannot_receive() {
    let directory = tempfile::tempdir().unwrap();
    let store = RegistrationStore::from_storage(fixture::storage(&directory));
    let protected = (store.storage().protect)(R.as_bytes()).unwrap();
    for (flags, expected) in [
        (json!({}), DeliveryStatus::MissingCredential),
        (json!({"receiver_revoked": true}), DeliveryStatus::Revoked),
        (
            json!({"receiver_credential_rejected": true, "protected_receiver_token": protected}),
            DeliveryStatus::Credential,
        ),
    ] {
        let mut stored = json!({"version": 6, "receiver_id": "receiver", "active_pairings": {}});
        stored
            .as_object_mut()
            .unwrap()
            .extend(flags.as_object().unwrap().clone());
        fs::write(store.path(), stored.to_string()).unwrap();
        assert!(
            matches!(store.startup(), ReceiverStartup::UnusableCredential(status) if status == expected)
        );
    }
}

#[test]
fn only_an_uncertain_original_attempt_can_retransmit_before_expiry() {
    let expires = NOW + Duration::from_secs(1);
    assert_eq!(
        Phase::Attempt0(B).advance(Event::Start, NOW, expires),
        Action::Redeem(0, Phase::Attempt0(B))
    );
    for event in [Event::Uncertain, Event::Resume] {
        assert_eq!(
            Phase::Attempt0(B).advance(event, NOW, expires),
            Action::Redeem(1, Phase::Attempt1(B))
        );
    }
    for event in [Event::Start, Event::Uncertain, Event::Resume] {
        assert_eq!(
            Phase::Attempt0(B).advance(event, expires, expires),
            Action::Fail
        );
    }
    for event in [Event::Uncertain, Event::Resume] {
        assert_eq!(
            Phase::Attempt1(B).advance(event, NOW, expires),
            Action::Fail
        );
    }
    assert_eq!(
        Phase::Attempt0(B).advance(Event::Rejected, NOW, expires),
        Action::Fail
    );
}

#[test]
fn only_the_issued_credential_can_connect() {
    for phase in [Phase::Attempt0(B), Phase::Attempt1(B)] {
        assert_eq!(
            phase.advance(Event::Issued(R), NOW, NOW),
            Action::Connect(Phase::Issued(R))
        );
    }
    assert_eq!(
        Phase::Issued(R).advance(Event::Resume, NOW, NOW),
        Action::Connect(Phase::Issued(R))
    );
}

#[cfg(windows)]
#[test]
fn failed_promotion_preserves_the_committed_registration_and_can_retry() {
    let directory = tempfile::tempdir().unwrap();
    let platform = fixture::storage(&directory);
    let store = RegistrationStore::from_storage(platform.clone());
    let path = store.path();
    let existing = json!({
        "version": 4, "receiver_id": "receiver",
        "protected_receiver_token": (platform.protect)(b"previous-token").unwrap(),
        "active_pairings": {"previous": {"sender_id": "old-sender", "name": "未命名设备", "protected_key": (platform.protect)(&[7; 32]).unwrap()}}
    });
    fs::write(path, existing.to_string()).unwrap();
    let pairing = PairingReference {
        session_id: "session",
        receiver_id: "receiver",
        pairing_id: "new",
        sender_id: "new-sender",
    };
    let pending = enrollment::stage_enrollment(&store, &pairing, NOW);
    store.save_enrollment(&pending, &pending.phase).unwrap();
    let issued = Phase::Issued((platform.protect)(R.as_bytes()).unwrap());
    store.save_enrollment(&pending, &issued).unwrap();

    let in_use = block_replacement(path);
    assert!(store.finish_enrollment("operation", true).is_err());
    assert_eq!(fs::read_to_string(path).unwrap(), existing.to_string());
    drop(in_use);

    let reopened = RegistrationStore::from_storage(platform.clone());
    assert_eq!(reopened.enrollment().unwrap().unwrap().phase, issued);
    assert_eq!(
        reopened
            .finish_enrollment("operation", true)
            .unwrap()
            .as_deref(),
        Some("new")
    );
    let reopened = RegistrationStore::from_storage(platform);
    let snapshot = reopened.snapshot().unwrap();
    assert_eq!(snapshot.pairings.len(), 2);
    assert_eq!(
        snapshot
            .pairings
            .iter()
            .find(|entry| entry.pairing_id == "new")
            .unwrap()
            .name,
        "未命名设备-2"
    );
    let stored: Value = serde_json::from_slice(&fs::read(reopened.path()).unwrap()).unwrap();
    let unprotect = |value: &Value| {
        let protected: Vec<u8> = serde_json::from_value(value.clone()).unwrap();
        (reopened.storage().unprotect)(&protected).unwrap()
    };
    assert_eq!(
        unprotect(&stored["protected_receiver_token"]).as_slice(),
        R.as_bytes()
    );
    assert_eq!(
        unprotect(&stored["active_pairings"]["new"]["protected_key"]).as_slice(),
        &enrollment::PAIRING_KEY
    );
    assert_eq!(
        stored["active_pairings"]["previous"],
        existing["active_pairings"]["previous"]
    );
    assert!(!reopened.has_pending_enrollment());
}

#[test]
fn rejection_preserves_unknown_marker_bytes_and_cleans_the_pending_attempt() {
    for legacy in [false, true] {
        let directory = tempfile::tempdir().unwrap();
        let platform = fixture::storage(&directory);
        let store = RegistrationStore::from_storage(platform.clone());
        let path = save_pending_attempt(&store, legacy);
        let marker = path.with_extension("rejected.json");
        let unknown = br#"{"version":2,"operation":"previous"}"#;
        fs::write(&marker, unknown).unwrap();
        assert!(store.enrollment().is_err());

        #[cfg(windows)]
        {
            let blocked = block_replacement(&path);
            assert!(store.finish_enrollment("operation", false).is_err());
            assert_eq!(fs::read(&marker).unwrap(), unknown);
            drop(blocked);
        }
        assert!(
            store
                .finish_enrollment("operation", false)
                .unwrap()
                .is_none()
        );
        assert_eq!(fs::read(&marker).unwrap(), unknown);
        let reopened = RegistrationStore::from_storage(platform);
        assert!(reopened.enrollment().unwrap().is_none());
        if legacy {
            assert!(reopened.receiver_credential().is_ok());
        } else {
            assert!(!path.exists());
        }
    }
}

#[cfg(windows)]
#[test]
fn legacy_rejection_with_blocked_cleanup_preserves_the_receiver_and_allows_add_sender() {
    let directory = tempfile::tempdir().unwrap();
    let platform = fixture::storage(&directory);
    let store = RegistrationStore::from_storage(platform.clone());
    let path = save_pending_attempt(&store, true);
    let prior = fs::read(&path).unwrap();
    let blocked = block_replacement(&path);
    assert!(
        store
            .finish_enrollment("operation", false)
            .unwrap()
            .is_none()
    );
    assert_eq!(fs::read(&path).unwrap(), prior);
    drop(blocked);

    let reopened = RegistrationStore::from_storage(platform);
    assert!(reopened.enrollment().unwrap().is_none());
    assert_eq!(
        reopened.receiver_credential().unwrap().receiver_id(),
        "receiver"
    );
    let sender = PairingReference {
        session_id: "add",
        receiver_id: "receiver",
        pairing_id: "added",
        sender_id: "another-sender",
    };
    reopened
        .commit_provisional(&sender, &enrollment::PAIRING_KEY, true)
        .unwrap();
    assert_eq!(
        reopened
            .finish_add_sender("add", "receiver", true)
            .unwrap()
            .as_deref(),
        Some("added")
    );

    let before: Value = serde_json::from_slice(&prior).unwrap();
    let after: Value = serde_json::from_slice(&fs::read(path).unwrap()).unwrap();
    assert_eq!(
        after["protected_receiver_token"],
        before["protected_receiver_token"]
    );
    assert_eq!(
        after["active_pairings"]["previous"],
        before["active_pairings"]["previous"]
    );
    assert_eq!(
        after["active_pairings"]["added"]["sender_id"],
        "another-sender"
    );
    assert!(after["enrollment"].is_null());
}

#[cfg(windows)]
fn block_replacement(path: &std::path::Path) -> fs::File {
    use std::os::windows::fs::OpenOptionsExt;

    // Allow readers while denying the delete sharing needed for atomic replacement.
    fs::OpenOptions::new()
        .read(true)
        .share_mode(1)
        .open(path)
        .unwrap()
}

fn save_pending_attempt(store: &RegistrationStore, legacy: bool) -> PathBuf {
    let pairing = PairingReference {
        session_id: "pending",
        receiver_id: "receiver",
        pairing_id: "candidate",
        sender_id: "candidate-sender",
    };
    let attempt =
        enrollment::stage_enrollment(store, &pairing, SystemTime::now() + Duration::from_secs(30));
    store.save_enrollment(&attempt, &attempt.phase).unwrap();
    let pending = store.path().with_extension("pending.json");
    if !legacy {
        return pending;
    }
    let mut legacy: Value = serde_json::from_slice(&fs::read(&pending).unwrap()).unwrap();
    let protect = store.storage().protect;
    legacy["version"] = json!(3);
    legacy["receiver_id"] = json!("receiver");
    legacy["protected_receiver_token"] = json!(protect(R.as_bytes()).unwrap());
    legacy["active_pairings"] = json!({
        "previous": {"sender_id":"old-sender", "name":"Phone", "protected_key":protect(&[7; 32]).unwrap()}
    });
    fs::write(store.path(), legacy.to_string()).unwrap();
    fs::remove_file(pending).unwrap();
    store.path().to_owned()
}

#[path = "support/enrollment.rs"]
mod enrollment;
#[path = "support/storage.rs"]
mod fixture;
