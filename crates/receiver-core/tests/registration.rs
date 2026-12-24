use std::{
    fs,
    sync::{Arc, Mutex},
    time::{Duration, Instant, SystemTime},
};

use aes_gcm::{Aes256Gcm, KeyInit, Nonce, aead::Aead};
use base64::{Engine, engine::general_purpose::STANDARD};
use receiver_core::{
    Core,
    delivery::{Arrival, Envelope, Inbox, Original},
    registration::{
        Enrollment, PairingReference, RegistrationStatus, RegistrationStore, SenderNameError,
    },
};
use serde_json::{Value, json};
use tempfile::tempdir;

#[path = "support/storage.rs"]
mod platform;
use platform::storage;

const UNKNOWN_JOURNAL: &str = r#"[{"Revoked":{"receiver_id":"other","generation":2}}]"#;

#[test]
fn readiness_requires_at_least_one_usable_pairing_key() {
    let directory = tempdir().unwrap();
    let platform = storage(&directory);
    let store = RegistrationStore::from_storage(platform.clone());
    let mut saved = json!({
        "version": 4,
        "receiver_id": "receiver",
        "active_pairings": {
            "lost": {"sender_id": "sender", "protected_key": [1, 2], "name": "Lost"},
            "blank": {"sender_id": " \t", "protected_key": (platform.protect)(&[7; 32]).unwrap(), "name": "Blank"}
        }
    });
    fs::write(store.path(), saved.to_string()).unwrap();
    assert!(!store.has_pairings().unwrap());
    assert_eq!(
        store.connected_delivery_status("receiver"),
        receiver_core::DeliveryStatus::Unregistered
    );

    saved["active_pairings"]["usable"] = json!({
        "sender_id": "other",
        "protected_key": (platform.protect)(&[7; 32]).unwrap(),
        "name": "Usable"
    });
    fs::write(store.path(), saved.to_string()).unwrap();
    assert!(store.has_pairings().unwrap());
    assert_eq!(
        store.connected_delivery_status("receiver"),
        receiver_core::DeliveryStatus::Ready
    );
}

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
    let nonce = [3; 12];
    let ciphertext = Aes256Gcm::new((&[8; 32]).into())
        .encrypt(
            &Nonce::from(nonce),
            br#"{"type":"verification_message","smsText":"Test SMS"}"#.as_slice(),
        )
        .unwrap();
    let envelope = Envelope {
        pairing_id: "second",
        crypto_version: 1,
        nonce: &STANDARD.encode(nonce),
        ciphertext: &STANDARD.encode(ciphertext),
    };
    let Ok((original, name)) = registration.receive(
        "receiver",
        "first",
        Arrival::capture(None),
        envelope,
        &Default::default(),
    ) else {
        panic!("failed to authenticate the renamed Sender");
    };
    assert_eq!(original.body, "Test SMS");
    assert_eq!(name, "Office");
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
    fs::write(store.path(), &original).unwrap();
    fs::write(&journal, UNKNOWN_JOURNAL).unwrap();
    assert_eq!(
        store.rename_sender("working", &"Office".encode_utf16().collect::<Vec<_>>()),
        Err(SenderNameError::Storage)
    );
    assert_eq!(fs::read_to_string(store.path()).unwrap(), original);
    assert_eq!(fs::read_to_string(journal).unwrap(), UNKNOWN_JOURNAL);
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
    let removal = json!([{"PairingRemoved":{
        "receiver_id":"receiver", "pairing_id":"removed", "sender_id":"one"
    }}])
    .to_string();
    fs::write(&journal, UNKNOWN_JOURNAL).unwrap();
    let old = Core::start(platform.clone(), false, || {}).unwrap();
    assert!(old.registration().snapshot().is_err());
    drop(old);
    assert_eq!(fs::read_to_string(&journal).unwrap(), UNKNOWN_JOURNAL);

    fs::write(&journal, &removal).unwrap();
    // Allow the previous one-second retry deadline to pass with no live Core.
    std::thread::sleep(Duration::from_millis(1250));
    assert_eq!(fs::read_to_string(&path).unwrap(), previous.to_string());
    assert_eq!(fs::read_to_string(&journal).unwrap(), removal);

    let core = Core::start(platform, false, || {}).unwrap();
    let snapshot = core.registration().snapshot().unwrap();
    assert_eq!(snapshot.pairings.len(), 1);
    assert_eq!(snapshot.pairings[0].name, "Office");
    wait_for_cleanup(&journal);
    let saved: serde_json::Value = serde_json::from_slice(&fs::read(path).unwrap()).unwrap();
    assert_eq!(
        saved["active_pairings"],
        json!({"kept":previous["active_pairings"]["kept"]})
    );
    assert_eq!(saved["version"], 4);
}

