use aes_gcm::{Aes256Gcm, KeyInit, Nonce, aead::Aead};
use base64::{Engine, engine::general_purpose::STANDARD};
use receiver_core::{Core, registration::RegistrationStore};
use tokio_tungstenite::tungstenite::Message;

#[path = "storage.rs"]
mod platform;

pub fn extraction_core() -> (tempfile::TempDir, Core) {
    let (directory, store) = extraction_store();
    (
        directory,
        Core::start_with_registration(store, true, || {}).unwrap(),
    )
}

pub fn extraction_store() -> (tempfile::TempDir, RegistrationStore) {
    let directory = tempfile::tempdir().unwrap();
    let storage = platform::storage(&directory);
    std::fs::write(directory.path().join("registration.json"), serde_json::json!({
        "version": 4, "receiver_id": "receiver", "protected_receiver_token": (storage.protect)(b"fixture-receiver-secret").unwrap(),
        "active_pairings": {
            "pair": {"sender_id": "sender", "protected_key": (storage.protect)(&[7; 32]).unwrap(), "name": "Phone"},
            "other": {"sender_id": "tablet", "protected_key": (storage.protect)(&[9; 32]).unwrap(), "name": "Tablet"},
        }
    }).to_string()).unwrap();
    (directory, RegistrationStore::from_storage(storage))
}

pub fn extraction_message(number: u8, body: &str, test: bool, other: bool) -> Message {
    extraction_message_at(
        number,
        body,
        (!test).then_some("2026-12-23T01:02:03Z"),
        if other { Sender::Tablet } else { Sender::Phone },
    )
}

#[derive(Clone, Copy)]
pub enum Sender {
    Phone,
    Tablet,
}

pub fn extraction_message_at(
    number: u8,
    body: &str,
    received_at: Option<&str>,
    sender: Sender,
) -> Message {
    let (sender, pairing, key) = match sender {
        Sender::Phone => ("sender", "pair", 7),
        Sender::Tablet => ("tablet", "other", 9),
    };
    let nonce = [number; 12];
    let mut plaintext = serde_json::json!({"type":"verification_message", "smsText":body});
    if let Some(received_at) = received_at {
        plaintext["receivedAt"] = serde_json::json!(received_at);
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
