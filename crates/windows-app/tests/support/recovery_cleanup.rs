use std::{fs, os::windows::fs::OpenOptionsExt, sync::mpsc, thread, time::Duration};

use serde_json::json;
use tokio_tungstenite::tungstenite::{Message, protocol::frame::coding::CloseCode};
use windows_app::service::{DeliveryStatus, PairingOperation, PairingStart};

use super::{dpapi, fixture::*, support::wait_for};

const KEY: [u8; 32] = [11; 32];
const LIMIT: Duration = Duration::from_secs(5);

#[test]
fn mismatched_sender_preserves_the_pairing_across_reconnect() {
    #[cfg(debug_assertions)]
    in_test_process(|directory| {
        windows_app::set_next_test_code("482913");
        check_reconnect(directory);
    });
    #[cfg(not(debug_assertions))]
    check_reconnect(tempfile::tempdir().unwrap().path());
}

fn check_reconnect(directory: &std::path::Path) {
    let path = directory.join("registration.json");
    let original = registration();
    fs::write(&path, &original).unwrap();
    let (listener, service) = listen();
    let (proceed, proceed_received) = mpsc::channel();
    let server = thread::spawn(move || {
        let tls = acceptor();
        let mut socket = accept_delivery(accept(&tls, &listener));
        send_sms(&mut socket, "first", 1);
        proceed_received.recv_timeout(LIMIT).unwrap();
        send_event(
            &mut socket,
            json!({"type":"pairing_removed","version":2,"pairingId":"pairing-1","senderId":"other-sender"}),
        );
        assert!(
            matches!(socket.read().unwrap(), Message::Close(Some(frame)) if frame.code == CloseCode::Protocol)
        );
        proceed_received.recv_timeout(LIMIT).unwrap();
        let mut next = accept_delivery(accept(&tls, &listener));
        send_sms(&mut next, "second", 2);
    });
    let (send, messages) = mpsc::channel();
    let operation = PairingOperation::start_receiving_with_registration(
        move || Some(service),
        path.clone(),
        move |message| send.send(message.body).unwrap(),
    );
    let assert_retained = || {
        #[cfg(debug_assertions)]
        assert_eq!(
            operation.latest_otp().as_deref().map(String::as_str),
            Some("482913")
        );
    };
    assert_eq!(messages.recv_timeout(LIMIT).unwrap(), "first");
    assert_retained();
    proceed.send(()).unwrap();
    wait_for(
        || operation.delivery_status() == DeliveryStatus::Protocol,
        "conflicting Sender identity triggers a protocol close",
    );
    assert_retained();
    assert_eq!(fs::read_to_string(&path).unwrap(), original);
    assert!(!path.with_extension("cleanup.json").exists());
    proceed.send(()).unwrap();
    assert_eq!(messages.recv_timeout(LIMIT).unwrap(), "second");
    assert_retained();
    server.join().unwrap();
    operation.shutdown();
}

#[test]
fn immediate_shutdown_journals_revocation_before_the_previous_cleanup_can_retry() {
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("registration.json");
    let journal = path.with_extension("cleanup.json");
    let original = registration();
    fs::write(&path, &original).unwrap();
    let locked = fs::OpenOptions::new()
        .read(true)
        .share_mode(1)
        .open(&path)
        .unwrap();
    let (listener, service) = listen();
    let (revoke, revoking) = mpsc::channel();
    let server = thread::spawn(move || {
        let mut socket = accept_delivery(accept(&acceptor(), &listener));
        send_event(
            &mut socket,
            json!({"type":"pairing_removed","version":2,"pairingId":"pairing-1","senderId":"sender-1"}),
        );
        revoking.recv_timeout(LIMIT).unwrap();
        send_event(
            &mut socket,
            json!({"type":"device_revoked","version":2,"receiverId":"receiver-1"}),
        );
        assert_peer_left(&mut socket);
    });
    let operation = PairingOperation::start_with_registration(
        move || Some(service),
        || {},
        path.clone(),
        PairingStart::Registered,
    );
    let journal_contains =
        |kind| fs::read_to_string(&journal).is_ok_and(|text| text.contains(kind));
    wait_for(
        || journal_contains("PairingRemoved"),
        "the failed write leaves a removal to retry",
    );
    let locked_journal = fs::OpenOptions::new()
        .read(true)
        .share_mode(1)
        .open(&journal)
        .unwrap();
    revoke.send(()).unwrap();
    wait_for(
        || operation.delivery_status() == DeliveryStatus::Revoked,
        "revocation was accepted",
    );
    assert!(
        !journal_contains("Revoked"),
        "only the earlier removal is durable at exit"
    );
    drop(locked_journal);
    operation.shutdown();
    assert!(
        journal_contains("Revoked"),
        "normal shutdown must flush the accepted revocation"
    );
    assert_eq!(fs::read_to_string(&path).unwrap(), original);
    server.join().unwrap();

    let restarted = tempfile::tempdir().unwrap();
    let reopened_path = restarted.path().join("registration.json");
    fs::copy(&path, &reopened_path).unwrap();
    fs::copy(&journal, reopened_path.with_extension("cleanup.json")).unwrap();
    let reopened = PairingOperation::start_with_registration(
        || panic!("startup used the revoked Receiver credential"),
        || {},
        reopened_path.clone(),
        PairingStart::Registered,
    );
    wait_for(
        || reopened.delivery_status() == DeliveryStatus::Revoked,
        "restart sees revocation",
    );
    drop(locked);
    assert_eq!(fs::read_to_string(&path).unwrap(), original);
    let restarted = receiver_core::Core::start(
        windows_app::platform_storage(directory.path().into()),
        false,
        || {},
    )
    .unwrap();
    wait_for(
        || !journal.exists() && !reopened_path.with_extension("cleanup.json").exists(),
        "the live Receivers must finish journal recovery",
    );
    assert!(restarted.registration().receiver_revoked());
    reopened.shutdown();
}