#[test]
fn stopping_one_owner_keeps_cleanup_available_to_the_other() {
    let directory = tempdir().unwrap();
    let path = directory.path().join("registration.json");
    let journal = path.with_extension("cleanup.json");
    fs::write(
        &path,
        r#"{"version":4,"receiver_id":"receiver","active_pairings":{}}"#,
    )
    .unwrap();
    fs::write(&journal, UNKNOWN_JOURNAL).unwrap();
    let first = Core::start(storage(&directory), true, || {}).unwrap();
    let other = Core::start(storage(&directory), true, || {}).unwrap();
    first.stop();
    drop(first);
    assert!(other.registration().snapshot().is_err());
    fs::write(&journal, r#"[{"Revoked":{"receiver_id":"receiver"}}]"#).unwrap();
    wait_for_cleanup(&journal);
    assert!(other.registration().receiver_revoked());
}

fn wait_for_cleanup(journal: &std::path::Path) {
    // Allow for filesystem flushes and one-second retries on slow CI runners.
    let deadline = Instant::now() + Duration::from_secs(15);
    while journal.exists() {
        assert!(
            Instant::now() < deadline,
            "Core did not finish pending cleanup"
        );
        std::thread::sleep(Duration::from_millis(10));
    }
}

#[test]
fn migrates_versions_one_through_three_without_changing_protected_references() {
    for version in [1, 2, 3] {
        verify_migration(version);
    }
}

fn verify_migration(version: u32) {
    let directory = tempdir().unwrap();
    let path = directory.path().join("registration.json");
    let platform = storage(&directory);
    let protect = platform.protect;
    let mut legacy = json!({
        "version": version,
        "receiver_id": "active-receiver",
        "protected_receiver_token": protect(b"receiver-token").unwrap(),
        "active_pairings": {
            "active-pairing": {"sender_id": "active-sender", "protected_key": protect(&[1; 32]).unwrap()},
            "named-pairing": {"sender_id": "named-sender", "protected_key": protect(&[2; 32]).unwrap(), "name": "未命名设备-2"},
            "other-pairing": {"sender_id": "other-sender", "protected_key": protect(&[3; 32]).unwrap()}
        }
    });
    if version >= 2 {
        legacy["provisional_pairing"] = json!({
            "session_id": "older-session",
            "receiver_id": "older-receiver",
            "pairing_id": "older-pairing",
            "sender_id": "older-sender",
            "protected_key": protect(&[4; 32]).unwrap(),
        });
    }
    let legacy_bytes = serde_json::to_vec(&legacy).unwrap();
    fs::write(&path, &legacy_bytes).unwrap();
    let store = RegistrationStore::from_storage(platform);
    let expected = [
        ("active-pairing", "未命名设备"),
        ("named-pairing", "未命名设备-2"),
        ("other-pairing", "未命名设备-3"),
    ];
    let devices = store.snapshot().unwrap().pairings;
    assert!(devices.iter().all(|device| !device.needs_repair));
    assert_eq!(
        devices
            .iter()
            .map(|device| (device.pairing_id.as_str(), device.name.as_str()))
            .collect::<Vec<_>>(),
        expected
    );
    assert_eq!(fs::read(&path).unwrap(), legacy_bytes);
    let unchanged_name = "未命名设备".encode_utf16().collect::<Vec<_>>();
    store
        .rename_sender("active-pairing", &unchanged_name)
        .unwrap();
    let current: Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
    assert_eq!(current["version"], 4);
    for field in ["receiver_id", "protected_receiver_token"] {
        assert_eq!(current[field], legacy[field]);
    }
    for (id, name) in expected {
        let pairing = &mut legacy["active_pairings"][id];
        pairing["name"] = json!(name);
        assert_eq!(&current["active_pairings"][id], pairing);
    }
    assert_eq!(
        current["provisional_pairing"],
        legacy["provisional_pairing"]
    );
}

#[test]
fn only_the_current_replacement_retires_the_previous_popup_source() {
    let directory = tempdir().unwrap();
    let store = RegistrationStore::from_storage(storage(&directory));
    fs::write(
        store.path(),
        r#"{"version":4,"receiver_id":"receiver","protected_receiver_token":[1],"active_pairings":{"old":{"sender_id":"sender","name":"Home","protected_key":[1]},"spare":{"sender_id":"other","name":"Spare","protected_key":[2]}}}"#,
    )
    .unwrap();
    let inbox = Arc::new(Mutex::new(Inbox::default()));
    let senders = store.watch_pairing_senders("receiver", &inbox).unwrap();
    let source = |pairing_id: &str| {
        let arrival = Arrival::capture(Some(0));
        Original {
            arrival,
            source_time: arrival.time,
            pairing_id: pairing_id.into(),
            body: "Synthetic original".into(),
        }
        .from_sender(String::new(), &inbox)
        .source
    };
    let old = source("old");
    let spare = source("spare");
    let mut replacement = PairingReference {
        session_id: "first",
        receiver_id: "receiver",
        pairing_id: "first-pairing",
        sender_id: "sender",
    };
    store
        .commit_provisional(&replacement, &[4; 32], true)
        .unwrap();
    replacement.session_id = "second";
    replacement.pairing_id = "second-pairing";
    store
        .commit_provisional(&replacement, &[5; 32], true)
        .unwrap();
    assert!(store.finish_add_sender("first", "receiver", true).is_err());
    assert!(old.is_active());
    assert_eq!(
        store
            .finish_add_sender("second", "receiver", true)
            .unwrap()
            .as_deref(),
        Some("second-pairing")
    );
    assert!(!old.is_active());
    assert!(spare.is_active());
    assert_eq!(senders.matches("old", "sender").unwrap(), None);
    assert_eq!(
        senders.matches("second-pairing", "sender").unwrap(),
        Some(true)
    );
}

fn reference(session_id: &str) -> PairingReference<'_> {
    PairingReference {
        session_id,
        receiver_id: "provisional-receiver",
        pairing_id: "provisional-pairing",
        sender_id: "provisional-sender",
    }
}
