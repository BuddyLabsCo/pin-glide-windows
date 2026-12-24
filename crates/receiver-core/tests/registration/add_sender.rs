use std::sync::{Arc, Mutex};

use receiver_core::delivery::{Inbox, Original};

use super::*;

#[test]
fn deleting_a_pairing_with_an_unreadable_key_retires_its_original_and_latest_code() {
    let directory = tempdir().unwrap();
    let store = RegistrationStore::from_storage(storage(&directory));
    fs::write(
        store.path(),
        json!({"version":4,"receiver_id":"receiver","protected_receiver_token":[1],"active_pairings":{
            "lost":{"sender_id":"sender","name":"Home","protected_key":[1]},
            "spare":{"sender_id":"other","name":"Spare","protected_key":(store.storage().protect)(&[9; 32]).unwrap()}
        }}).to_string(),
    )
    .unwrap();
    let inbox = Arc::new(Mutex::new(Inbox::default()));
    let _senders = store.watch_pairing_senders("receiver", &inbox).unwrap();
    let original = |pairing_id: &str| {
        let arrival = Arrival::capture(Some(0));
        Original {
            arrival,
            source_time: time::OffsetDateTime::UNIX_EPOCH,
            pairing_id: pairing_id.into(),
            body: "Synthetic original".into(),
        }
    };
    let spare = original("spare");
    let lost = original("lost");
    inbox.lock().unwrap().record_code(&lost, "482913");
    let removed = lost.from_sender("Home".into(), &inbox).source;

    store.delete_unreadable_pairing("lost").unwrap();

    assert!(!removed.is_active());
    let nonce = [4; 12];
    let ciphertext = Aes256Gcm::new((&[9; 32]).into())
        .encrypt(&Nonce::from(nonce), br#"{"type":"verification_message","smsText":"Still receiving","receivedAt":"1970-01-01T00:00:00Z"}"#.as_slice()).unwrap();
    let (fresh, sender) = store
        .receive(
            "receiver",
            "other",
            Arrival::capture(Some(0)),
            Envelope {
                pairing_id: "spare",
                crypto_version: 1,
                nonce: &STANDARD.encode(nonce),
                ciphertext: &STANDARD.encode(ciphertext),
            },
            &inbox,
        )
        .ok()
        .expect("the surviving Pairing authenticates the message");
    assert_eq!(fresh.body, "Still receiving");
    assert_eq!(sender, "Spare");
    let mut codes = inbox.lock().unwrap();
    assert!(codes.latest().is_none());
    codes.record_code(&spare, "913482");
    assert!(codes.latest().is_none());
    codes.record_code(&fresh, "246810");
    assert_eq!(codes.latest(), Some("246810"));
    drop(codes);
    assert!(fresh.from_sender(sender, &inbox).source.is_active());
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
            source_time: arrival.time.into(),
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
    assert_eq!(
        senders.matches("first-pairing", "sender").unwrap(),
        Some(true)
    );
    replacement.session_id = "second";
    replacement.pairing_id = "second-pairing";
    store
        .commit_provisional(&replacement, &[5; 32], true)
        .unwrap();
    assert_eq!(
        senders.matches("second-pairing", "sender").unwrap(),
        Some(true)
    );
    assert_eq!(senders.matches("first-pairing", "sender").unwrap(), None);
    assert!(store.finish_add_sender("first", "receiver", true).is_err());
    assert_eq!(
        senders.matches("second-pairing", "sender").unwrap(),
        Some(true)
    );
    assert_eq!(
        store
            .finish_add_sender("second", "receiver", false)
            .unwrap(),
        None
    );
    assert_eq!(senders.matches("second-pairing", "sender").unwrap(), None);
    assert!(old.is_active());
    replacement.session_id = "third";
    replacement.pairing_id = "third-pairing";
    store
        .commit_provisional(&replacement, &[6; 32], true)
        .unwrap();
    assert_eq!(
        store
            .finish_add_sender("third", "receiver", true)
            .unwrap()
            .as_deref(),
        Some("third-pairing")
    );
    assert!(!old.is_active());
    assert!(spare.is_active());
    assert_eq!(senders.matches("old", "sender").unwrap(), None);
    assert_eq!(
        senders.matches("third-pairing", "sender").unwrap(),
        Some(true)
    );
}

#[test]
fn replacement_retires_the_old_source_after_the_first_sender_index_read_fails() {
    check_retirement_without_sender_index(true);
}

#[test]
fn replacement_retires_the_old_source_after_the_sender_index_is_dropped() {
    check_retirement_without_sender_index(false);
}

fn check_retirement_without_sender_index(fail_read: bool) {
    let directory = tempdir().unwrap();
    let store = RegistrationStore::from_storage(storage(&directory));
    let inbox = Arc::new(Mutex::new(Inbox::default()));
    if fail_read {
        fs::write(store.path(), "{").unwrap();
        assert!(store.watch_pairing_senders("receiver", &inbox).is_err());
    }
    fs::write(store.path(), r#"{"version":4,"receiver_id":"receiver","protected_receiver_token":[1],"active_pairings":{"old":{"sender_id":"sender","name":"Home","protected_key":[1]},"spare":{"sender_id":"other","name":"Spare","protected_key":[2]}}}"#).unwrap();
    if !fail_read {
        drop(store.watch_pairing_senders("receiver", &inbox).unwrap());
    }
    let replacement = PairingReference {
        session_id: "replacement",
        receiver_id: "receiver",
        pairing_id: "new",
        sender_id: "sender",
    };
    store
        .commit_provisional(&replacement, &[4; 32], true)
        .unwrap();
    store
        .finish_add_sender("replacement", "receiver", true)
        .unwrap();
    let inbox = inbox.lock().unwrap();
    assert!(!inbox.accepts("old"));
    assert!(inbox.accepts("spare"));
}
