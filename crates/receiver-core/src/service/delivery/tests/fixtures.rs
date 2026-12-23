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
