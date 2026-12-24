use std::time::{Duration, SystemTime};

use receiver_core::pairing::{
    EnrollmentAction as Action, EnrollmentEvent as Event, EnrollmentPhase as Phase,
};

const NOW: SystemTime = SystemTime::UNIX_EPOCH;
const B: &str = "restricted credential";
const R: &str = "receiver credential";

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
    use std::{fs, os::windows::fs::OpenOptionsExt};

    use receiver_core::registration::{Enrollment, PairingReference, RegistrationStore};
    use serde_json::json;

    let directory = tempfile::tempdir().unwrap();
    let platform = fixture::storage(&directory);
    let store = RegistrationStore::from_storage(platform.clone());
    let path = store.path();
    let existing = json!({
        "version": 4, "receiver_id": "receiver",
        "protected_receiver_token": (platform.protect)(b"previous-token").unwrap(),
        "active_pairings": {"previous": {"sender_id": "old-sender", "name": "未命名设备", "protected_key": (platform.protect)(&[7; 32]).unwrap()}}
    })
    .to_string();
    fs::write(path, &existing).unwrap();
    let pairing = PairingReference {
        session_id: "session",
        receiver_id: "receiver",
        pairing_id: "new",
        sender_id: "new-sender",
    };
    store
        .commit_provisional(&pairing, &[42; 32], false)
        .unwrap();
    let mut pending = Enrollment::new(
        "https://fixture.invalid".into(),
        pairing.session_id.into(),
        pairing.receiver_id.into(),
        "operation".into(),
        NOW,
        (platform.protect)(B.as_bytes()).unwrap(),
    );
    store.save_enrollment(&pending).unwrap();
    pending.phase = Phase::Issued((platform.protect)(R.as_bytes()).unwrap());
    store.save_enrollment(&pending).unwrap();

    // Allow readers while denying the delete sharing needed for atomic replacement.
    let in_use = fs::OpenOptions::new()
        .read(true)
        .share_mode(1)
        .open(path)
        .unwrap();
    assert!(store.finish_enrollment("operation", true).is_err());
    assert_eq!(fs::read_to_string(path).unwrap(), existing);
    drop(in_use);

    let reopened = RegistrationStore::from_storage(platform);
    assert_eq!(reopened.enrollment().unwrap().unwrap().phase, pending.phase);
    assert_eq!(
        reopened
            .finish_enrollment("operation", true)
            .unwrap()
            .as_deref(),
        Some("new")
    );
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
    assert!(!reopened.has_pending_enrollment());
}

#[cfg(windows)]
#[path = "support/storage.rs"]
mod fixture;
