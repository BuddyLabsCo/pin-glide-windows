use crate::{fixture::RECEIVER_TOKEN, storage::RegistrationStore};
use serde_json::json;
use std::{fs, path::Path};

pub(crate) fn register(directory: &Path, sender_name: &str) -> std::path::PathBuf {
    let path = directory.join("registration.json");
    let store = RegistrationStore::new(path.clone());
    fs::write(
        &path,
        json!({
            "version":4, "receiver_id":"receiver-1",
            "protected_receiver_token": store.protect_token(RECEIVER_TOKEN).unwrap(),
            "active_pairings":{"pairing-1":{
                "sender_id":"sender-1", "name":sender_name,
                "protected_key":store.protect_token(&"K".repeat(32)).unwrap()
            }}
        })
        .to_string(),
    )
    .unwrap();
    path
}

#[cfg(debug_assertions)]
pub(crate) fn issued(directory: &Path, listener: &std::net::TcpListener) -> std::path::PathBuf {
    let path = directory.join("registration.json");
    let store = RegistrationStore::new(path.clone());
    let pending = json!({
        "version":4, "active_pairings":{},
        "provisional_pairing":{
            "session_id":"issued", "receiver_id":"receiver-1", "pairing_id":"pairing-1",
            "sender_id":"sender-1", "protected_key":store.protect_token(&"K".repeat(32)).unwrap()
        },
        "enrollment":{
            "origin":format!("https://localhost:{}", listener.local_addr().unwrap().port()),
            "session_id":"issued","receiver_id":"receiver-1","operation_id":"issued",
            "expires_at":{"secs_since_epoch":1,"nanos_since_epoch":0},
            "phase":{"Issued":store.protect_token(RECEIVER_TOKEN).unwrap()}
        }
    });
    fs::write(path.with_extension("pending.json"), pending.to_string()).unwrap();
    path
}
