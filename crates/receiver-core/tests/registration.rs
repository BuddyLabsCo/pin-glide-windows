use std::{
    fs,
    time::{Duration, Instant, SystemTime},
};

use receiver_core::{
    Core,
    registration::{
        Enrollment, PairingReference, RegistrationStatus, RegistrationStore, SenderNameError,
    },
};
use serde_json::json;
use tempfile::tempdir;

#[path = "support/storage.rs"]
mod platform;
use platform::storage;

#[test]
fn a_rename_survives_restart_and_key_loss_stays_local_to_its_pairing() {
    let directory = tempdir().unwrap();
    let platform = storage(&directory);
    let path = directory.path().join("registration.json");
    let saved = json!({
        "version": 4,
        "receiver_id": "receiver",
        "protected_receiver_token": (platform.protect)(b"receiver-token").unwrap(),
        "active_pairings": {
            "first": {"sender_id":"second", "name":"Home", "protected_key":(platform.protect)(&[7; 32]).unwrap()},
            "lost": {"sender_id":"other", "name":"Spare", "protected_key":[1, 2]},
            "second": {"sender_id":"first", "name":"Work", "protected_key":(platform.protect)(&[8; 32]).unwrap()}
        }
    });
    fs::write(&path, saved.to_string()).unwrap();
    let core = Core::start(platform.clone(), true, || {}).unwrap();
    let registration = core.registration();
    let before = registration.snapshot().unwrap();
    assert_eq!(before.status, RegistrationStatus::Registered);
    assert_eq!(
        before
            .pairings
            .iter()
            .map(|device| (
                device.pairing_id.as_str(),
                device.name.as_str(),
                device.needs_repair
            ))
            .collect::<Vec<_>>(),
        [
            ("first", "Home", false),
            ("lost", "Spare", true),
            ("second", "Work", false)
        ]
    );
    registration
        .rename_sender("second", &" Office ".encode_utf16().collect::<Vec<_>>())
        .unwrap();
    drop(core);

    let reopened = Core::start(platform, true, || {}).unwrap();
    let mut expected = before;
    expected.pairings[2].name = "Office".into();
    assert_eq!(reopened.registration().snapshot().unwrap(), expected);
    let committed: serde_json::Value = serde_json::from_slice(&fs::read(path).unwrap()).unwrap();
    assert_eq!(
        committed["protected_receiver_token"],
        saved["protected_receiver_token"]
    );
    for id in ["first", "lost", "second"] {
        for field in ["sender_id", "protected_key"] {
            assert_eq!(
                committed["active_pairings"][id][field],
                saved["active_pairings"][id][field]
            );
        }
    }
}

#[test]
fn saves_only_a_valid_unique_sender_name_and_preserves_it_on_failure() {
    use SenderNameError::{Duplicate, Empty, InvalidCharacter, TooLong};

    let directory = tempdir().unwrap();
    let path = directory.path().join("registration.json");
    fs::write(
        &path,
        json!({
            "version": 4,
            "receiver_id": "receiver",
            "active_pairings": {
                "first": {"sender_id": "sender-1", "protected_key": [], "name": "Σender"},
                "second": {"sender_id": "sender-2", "protected_key": [], "name": "未命名设备-2"}
            }
        })
        .to_string(),
    )
    .unwrap();
    let store = RegistrationStore::from_storage(storage(&directory));
    for (input, expected) in [
        ("\u{3000}\t".encode_utf16().collect::<Vec<_>>(), Empty),
        ("ςENDER".encode_utf16().collect(), Duplicate),
        ("🚀".repeat(41).encode_utf16().collect(), TooLong),
        (vec![0xd800], InvalidCharacter),
    ] {
        assert!(matches!(store.rename_sender("second", &input), Err(error) if error == expected));
        assert_eq!(store.snapshot().unwrap().pairings[1].name, "未命名设备-2");
    }
    let name = "🚀".repeat(40);
    store
        .rename_sender(
            "second",
            &format!("　{name}\t").encode_utf16().collect::<Vec<_>>(),
        )
        .unwrap();
    assert_eq!(
        RegistrationStore::from_storage(storage(&directory))
            .snapshot()
            .unwrap()
            .pairings[1]
            .name,
        name
    );
}

