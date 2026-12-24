use std::{
    fs,
    io::{self, BufReader},
    os::windows::fs::OpenOptionsExt,
    sync::mpsc,
    thread,
    time::{Duration, Instant},
};

use serde_json::json;
use tokio_tungstenite::tungstenite::{Message, protocol::frame::coding::CloseCode};
use windows_app::service::{DeliveryStatus, PairingOperation, PairingStart};

use super::{dpapi, fixture::*, support};

#[test]
fn authoritative_removal_keeps_the_socket_and_revocation_clears_registration() {
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("registration.json");
    let key = dpapi::protect(&[11; 32]);
    std::fs::write(
        &path,
        json!({
            "version": 4, "receiver_id": "receiver-1",
            "protected_receiver_token": dpapi::protect(RECEIVER_TOKEN.as_bytes()),
            "active_pairings": {
                "pairing-1": {"sender_id": "sender-1", "protected_key": key},
                "pairing-2": {"sender_id": "sender-2", "protected_key": key},
            },
            "provisional_pairing": {
                "session_id": "session-add", "receiver_id": "receiver-1",
                "pairing_id": "pairing-add", "sender_id": "sender-add", "protected_key": key,
            },
            "enrollment": {
                "origin": "https://fixture.invalid", "session_id": "session-add",
                "receiver_id": "receiver-1", "operation_id": "fixture-revocation",
                "expires_at": {"secs_since_epoch": 1, "nanos_since_epoch": 0},
                "phase": {"Issued": dpapi::protect(RECEIVER_TOKEN.as_bytes())},
            }
        })
        .to_string(),
    )
    .unwrap();
    let locked = fs::OpenOptions::new()
        .read(true)
        .share_mode(1)
        .open(&path)
        .unwrap();
    let old_bytes = fs::read(&path).unwrap();
    let mut pending: serde_json::Value = serde_json::from_slice(&old_bytes).unwrap();
    pending["receiver_id"] = serde_json::Value::Null;
    pending["protected_receiver_token"] = serde_json::Value::Null;
    pending["active_pairings"] = json!({});
    let pending_path = path.with_extension("pending.json");
    fs::write(&pending_path, pending.to_string()).unwrap();
    let settings = [
        (
            "settings.json",
            r#"{"version":3,"popup_duration_seconds":42}"#,
        ),
        (
            "core-settings.json",
            r#"{"version":1,"enabled":true,"source":"custom"}"#,
        ),
    ];
    for (file, content) in settings {
        fs::write(directory.path().join(file), content).unwrap();
    }
    let journal = path.with_extension("cleanup.json");
    let (listener, service) = listen();
    let (pong, ready) = mpsc::channel();
    let (revoke, revoking) = mpsc::channel();
    let server = thread::spawn(move || {
        let tls = acceptor();
        let mut socket = accept_delivery(accept(&tls, &listener));
        send_event(
            &mut socket,
            json!({"type":"pairing_removed","version":2,"pairingId":"pairing-1","senderId":"sender-1"}),
        );
        socket.send(Message::Ping(vec![23].into())).unwrap();
        assert_eq!(socket.read().unwrap(), Message::Pong(vec![23].into()));
        pong.send(()).unwrap();
        revoking.recv_timeout(Duration::from_secs(8)).unwrap();
        send_event(
            &mut socket,
            json!({"type":"device_revoked","version":2,"receiverId":"receiver-1"}),
        );
        assert_peer_left(&mut socket);
        let retry_limit = Instant::now() + Duration::from_secs(2);
        while Instant::now() < retry_limit {
            match listener.accept() {
                Ok((stream, _)) => {
                    stream.set_nonblocking(false).unwrap();
                    stream
                        .set_read_timeout(Some(Duration::from_secs(1)))
                        .unwrap();
                    stream
                        .set_write_timeout(Some(Duration::from_secs(1)))
                        .unwrap();
                    // A Pairings query already in flight can reach the listener as revocation closes the socket.
                    if let Ok(stream) = tls.accept(stream)
                        && let Ok(request) = Connection::new(stream)
                    {
                        assert!(
                            request.is_pairing_snapshot(),
                            "revocation allowed another Delivery upgrade"
                        );
                    }
                }
                Err(error) if error.kind() == io::ErrorKind::WouldBlock => {
                    thread::sleep(Duration::from_millis(20));
                }
                Err(error) => panic!("Service fixture accept failed: {error}"),
            }
        }
    });
    let operation = PairingOperation::start_with_registration(
        move || Some(service),
        || {},
        path.clone(),
        PairingStart::Registered,
    );
    ready.recv_timeout(Duration::from_secs(5)).unwrap();
    let read =
        || serde_json::from_slice::<serde_json::Value>(&std::fs::read(&path).unwrap()).unwrap();
    support::wait_for(
        || fs::read_to_string(&journal).is_ok_and(|text| text.contains("PairingRemoved")),
        "The Pairing removal was not journaled while replacement was denied",
    );
    support::wait_for(
        || operation.delivery_status() == DeliveryStatus::Ready,
        "The surviving Pairing did not restore Ready after removal",
    );
    assert_eq!(fs::read(&path).unwrap(), old_bytes);
    revoke.send(()).unwrap();
    support::wait_for(
        || fs::read_to_string(&journal).is_ok_and(|text| text.contains("Revoked")),
        "Revocation was not journaled while replacement was denied",
    );
    assert_eq!(fs::read(&path).unwrap(), old_bytes);
    let restarted_directory = tempfile::tempdir().unwrap();
    let restarted_path = restarted_directory.path().join("registration.json");
    fs::copy(&path, &restarted_path).unwrap();
    fs::copy(&pending_path, restarted_path.with_extension("pending.json")).unwrap();
    fs::copy(&journal, restarted_path.with_extension("cleanup.json")).unwrap();
    let restarted = receiver_core::registration::RegistrationStore::from_storage(
        windows_app::platform_storage(restarted_directory.path().to_owned()),
    );
    assert!(restarted.enrollment().unwrap().is_none());
    assert!(
        restarted
            .finish_enrollment("fixture-revocation", true)
            .is_err()
    );
    assert_revoked_on_startup(restarted_path);
    server.join().unwrap();
    drop(locked);
    support::wait_for(
        || !journal.exists() && read()["receiver_id"].is_null(),
        "Revocation did not retry the registration replacement",
    );
    let stored = read();
    assert!(stored["protected_receiver_token"].is_null());
    assert_eq!(stored["receiver_revoked"], true);
    assert!(stored["active_pairings"].as_object().unwrap().is_empty());
    assert!(stored["provisional_pairing"].is_null());
    assert!(stored["enrollment"].is_null());
    assert!(!pending_path.exists());
    for (file, content) in settings {
        assert_eq!(
            fs::read_to_string(directory.path().join(file)).unwrap(),
            content
        );
    }
    support::wait_for(
        || operation.delivery_status() == DeliveryStatus::Revoked,
        "Revocation did not stop the Receiver",
    );
    operation.shutdown();
    assert_revoked_on_startup(path);
}

