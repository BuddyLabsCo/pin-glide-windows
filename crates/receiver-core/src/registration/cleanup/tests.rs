use std::fs;

use serde_json::{Value, json};

use super::*;
use crate::registration_fixture::store_with;

#[test]
fn core_shutdown_flushes_an_accepted_revocation_before_returning() {
    use crate::{Command, Core, DeliveryStatus};
    use std::sync::mpsc::channel;

    let directory = tempfile::tempdir().unwrap();
    let core = Core::start_with_registration(store_with(&directory, |_| {}), true, || {}).unwrap();
    let store = core.registration();
    let original = fs::read(store.path()).unwrap();
    let writer = registration_writer().unwrap();
    let revocation = Cleanup::Revoked {
        receiver_id: "receiver".into(),
    };
    store.record_cleanup(revocation.clone());
    assert!(store.receiver_revoked());

    thread::scope(|scope| {
        let (finished, stopped) = channel();
        let stopping_core = &core;
        scope.spawn(move || {
            stopping_core.stop();
            finished.send(()).unwrap();
        });
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        let started = loop {
            if core
                .commands
                .submit(Command::Delivery(DeliveryStatus::Unregistered))
                .is_err()
            {
                break true;
            }
            if std::time::Instant::now() >= deadline {
                break false;
            }
            thread::sleep(Duration::from_millis(5));
        };
        let pending_at_shutdown = fs::read(store.path()).is_ok_and(|saved| saved == original)
            && !store.cleanup_path().exists();
        let blocked = stopped.recv_timeout(Duration::from_millis(100));
        drop(writer);
        assert!(started, "Core did not start shutdown");
        assert!(pending_at_shutdown);
        assert_eq!(blocked, Err(RecvTimeoutError::Timeout));
        stopped.recv_timeout(Duration::from_secs(5)).unwrap();
    });

    let durable: Value = serde_json::from_slice(&fs::read(store.path()).unwrap()).unwrap();
    assert!(
        durable["receiver_revoked"] == true || store.read_cleanup().unwrap().contains(&revocation)
    );
    let fresh = tempfile::tempdir().unwrap();
    fs::copy(store.path(), fresh.path().join("registration.json")).unwrap();
    if store.cleanup_path().exists() {
        fs::copy(
            store.cleanup_path(),
            fresh.path().join("registration.cleanup.json"),
        )
        .unwrap();
    }
    let mut storage = store.storage().clone();
    storage.directory = fresh.path().to_owned();
    let reopened = Core::start(storage, true, || {}).unwrap();
    assert!(reopened.registration().receiver_revoked());
    assert!(reopened.registration().receiver_credential().is_err());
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
        source_time: arrival.time.into(),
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
