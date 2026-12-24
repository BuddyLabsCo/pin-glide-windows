use super::*;
use crate::{Core, Storage, registration::RegistrationStore};
use aes_gcm::{Aes256Gcm, KeyInit, Nonce, aead::Aead};
use base64::{Engine, engine::general_purpose::STANDARD};
use std::sync::mpsc;
use tokio::sync::oneshot;

pub(super) struct PausedAuthentication {
    pub directory: tempfile::TempDir,
    pub core: Core,
    pub entered: oneshot::Receiver<()>,
    pub release: mpsc::Sender<()>,
}

impl PausedAuthentication {
    pub fn new() -> Self {
        let directory = tempfile::tempdir().unwrap();
        let mut store = RegistrationStore::from_storage(Storage {
            directory: directory.path().into(),
            protect: |_| unreachable!(),
            unprotect: |bytes| Ok(zeroize::Zeroizing::new(bytes.to_vec())),
        });
        std::fs::write(store.path(), serde_json::json!({
            "version":4,"receiver_id":"receiver","active_pairings":{"pair":{"sender_id":"sender","protected_key":vec![7u8;32],"name":"Fixture"}}
        }).to_string()).unwrap();
        let (enter, entered) = oneshot::channel();
        let (release, released) = mpsc::channel();
        let pause = Mutex::new(Some((enter, released)));
        store.before_parse = Some(Arc::new(move || {
            if let Some((enter, released)) = pause.lock().unwrap().take() {
                enter.send(()).unwrap();
                released.recv_timeout(WRITE_LIMIT * 2).unwrap();
            }
        }));
        let core = Core::start_with_registration(store, true, || {}).unwrap();
        Self {
            directory,
            core,
            entered,
            release,
        }
    }
}

pub(super) fn encrypted_original() -> Message {
    let nonce = [3; 12];
    let plaintext = br#"{"type":"verification_message","smsText":"fixture-removed-content"}"#;
    let ciphertext = Aes256Gcm::new((&[7; 32]).into())
        .encrypt(&Nonce::from(nonce), plaintext.as_slice())
        .unwrap();
    Message::text(
        serde_json::json!({
            "type":"delivery","version":2,"receiverId":"receiver","senderId":"sender",
            "pairingId":"pair","messageId":"fixture","cryptoVersion":1,
            "nonce":STANDARD.encode(nonce),"ciphertext":STANDARD.encode(ciphertext)
        })
        .to_string(),
    )
}

pub(super) fn extraction_core() -> (tempfile::TempDir, Core) {
    let directory = tempfile::tempdir().unwrap();
    let storage = Storage {
        directory: directory.path().into(),
        protect: |bytes| Ok(bytes.iter().map(|byte| !byte).collect()),
        unprotect: |bytes| {
            Ok(zeroize::Zeroizing::new(
                bytes.iter().map(|byte| !byte).collect(),
            ))
        },
    };
    std::fs::write(directory.path().join("registration.json"), serde_json::json!({
        "version": 4, "receiver_id": "receiver", "protected_receiver_token": (storage.protect)(b"fixture-receiver-secret").unwrap(),
        "active_pairings": {
            "pair": {"sender_id": "sender", "protected_key": (storage.protect)(&[7; 32]).unwrap(), "name": "Phone"},
            "other": {"sender_id": "tablet", "protected_key": (storage.protect)(&[9; 32]).unwrap(), "name": "Tablet"},
        }
    }).to_string()).unwrap();
    let core = Core::start(storage, true, || {}).unwrap();
    (directory, core)
}

pub(super) fn extraction_message(number: u8, body: &str, test: bool, other: bool) -> Message {
    let (sender, pairing, key) = if other {
        ("tablet", "other", 9)
    } else {
        ("sender", "pair", 7)
    };
    let nonce = [number; 12];
    let mut plaintext = serde_json::json!({"type":"verification_message", "smsText":body});
    if !test {
        plaintext["receivedAt"] = serde_json::json!("2026-12-23T01:02:03Z");
    }
    let ciphertext = Aes256Gcm::new((&[key; 32]).into())
        .encrypt(&Nonce::from(nonce), plaintext.to_string().as_bytes())
        .unwrap();
    Message::text(
        serde_json::json!({
            "type":"delivery", "version":2, "receiverId":"receiver", "senderId":sender,
            "pairingId":pairing, "messageId":number.to_string(), "cryptoVersion":1,
            "nonce":STANDARD.encode(nonce), "ciphertext":STANDARD.encode(ciphertext),
        })
        .to_string(),
    )
}