fn assert_revoked_on_startup(path: std::path::PathBuf) {
    let restarted = PairingOperation::start_with_registration(
        || panic!("a revoked Receiver attempted to connect"),
        || {},
        path,
        PairingStart::Registered,
    );
    support::wait_for(
        || restarted.delivery_status() == DeliveryStatus::Revoked,
        "Revocation reason was lost on restart",
    );
    restarted.shutdown();
}

#[test]
fn unusable_local_credentials_require_explicit_replacement_and_keep_the_old_pairings() {
    use windows_app::service::{PairingOutcome, PairingProgress};

    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("registration.json");
    for credential in [json!(null), json!([1])] {
        let saved = json!({
            "version": 4, "receiver_id": "old-receiver",
            "protected_receiver_token": credential,
            "active_pairings": {
                "old-pairing": {"sender_id": "old-sender", "protected_key": dpapi::protect(&[11; 32]), "name": "Old phone"}
            }
        })
        .to_string();
        std::fs::write(&path, &saved).unwrap();
        let startup = PairingOperation::start_with_registration(
            || panic!("startup tried automatic registration with unusable R"),
            || {},
            path.clone(),
            PairingStart::Registered,
        );
        support::wait_for(
            || startup.delivery_status() == DeliveryStatus::MissingCredential,
            "The missing local credential reason was not reported",
        );
        startup.shutdown();

        let (listener, service) = listen();
        let server = thread::spawn(move || {
            let mut connection = BufReader::new(accept(&acceptor(), &listener));
            let (request, headers, body) = read_request_parts(&mut connection);
            assert_eq!(request, "POST /v2/pairing-sessions HTTP/1.1\r\n");
            assert!(
                !headers
                    .iter()
                    .any(|header| header.to_lowercase().starts_with("authorization:"))
            );
            assert_eq!(
                serde_json::from_slice::<serde_json::Value>(&body).unwrap()["mode"],
                "new_receiver"
            );
            write_response(connection.get_mut(), "503 Service Unavailable", &json!({}));
        });
        let replacement = PairingOperation::start_with_registration(
            move || Some(service),
            || {},
            path.clone(),
            PairingStart::Fresh,
        );
        support::wait_for(
            || {
                matches!(
                    replacement.current(),
                    PairingProgress::Finished(PairingOutcome::CreateFailed)
                )
            },
            "The replacement request did not report failure",
        );
        replacement.shutdown();
        server.join().unwrap();
        assert_eq!(std::fs::read_to_string(&path).unwrap(), saved);
    }
}