#[test]
fn refuses_unreadable_and_newer_registration_files_without_overwriting_them() {
    let directory = tempdir().unwrap();
    let path = directory.path().join("registration.json");
    let store = RegistrationStore::from_storage(storage(&directory));
    for content in [
        "broken JSON",
        r#"{"version":5,"active_pairings":{}}"#,
        r#"{"version":2,"active_pairings":{"unknown":{"protected_key":"invalid"}}}"#,
    ] {
        fs::write(&path, content).unwrap();
        assert!(store.snapshot().is_err());
        assert_eq!(
            store.rename_sender("second", &"Office".encode_utf16().collect::<Vec<_>>()),
            Err(SenderNameError::Storage)
        );
        let result = store.commit_provisional(&reference("session"), &[42; 32], false);
        assert_eq!(result.is_err(), content.contains(r#""version":5"#));
        assert_eq!(fs::read_to_string(&path).unwrap(), content);
    }
}

#[test]
fn unknown_pending_and_cleanup_formats_survive_registration_edits() {
    let directory = tempdir().unwrap();
    let store = RegistrationStore::from_storage(storage(&directory));
    let pending = store.path().with_extension("pending.json");
    let journal = store.path().with_extension("cleanup.json");
    let future = r#"{"version":5,"active_pairings":{}}"#;
    fs::write(&pending, future).unwrap();
    assert!(
        store
            .commit_provisional(&reference("new"), &[42; 32], false)
            .is_err()
    );
    assert_eq!(fs::read_to_string(pending).unwrap(), future);

    let original = json!({
        "version":4, "receiver_id":"receiver",
        "active_pairings":{"working":{"sender_id":"sender", "name":"Home", "protected_key":[]}}
    })
    .to_string();
    let unknown = r#"[{"Revoked":{"receiver_id":"other","generation":2}}]"#;
    fs::write(store.path(), &original).unwrap();
    fs::write(&journal, unknown).unwrap();
    assert_eq!(
        store.rename_sender("working", &"Office".encode_utf16().collect::<Vec<_>>()),
        Err(SenderNameError::Storage)
    );
    assert_eq!(fs::read_to_string(store.path()).unwrap(), original);
    assert_eq!(fs::read_to_string(journal).unwrap(), unknown);
}

#[test]
fn failed_staging_keeps_the_committed_name_and_the_pending_enrollment() {
    let directory = tempdir().unwrap();
    let platform = storage(&directory);
    let path = directory.path().join("registration.json");
    let staged = path.with_extension("pending.json");
    let saved = json!({
        "version": 4,
        "receiver_id": "receiver",
        "protected_receiver_token": (platform.protect)(b"current-token").unwrap(),
        "active_pairings": {
            "working": {"sender_id":"sender", "name":"Phone", "protected_key":(platform.protect)(&[7; 32]).unwrap()}
        }
    });
    fs::write(&path, saved.to_string()).unwrap();
    let store = RegistrationStore::from_storage(platform.clone());
    let pairing = reference("first");
    store
        .commit_provisional(&pairing, &[42; 32], false)
        .unwrap();
    let mut enrollment = Enrollment::new(
        "https://fixture.invalid".into(),
        pairing.session_id.into(),
        pairing.receiver_id.into(),
        "operation".into(),
        SystemTime::now(),
        (platform.protect)(b"restricted").unwrap(),
    );
    store.save_enrollment(&enrollment).unwrap();
    let before = fs::read(&staged).unwrap();
    store
        .rename_sender("working", &"Office".encode_utf16().collect::<Vec<_>>())
        .unwrap();
    let committed = fs::read(&path).unwrap();

    // A pre-epoch SystemTime fails serialization midway through the staged file.
    enrollment.expires_at = SystemTime::UNIX_EPOCH - Duration::from_secs(1);
    assert!(store.save_enrollment(&enrollment).is_err());
    assert_eq!(fs::read(&staged).unwrap(), before);
    assert_eq!(fs::read(&path).unwrap(), committed);
    let reopened = RegistrationStore::from_storage(platform);
    assert_eq!(reopened.snapshot().unwrap().pairings[0].name, "Office");
    assert_eq!(
        reopened.enrollment().unwrap().unwrap().operation_id,
        "operation"
    );
}

#[test]
fn restart_applies_and_retires_saved_cleanup_without_a_delivery_connection() {
    let directory = tempdir().unwrap();
    let platform = storage(&directory);
    let path = directory.path().join("registration.json");
    let journal = path.with_extension("cleanup.json");
    let key = (platform.protect)(&[7; 32]).unwrap();
    let previous = json!({
        "version": 3, "receiver_id":"receiver",
        "protected_receiver_token":(platform.protect)(b"receiver-token").unwrap(),
        "active_pairings": {
            "removed": {"sender_id":"one", "protected_key":key},
            "kept": {"sender_id":"two", "protected_key":key, "name":"Office"}
        }
    });
    fs::write(&path, previous.to_string()).unwrap();
    fs::write(
        &journal,
        json!([{"PairingRemoved":{
            "receiver_id":"receiver", "pairing_id":"removed", "sender_id":"one"
        }}])
        .to_string(),
    )
    .unwrap();

    let core = Core::start(platform, false, || {}).unwrap();
    let snapshot = core.registration().snapshot().unwrap();
    assert_eq!(snapshot.pairings.len(), 1);
    assert_eq!(snapshot.pairings[0].name, "Office");
    let deadline = Instant::now() + Duration::from_secs(3);
    while journal.exists() {
        assert!(
            Instant::now() < deadline,
            "Core did not finish pending cleanup"
        );
        std::thread::sleep(Duration::from_millis(10));
    }
    let saved: serde_json::Value = serde_json::from_slice(&fs::read(path).unwrap()).unwrap();
    assert_eq!(
        saved["active_pairings"],
        json!({"kept":previous["active_pairings"]["kept"]})
    );
    assert_eq!(saved["version"], 4);
}

fn reference(session_id: &str) -> PairingReference<'_> {
    PairingReference {
        session_id,
        receiver_id: "provisional-receiver",
        pairing_id: "provisional-pairing",
        sender_id: "provisional-sender",
    }
}