fn registration() -> String {
    json!({
        "version":4, "receiver_id":"receiver-1",
        "protected_receiver_token":dpapi::protect(RECEIVER_TOKEN.as_bytes()),
        "active_pairings": {
            "pairing-1": {"sender_id":"sender-1","protected_key":dpapi::protect(&KEY),"name":"Fixture"},
        },
    }).to_string()
}

fn send_sms(socket: &mut Socket, body: &str, sequence: u8) {
    send_authenticated_delivery(
        socket,
        "pairing-1",
        "sender-1",
        &KEY,
        (body, sequence),
        json!({
            "type":"verification_message", "smsText":body,
        }),
    );
    assert_receipt(socket, "sender-1", body);
}

#[test]
fn shutdown_waits_for_the_current_key_lookup_and_discards_the_backlog() {
    use receiver_core::Core;
    use std::sync::{
        Arc, Mutex,
        atomic::{AtomicUsize, Ordering},
    };

    static KEY_READS: AtomicUsize = AtomicUsize::new(0);
    static CREDENTIAL_READS: AtomicUsize = AtomicUsize::new(0);
    static LOOKUP: Mutex<()> = Mutex::new(());
    let directory = tempfile::tempdir().unwrap();
    fs::write(directory.path().join("registration.json"), registration()).unwrap();
    let storage = receiver_core::Storage::from_fns(
        directory.path().to_owned(),
        |plaintext| Ok(dpapi::protect(plaintext)),
        |blob| {
            let value = dpapi::unprotect(&json!(blob));
            if value == KEY {
                if KEY_READS.fetch_add(1, Ordering::SeqCst) > 0 {
                    drop(LOOKUP.lock().unwrap());
                }
            } else if value == RECEIVER_TOKEN.as_bytes() {
                CREDENTIAL_READS.fetch_add(1, Ordering::SeqCst);
            }
            Ok(zeroize::Zeroizing::new(value))
        },
    );
    let core = Arc::new(Core::start(storage, true, || {}).unwrap());
    let (listener, service) = listen();
    let guard = LOOKUP.lock().unwrap();
    let operation = PairingOperation::start_on(
        &core,
        || Some(0),
        move || Some(service),
        PairingStart::Registered,
    );
    let mut socket = accept_delivery(accept(&acceptor(), &listener));
    for sequence in 1..=5 {
        send_sms(&mut socket, &sequence.to_string(), sequence);
    }
    wait_for(
        || KEY_READS.load(Ordering::SeqCst) == 2,
        "authentication did not start",
    );
    let (done, finished) = mpsc::channel();
    let shutdown = thread::spawn(move || {
        core.stop();
        operation.shutdown();
        done.send(()).unwrap();
    });
    assert_peer_left(&mut socket);
    let before_release = finished.recv_timeout(Duration::from_millis(100));
    drop(guard);
    shutdown.join().unwrap();
    assert_eq!(KEY_READS.load(Ordering::SeqCst), 2);
    assert_eq!(CREDENTIAL_READS.load(Ordering::SeqCst), 1);
    assert_eq!(before_release, Err(mpsc::RecvTimeoutError::Timeout));
}

