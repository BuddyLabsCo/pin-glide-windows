use std::fs;

use serde_json::{Value, json};

use super::*;

fn store_with(directory: &tempfile::TempDir, change: impl FnOnce(&mut Value)) -> RegistrationStore {
    let store = RegistrationStore::from_storage(crate::Storage {
        directory: directory.path().to_owned(),
        protect: |bytes| Ok(bytes.to_vec()),
        unprotect: |bytes| Ok(zeroize::Zeroizing::new(bytes.to_vec())),
    });
    let mut saved = json!({
        "version": 4, "receiver_id": "receiver", "protected_receiver_token": [82],
        "active_pairings": {}
    });
    change(&mut saved);
    fs::write(store.path(), saved.to_string()).unwrap();
    store
}

#[test]
fn startup_handles_a_final_revocation_during_the_journal_check() {
    let directory = tempfile::tempdir().unwrap();
    let store = store_with(&directory, |_| {});
    store.attach_cleanup_owner(|| {
        let saved = store.cleanup_path().exists();
        // The previous delivery worker accepts its final frame after this filesystem read.
        store.record_cleanup(Cleanup::Revoked {
            receiver_id: "receiver".into(),
        });
        saved
    });
    store.stop_cleanup();

    let saved: Value = serde_json::from_slice(&fs::read(store.path()).unwrap()).unwrap();
    assert_eq!(saved["receiver_revoked"], true);
    assert!(saved["protected_receiver_token"].is_null());
    assert!(!store.cleanup_path().exists());
}

#[test]
fn saving_a_repair_entry_migrates_v4_and_retires_rejected_enrollment() {
    let directory = tempfile::tempdir().unwrap();
    let store = store_with(&directory, |saved| {
        saved["provisional_pairing"] = json!({
            "session_id":"rejected", "receiver_id":"receiver", "pairing_id":"old",
            "sender_id":"old-sender", "protected_key":vec![7u8; 32]
        });
        saved["enrollment"] = json!({
            "origin":"https://receiver.example", "session_id":"rejected", "receiver_id":"receiver",
            "operation_id":"rejected-operation", "expires_at":{"secs_since_epoch":1,"nanos_since_epoch":0},
            "phase":{"Issued":[83]}
        });
    });
    super::super::enrollment::remember_rejection(store.path(), "rejected-operation").unwrap();
    let credential = store.receiver_credential().unwrap();
    assert!(matches!(
        store
            .reconcile_pairings(
                &credential,
                store.revision(),
                BTreeMap::from([("old".into(), "old-sender".into())]),
                || true,
                || {}
            )
            .unwrap(),
        SnapshotUpdate::Applied
    ));
    let reopened = RegistrationStore::from_storage(store.storage().clone());
    let saved = reopened.read().unwrap();
    assert_eq!(saved.version, super::super::CURRENT_VERSION);
    assert!(saved.enrollment.is_none());
    assert!(saved.provisional_pairing.is_none());
    assert!(reopened.snapshot().unwrap().pairings[0].needs_repair);
}

#[cfg(windows)]
#[test]
fn a_blocked_repair_replacement_still_retires_the_removed_popup_and_latest_otp() {
    use crate::delivery::{Arrival, Inbox, Original};
    use std::{os::windows::fs::OpenOptionsExt, sync::Arc};

    let directory = tempfile::tempdir().unwrap();
    let store = store_with(&directory, |saved| {
        saved["active_pairings"]["removed"] = json!({
            "sender_id": "old-sender", "protected_key": vec![7; 32], "name": "Former Sender"
        });
    });
    let credential = store.receiver_credential().unwrap();
    let inbox = Arc::new(Mutex::new(Inbox::default()));
    let _watch = store.watch_pairing_senders("receiver", &inbox).unwrap();
    let arrival = Arrival::capture(Some(1));
    let original = Original {
        arrival,
        source_time: arrival.time,
        pairing_id: "removed".into(),
        body: "Test message".into(),
    };
    inbox.lock().unwrap().record_code(&original, "123456");
    let popup = original.from_sender("Former Sender".into(), &inbox);
    assert!(popup.source.is_active());
    let blocked = fs::OpenOptions::new()
        .read(true)
        .share_mode(1)
        .open(store.path())
        .unwrap();
    let repairs = BTreeMap::from([("replacement".into(), "new-sender".into())]);
    assert!(
        store
            .reconcile_pairings(
                &credential,
                store.revision(),
                repairs.clone(),
                || true,
                || {}
            )
            .is_err()
    );
    assert!(store.snapshot().unwrap().pairings.is_empty());
    assert!(!popup.source.is_active());
    assert_eq!(inbox.lock().unwrap().latest(), None);
    assert!(
        matches!(&store.read_cleanup().unwrap()[0], Cleanup::PairingRemoved { pairing_id, .. } if pairing_id == "removed")
    );
    drop(blocked);

    let reopened = RegistrationStore::from_storage(store.storage().clone());
    reopened.replay_cleanup().unwrap();
    assert!(reopened.snapshot().unwrap().pairings.is_empty());
    assert!(matches!(
        reopened
            .reconcile_pairings(&credential, reopened.revision(), repairs, || true, || {})
            .unwrap(),
        SnapshotUpdate::Applied
    ));
    let repaired = reopened.snapshot().unwrap().pairings;
    assert_eq!(repaired[0].pairing_id, "replacement");
    assert!(repaired[0].needs_repair);
}