#[test]
fn startup_keeps_receivers_without_usable_pairings_connected_but_not_ready() {
    for pairings in [
        json!({}),
        json!({"lost": {"sender_id": "sender", "protected_key": [1, 2], "name": "Lost"}}),
    ] {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("registration.json");
        std::fs::write(
            &path,
            json!({
                "version": 4, "receiver_id": "receiver-1",
                "protected_receiver_token": dpapi::protect(RECEIVER_TOKEN.as_bytes()),
                "active_pairings": pairings,
            })
            .to_string(),
        )
        .unwrap();
        let (listener, service) = listen();
        let (pong, ready) = mpsc::channel();
        let (stop, stopped) = mpsc::channel();
        let server = thread::spawn(move || {
            let mut socket = accept_delivery(accept(&acceptor(), &listener));
            socket.send(Message::Ping(vec![17].into())).unwrap();
            assert_eq!(socket.read().unwrap(), Message::Pong(vec![17].into()));
            pong.send(()).unwrap();
            stopped.recv_timeout(Duration::from_secs(5)).unwrap();
        });
        let operation = PairingOperation::start_with_registration(
            move || Some(service),
            || {},
            path,
            PairingStart::Registered,
        );
        ready.recv_timeout(Duration::from_secs(5)).unwrap();
        support::wait_for(
            || {
                let status = operation.delivery_status();
                assert_ne!(status, DeliveryStatus::Ready);
                status == DeliveryStatus::Unregistered
            },
            "connected Receiver did not finish checking its Pairings",
        );
        operation.shutdown();
        stop.send(()).unwrap();
        server.join().unwrap();
    }
}