#[test]
fn rejected_reconnect_drains_acknowledged_originals_in_order() {
    use receiver_core::{Core, Event};
    use std::sync::{
        Arc, Mutex,
        atomic::{AtomicUsize, Ordering},
    };

    static KEY_READS: AtomicUsize = AtomicUsize::new(0);
    static LOOKUP: Mutex<()> = Mutex::new(());
    for denial in ["401 Unauthorized", "403 Forbidden"] {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("registration.json");
        let initial = registration();
        fs::write(&path, &initial).unwrap();
        let storage = receiver_core::Storage::from_fns(
            directory.path().to_owned(),
            |plaintext| Ok(dpapi::protect(plaintext)),
            |blob| {
                let value = dpapi::unprotect(&json!(blob));
                if value == KEY && KEY_READS.fetch_add(1, Ordering::SeqCst) > 0 {
                    drop(LOOKUP.lock().unwrap());
                }
                Ok(zeroize::Zeroizing::new(value))
            },
        );
        let core = Arc::new(Core::start(storage, true, || {}).unwrap());
        let (listener, service) = listen();
        let guard = LOOKUP.lock().unwrap();
        KEY_READS.store(0, Ordering::SeqCst);
        let operation = PairingOperation::start_on(
            &core,
            || Some(1),
            move || Some(service),
            PairingStart::Registered,
        );
        let tls = acceptor();
        let mut socket = accept_delivery(accept(&tls, &listener));
        send_sms(&mut socket, "first", 1);
        send_sms(&mut socket, "second", 2);
        wait_for(
            || KEY_READS.load(Ordering::SeqCst) == 2,
            "first authentication key lookup",
        );
        drop(socket);
        let mut replacement = std::io::BufReader::new(accept(&tls, &listener));
        assert_eq!(
            read_request_parts(&mut replacement).0,
            "GET /v2/receiver/events HTTP/1.1\r\n"
        );
        write_response(
            replacement.get_mut(),
            denial,
            &json!({"code":"credential_invalid"}),
        );
        wait_for(
            || operation.delivery_status() == DeliveryStatus::Credential,
            denial,
        );
        drop(guard);
        let mut bodies = Vec::new();
        wait_for(
            || {
                while let Some(event) = core.next_event() {
                    if let Event::Original(message) = event {
                        bodies.push(message.original.body);
                    }
                }
                bodies.len() >= 2
            },
            "acknowledged SMS lost after denied reconnect",
        );
        assert_eq!(bodies, ["first", "second"]);
        operation.shutdown();
        drop(core);
        let stored: serde_json::Value = serde_json::from_slice(&fs::read(path).unwrap()).unwrap();
        let initial: serde_json::Value = serde_json::from_str(&initial).unwrap();
        assert_eq!(stored["active_pairings"], initial["active_pairings"]);
        assert_eq!(
            stored["protected_receiver_token"],
            initial["protected_receiver_token"]
        );
    }
}

#[test]
fn cleanup_discards_queued_originals_only_for_the_affected_authority() {
    use receiver_core::{Core, Event};

    let directory = tempfile::tempdir().unwrap();
    let mut data: serde_json::Value = serde_json::from_str(&registration()).unwrap();
    data["active_pairings"]["pairing-2"] = json!({
        "sender_id":"sender-2", "name":"Spare", "protected_key":dpapi::protect(&[22; 32]),
    });
    fs::write(directory.path().join("registration.json"), data.to_string()).unwrap();
    let storage = windows_app::platform_storage(directory.path().to_owned());
    let core = std::sync::Arc::new(Core::start(storage, true, || {}).unwrap());
    let (listener, service) = listen();
    let operation = PairingOperation::start_on(
        &core,
        || Some(0),
        move || Some(service),
        PairingStart::Registered,
    );
    let mut socket = accept_delivery(accept(&acceptor(), &listener));
    let mut originals = std::iter::from_fn(|| core.next_event()).filter_map(|event| match event {
        Event::Original(message) => Some(message.original.body),
        _ => None,
    });
    send_sms(&mut socket, "first", 1);
    for round in 1..=2 {
        send_authenticated_delivery(
            &mut socket,
            "pairing-2",
            "sender-2",
            &[22; 32],
            ("spare", round),
            json!({"type":"verification_message", "smsText":"Survivor"}),
        );
        assert_receipt(&mut socket, "sender-2", "spare");
        // The ordered worker records this rejection after queuing the preceding originals.
        send_authenticated_delivery(
            &mut socket,
            "pairing-2",
            "sender-2",
            &[22; 32],
            ("invalid", round + 2),
            json!({"type":"verification_message"}),
        );
        assert_receipt(&mut socket, "sender-2", "invalid");
        let log = directory.path().join("diagnostics.log");
        wait_for(
            || {
                fs::read_to_string(&log).is_ok_and(|s| {
                    s.lines().count() == usize::from(round)
                        && s.lines().all(|line| line.ends_with(" InvalidPlaintext"))
                })
            },
            "authentication did not reach the invalid plaintext",
        );
        if round == 1 {
            send_event(
                &mut socket,
                json!({"type":"pairing_removed","version":2,"pairingId":"pairing-1","senderId":"sender-1"}),
            );
            wait_for(
                || matches!(operation.sender_label("pairing-1"), Ok(None)),
                "removal was not applied",
            );
            assert_eq!(originals.next().as_deref(), Some("Survivor"));
        } else {
            send_event(
                &mut socket,
                json!({"type":"device_revoked","version":2,"receiverId":"receiver-1"}),
            );
            wait_for(
                || operation.delivery_status() == DeliveryStatus::Revoked,
                "revocation was not applied",
            );
        }
        assert!(originals.next().is_none());
    }
    operation.shutdown();
}
