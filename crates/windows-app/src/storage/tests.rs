use std::{
    fs::{self, OpenOptions},
    os::windows::fs::OpenOptionsExt,
};

use serde_json::{Value, json};
use tempfile::tempdir;
#[path = "../../tests/support/dpapi.rs"]
mod dpapi;
#[path = "../../../../.core/crates/receiver-core/tests/support/storage.rs"]
mod platform;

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
fn denied_rename_preserves_the_registration_across_core_restart() {
    for version in 1..=4 {
        verify_denied_rename(version);
    }
}

fn verify_denied_rename(version: u32) {
    let directory = tempdir().unwrap();
    let platform = platform::storage(&directory);
    let path = directory.path().join("registration.json");
    let mut saved = json!({
        "version": version, "receiver_id": "receiver",
        "protected_receiver_token": platform.protect(b"receiver-token").unwrap(),
        "active_pairings": {
            "phone": {"sender_id": "sender", "protected_key": platform.protect(&[9; 32]).unwrap()}
        }
    });
    if version == 4 {
        saved["active_pairings"]["phone"]["name"] = json!("Home");
    }
    let original = serde_json::to_vec(&saved).unwrap();
    fs::write(&path, &original).unwrap();
    let draft = "Office".encode_utf16().collect::<Vec<_>>();
    let core = receiver_core::Core::start(platform.clone(), true, || {}).unwrap();
    let locked = OpenOptions::new()
        .read(true)
        .share_mode(1)
        .open(&path)
        .unwrap();
    assert_eq!(
        core.registration().rename_sender("phone", &draft),
        Err(SenderNameError::Storage)
    );
    assert_eq!(fs::read(&path).unwrap(), original);
    drop(locked);
    drop(core);

    let reopened = receiver_core::Core::start(platform, true, || {}).unwrap();
    let store = reopened.registration();
    assert_eq!(
        store.receiver_credential().unwrap().receiver_id(),
        "receiver"
    );
    let snapshot = store.snapshot().unwrap();
    let previous = if version == 4 {
        "Home"
    } else {
        "未命名设备"
    };
    assert_eq!(snapshot.pairings[0].name, previous);
    assert!(!snapshot.pairings[0].needs_repair);
    assert_eq!(fs::read(&path).unwrap(), original);

    store.rename_sender("phone", &draft).unwrap();
    let current: Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
    assert_eq!(current["version"], 6);
    saved["active_pairings"]["phone"]["name"] = json!("Office");
    for field in ["receiver_id", "protected_receiver_token", "active_pairings"] {
        assert_eq!(current[field], saved[field]);
    }
}

#[test]
fn stages_a_dpapi_key_while_the_active_registration_is_locked() {
    let directory = tempdir().unwrap();
    let path = crate::registration_fixture::register(directory.path(), "Home");
    let original = fs::read(&path).unwrap();
    let store = registration_at(path.clone());
    let _locked = OpenOptions::new()
        .read(true)
        .share_mode(1)
        .open(&path)
        .unwrap();
    store
        .commit_provisional(&reference("first"), &[42; 32], false)
        .unwrap();
    assert_eq!(fs::read(&path).unwrap(), original);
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
