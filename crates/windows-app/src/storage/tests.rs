use std::{
    fs::{self, OpenOptions},
    os::windows::fs::OpenOptionsExt,
};

use serde_json::{Value, json};
use tempfile::tempdir;
#[path = "../../tests/support/dpapi.rs"]
mod dpapi;

use super::registration_at;
use receiver_core::registration::{PairingReference, SenderNameError};

#[test]
fn deletes_only_the_unreadable_pairing_and_keeps_delivery_credentials() {
    let directory = tempdir().unwrap();
    let path = directory.path().join("registration.json");
    fs::write(
        &path,
        json!({
            "version": 4,
            "receiver_id": "receiver",
            "protected_receiver_token": dpapi::protect(b"receiver-token"),
            "active_pairings": {
                "broken": {"sender_id": "first", "protected_key": [1, 2], "name": "Broken"},
                "short": {"sender_id": "second", "protected_key": dpapi::protect(&[42]), "name": "Short"},
                "working": {"sender_id": "third", "protected_key": dpapi::protect(&[7; 32]), "name": "Working"}
            }
        })
        .to_string(),
    )
    .unwrap();
    let store = registration_at(path.clone());
    assert!(store.delete_unreadable_pairing("working").is_err());
    assert_eq!(
        store
            .snapshot()
            .unwrap()
            .pairings
            .iter()
            .map(|device| (device.pairing_id.as_str(), device.needs_repair))
            .collect::<Vec<_>>(),
        [("broken", true), ("short", true), ("working", false)]
    );
    for (id, sender) in [("broken", "first"), ("short", "second")] {
        use receiver_core::delivery::{Arrival, Envelope, ReceiveError};
        let envelope = Envelope {
            pairing_id: id,
            crypto_version: 1,
            nonce: "",
            ciphertext: "",
        };
        assert!(matches!(
            store.receive(
                "receiver",
                sender,
                Arrival::capture(None),
                envelope,
                &Default::default()
            ),
            Err(receiver_core::registration::DeliveryRejection::Receive(
                ReceiveError::PairingKeyUnavailable
            ))
        ));
        store.delete_unreadable_pairing(id).unwrap();
        assert!(store.delete_unreadable_pairing(id).is_err());
    }
    let reopened = registration_at(path.clone());
    assert_eq!(
        reopened.receiver_credential().unwrap().receiver_id(),
        "receiver"
    );
    assert_eq!(reopened.snapshot().unwrap().pairings.len(), 1);
    reopened
        .rename_sender("working", &" Working ".encode_utf16().collect::<Vec<_>>())
        .unwrap();
    reopened
        .rename_sender("working", &" Travel ".encode_utf16().collect::<Vec<_>>())
        .unwrap();
    let saved: Value = serde_json::from_slice(&fs::read(path).unwrap()).unwrap();
    assert_eq!(
        dpapi::unprotect(&saved["protected_receiver_token"]),
        b"receiver-token"
    );
    assert_eq!(
        dpapi::unprotect(&saved["active_pairings"]["working"]["protected_key"]),
        [7; 32]
    );
    assert_eq!(reopened.snapshot().unwrap().pairings[0].name, "Travel");
}

#[test]
fn migrates_an_older_registration_and_preserves_it_if_replacement_fails() {
    for version in [1, 2, 3] {
        verify_migration(version);
    }
}

fn verify_migration(version: u32) {
    let directory = tempdir().unwrap();
    let path = directory.path().join("registration.json");
    let mut legacy = json!({
        "version": version,
        "receiver_id": "active-receiver",
        "protected_receiver_token": [66, 77],
        "active_pairings": {
            "active-pairing": {"sender_id": "active-sender", "protected_key": [55, 66]},
            "named-pairing": {"sender_id": "named-sender", "protected_key": [77, 88], "name": "未命名设备-2"},
            "other-pairing": {"sender_id": "other-sender", "protected_key": [99, 11]}
        }
    });
    if version == 2 {
        legacy["provisional_pairing"] = json!({
            "session_id": "older-session",
            "receiver_id": "older-receiver",
            "pairing_id": "older-pairing",
            "sender_id": "older-sender",
            "protected_key": [44, 55],
        });
    }
    let legacy_bytes = serde_json::to_vec(&legacy).unwrap();
    fs::write(&path, &legacy_bytes).unwrap();
    let store = registration_at(path.clone());
    let expected = [
        ("active-pairing", "未命名设备"),
        ("named-pairing", "未命名设备-2"),
        ("other-pairing", "未命名设备-3"),
    ];
    let devices = store.snapshot().unwrap().pairings;
    assert_eq!(
        devices
            .iter()
            .map(|device| (device.pairing_id.as_str(), device.name.as_str()))
            .collect::<Vec<_>>(),
        expected
    );
    let locked = OpenOptions::new()
        .read(true)
        .share_mode(1)
        .open(&path)
        .unwrap();
    store
        .commit_provisional(&reference("first"), &[42; 32], false)
        .unwrap();
    let unchanged_name = "未命名设备".encode_utf16().collect::<Vec<_>>();
    assert!(matches!(
        store.rename_sender("active-pairing", &unchanged_name),
        Err(SenderNameError::Storage)
    ));
    assert_eq!(fs::read(&path).unwrap(), legacy_bytes);
    drop(locked);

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
    let staged: Value =
        serde_json::from_slice(&fs::read(path.with_extension("pending.json")).unwrap()).unwrap();
    let pending = &staged["provisional_pairing"];
    assert_eq!(pending["session_id"], "first");
    assert_eq!(pending["receiver_id"], "provisional-receiver");
    assert_eq!(pending["pairing_id"], "provisional-pairing");
    assert_eq!(pending["sender_id"], "provisional-sender");
    assert_eq!(dpapi::unprotect(&pending["protected_key"]), [42; 32]);
}

fn reference(session_id: &str) -> PairingReference<'_> {
    PairingReference {
        session_id,
        receiver_id: "provisional-receiver",
        pairing_id: "provisional-pairing",
        sender_id: "provisional-sender",
    }
}