#[test]
fn promotes_the_issued_credential_on_restart_after_the_pairing_deadline() {
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("registration.json");
    let (listener, service) = listen();
    let origin = format!(
        "https://localhost:{}",
        listener.local_addr().unwrap().port()
    );
    std::fs::write(
        &path,
        json!({
            "version": 4,
            "active_pairings": {},
            "provisional_pairing": {
                "session_id": "session-1", "receiver_id": "receiver-1",
                "pairing_id": "pairing-1", "sender_id": "sender-1",
                "protected_key": dpapi::protect(&[11; 32]),
            },
            "enrollment": {
                "origin": origin, "session_id": "session-1", "receiver_id": "receiver-1",
                "operation_id": "fixture-issue-16",
                "expires_at": {"secs_since_epoch": 1, "nanos_since_epoch": 0},
                "phase": {"Issued": dpapi::protect(RECEIVER_TOKEN.as_bytes())},
            },
        })
        .to_string(),
    )
    .unwrap();
    let (stop, stopped) = mpsc::channel();
    let server = thread::spawn(move || {
        let _socket = accept_delivery(accept(&acceptor(), &listener));
        stopped.recv_timeout(Duration::from_secs(5)).unwrap();
    });
    let operation = PairingOperation::start_with_registration(
        move || Some(service),
        || {},
        path.clone(),
        PairingStart::ResumePending,
    );
    support::wait_for(
        || operation.delivery_status() == DeliveryStatus::Ready,
        "Restart did not recover the accepted Receiver credential",
    );
    let stored: serde_json::Value = serde_json::from_slice(&std::fs::read(path).unwrap()).unwrap();
    assert!(stored["enrollment"].is_null() && stored["provisional_pairing"].is_null());
    assert_eq!(
        stored["active_pairings"]["pairing-1"]["sender_id"],
        "sender-1"
    );
    operation.shutdown();
    stop.send(()).unwrap();
    server.join().unwrap();
}

pub(super) fn reject_occupied_slot(connection: Connection) {
    let mut occupied = BufReader::new(connection);
    let (request, headers, _) = read_request_parts(&mut occupied);
    assert_eq!(request, "GET /v2/receiver/events HTTP/1.1\r\n");
    assert!(headers.iter().any(|header| {
        header
            .trim()
            .eq_ignore_ascii_case(&format!("Authorization: Bearer {RECEIVER_TOKEN}"))
    }));
    write_response(
        occupied.get_mut(),
        "409 Conflict",
        &json!({"code":"receiver_already_connected"}),
    );
}

#[test]
fn registered_receiver_recovers_from_an_unsupported_frame() {
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("registration.json");
    std::fs::write(
        &path,
        json!({
            "version": 4,
            "receiver_id": "receiver-1",
            "protected_receiver_token": dpapi::protect(RECEIVER_TOKEN.as_bytes()),
            "active_pairings": {
                "pairing-1": {
                    "sender_id": "sender-1",
                    "protected_key": dpapi::protect(&[11; 32]),
                    "name": "Fixture phone"
                }
            }
        })
        .to_string(),
    )
    .unwrap();
    let (listener, service) = listen();
    let (send_unsupported, unsupported) = mpsc::channel();
    let (reconnected, connected) = mpsc::channel();
    let (stop, stopped) = mpsc::channel();
    let server = thread::spawn(move || {
        let acceptor = acceptor();
        let mut first = accept_delivery(accept(&acceptor, &listener));
        unsupported.recv_timeout(Duration::from_secs(5)).unwrap();
        first.send(Message::Binary(vec![1].into())).unwrap();
        assert!(matches!(
            first.read().unwrap(),
            Message::Close(Some(frame)) if frame.code == CloseCode::Protocol
        ));
        let mut next = accept_delivery(accept(&acceptor, &listener));
        next.send(Message::Ping(vec![42].into())).unwrap();
        assert_eq!(next.read().unwrap(), Message::Pong(vec![42].into()));
        reconnected.send(()).unwrap();
        stopped.recv_timeout(Duration::from_secs(5)).unwrap();
    });
    let operation = PairingOperation::start_with_registration(
        move || Some(service),
        || {},
        path,
        PairingStart::Registered,
    );
    support::wait_for(
        || operation.delivery_status() == DeliveryStatus::Ready,
        "Receiver did not become Ready",
    );
    send_unsupported.send(()).unwrap();
    support::wait_for(
        || operation.delivery_status() == DeliveryStatus::Protocol,
        "Receiver did not expose a protocol error",
    );
    connected.recv_timeout(Duration::from_secs(5)).unwrap();
    support::wait_for(
        || operation.delivery_status() == DeliveryStatus::Ready,
        "Receiver stayed Not Ready after reconnecting",
    );
    operation.shutdown();
    stop.send(()).unwrap();
    server.join().unwrap();
}
