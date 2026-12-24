use super::*;
use receiver_core::{DeliveryStatus, Event, ReceptionStartup};
use tokio_tungstenite::tungstenite::Message;

#[test]
fn explicit_enrollment_preserves_unreadable_pending_storage() {
    let (listener, service) = listen();
    listener.set_nonblocking(true).unwrap();
    for start in [PairingStart::Fresh, PairingStart::RecoverReceiver] {
        let directory = tempdir().unwrap();
        let core = Core::start(test_storage::storage(&directory), true, || {}).unwrap();
        let path = core.registration().path();
        let previous = br#"{"version":4,"receiver_id":"receiver-1","active_pairings":{}}"#;
        fs::write(path, previous).unwrap();
        let pending = path.with_extension("pending.json");
        fs::create_dir(&pending).unwrap();
        let sentinel = pending.join("preserve");
        fs::write(&sentinel, b"unreadable record").unwrap();
        let operation = core
            .start_pairing(Some(service.clone()), start, settings())
            .unwrap();
        wait_for(
            || {
                operation.progress()
                    == PairingProgress::Finished(PairingOutcome::EnrollmentUnavailable)
            },
            "unreadable pending record",
        );
        assert_eq!(
            listener.accept().unwrap_err().kind(),
            std::io::ErrorKind::WouldBlock
        );
        assert_eq!(fs::read(path).unwrap(), previous);
        assert_eq!(fs::read(sentinel).unwrap(), b"unreadable record");
    }
}

fn registered(core: &Core, recovery_pending: bool) {
    fs::write(core.registration().path(), json!({
        "version": 6,
        "receiver_id":"receiver-1",
        "protected_receiver_token": protect(RECEIVER_TOKEN.as_bytes()),
        "recovery_refresh_pending": recovery_pending,
        "active_pairings": {"pairing-1": {"sender_id":"sender-1", "protected_key":protect(&[8;32]), "name":"Phone"}},
    }).to_string()).unwrap();
}

#[test]
fn registered_entry_points_share_the_socket_and_inbox_until_replacement() {
    let directory = tempdir().unwrap();
    let core = Core::start(test_storage::storage(&directory), true, || {}).unwrap();
    registered(&core, false);
    let (listener, service) = listen();
    let peer = acceptor();
    let options = settings();
    assert_eq!(
        core.start_reception(
            Some(service.clone()),
            &options.connectivity,
            || Some(7),
            || None
        )
        .unwrap(),
        ReceptionStartup::Registered
    );
    let first = respond_before_delivery(
        &peer,
        &listener,
        &json!({"items":[{"pairingId":"pairing-1","senderId":"sender-1"}]}),
    );
    let mut delivery = accept_delivery(first);
    wait_for(
        || core.snapshot().delivery == DeliveryStatus::Ready,
        "original reception is Ready",
    );
    send_authenticated_delivery(
        &mut delivery,
        "pairing-1",
        "sender-1",
        &[8; 32],
        ("before-start", 1),
        json!({"type":"verification_message", "smsText":"Original on the first socket"}),
    );
    assert_receipt(&mut delivery, "sender-1", "before-start");
    let mut original = None;
    wait_for(
        || {
            original = std::iter::from_fn(|| core.next_event()).find_map(|event| match event {
                Event::Original(message) => Some(message.source),
                _ => None,
            });
            original.is_some()
        },
        "the first reception published the original",
    );
    let original = original.unwrap();

    let repeated = core
        .start_pairing(
            Some(service.clone()),
            PairingStart::Registered,
            options.clone(),
        )
        .unwrap();
    wait_for(
        || repeated.worker_finished(),
        "repeat registered operation has settled",
    );
    let compatibility = core
        .start_host_pairing(
            || panic!("a repeated registered start must reuse the active reception"),
            PairingStart::Registered,
            options.clone(),
            None,
        )
        .unwrap();
    wait_for(
        || compatibility.worker_finished(),
        "repeat compatibility operation has settled",
    );
    assert_eq!(
        core.start_reception(
            Some(service.clone()),
            &options.connectivity,
            || None,
            || None
        )
        .unwrap(),
        ReceptionStartup::Registered
    );
    listener.set_nonblocking(true).unwrap();
    assert_eq!(
        listener.accept().unwrap_err().kind(),
        std::io::ErrorKind::WouldBlock
    );
    assert!(original.is_active());
    delivery.send(Message::Ping(vec![7].into())).unwrap();
    assert_eq!(delivery.read().unwrap(), Message::Pong(vec![7].into()));

    let replacement = core
        .start_pairing(Some(service), PairingStart::Fresh, options)
        .unwrap();
    assert_peer_left(&mut delivery);
    assert!(!original.is_active());
    assert_eq!(core.snapshot().delivery, DeliveryStatus::Unregistered);
    let mut creation = BufReader::new(accept(&peer, &listener));
    assert_eq!(
        read_request_parts(&mut creation).0,
        "POST /v2/pairing-sessions HTTP/1.1\r\n"
    );
    write_response(creation.get_mut(), "503 Service Unavailable", &json!({}));
    wait_for(
        || replacement.progress() == PairingProgress::Finished(PairingOutcome::CreateFailed),
        "replacement creation failed",
    );
    assert_eq!(core.snapshot().delivery, DeliveryStatus::Unregistered);
}

#[test]
fn add_sender_waits_for_recovery_reconciliation() {
    let directory = tempdir().unwrap();
    let core = Core::start(test_storage::storage(&directory), true, || {}).unwrap();
    registered(&core, true);
    let (listener, service) = listen();
    let peer = acceptor();
    let options = settings();
    assert_eq!(
        core.start_reception(
            Some(service.clone()),
            &options.connectivity,
            || Some(7),
            || None
        )
        .unwrap(),
        ReceptionStartup::Registered
    );
    let mut delivery = accept_delivery(accept_request(&peer, &listener, Duration::from_secs(5)));
    let mut reconciliation = accept_pairing_snapshot(&peer, &listener, RECEIVER_TOKEN);
    let blocked = core
        .start_pairing(
            Some(service.clone()),
            PairingStart::AddSender,
            options.clone(),
        )
        .unwrap();
    wait_for(
        || blocked.progress() == PairingProgress::Finished(PairingOutcome::CreateFailed),
        "recovering Receiver declined Add Sender",
    );
    assert_eq!(
        listener.accept().unwrap_err().kind(),
        std::io::ErrorKind::WouldBlock
    );
    write_response(
        &mut reconciliation,
        "200 OK",
        &json!({"items":[{"pairingId":"pairing-1","senderId":"sender-1"}]}),
    );
    wait_for(
        || core.snapshot().delivery == DeliveryStatus::Ready,
        "reconciled Receiver is Ready",
    );

    let allowed = core
        .refresh_pairing(&blocked, Some(service), options)
        .unwrap();
    let mut request = BufReader::new(accept(&peer, &listener));
    let (line, headers, body) = read_request_parts(&mut request);
    assert_eq!(line, "POST /v2/pairing-sessions HTTP/1.1\r\n");
    assert_bearer(&headers, RECEIVER_TOKEN);
    assert_eq!(
        serde_json::from_slice::<Value>(&body).unwrap(),
        json!({"mode":"add_sender", "receiverId":"receiver-1"})
    );
    let mut waiting = snapshot("add", "awaiting_authorization", 30);
    waiting["mode"] = json!("add_sender");
    write_response(
        request.get_mut(),
        "201 Created",
        &json!({"session":waiting, "pairingToken":TOKEN, "pairingTokenExpiresAt":waiting["expiresAt"]}),
    );
    let mut socket = accept_events(accept(&peer, &listener), "add");
    send_state(&mut socket, &waiting);
    wait_for(
        || allowed.qr().is_some(),
        "Add Sender QR after reconciliation",
    );
    let mut claimed = claim(waiting);
    claimed["pairingId"] = json!("second-pairing");
    claimed["senderId"] = json!("second-sender");
    let qr = decode_qr(&allowed.qr().unwrap().0);
    send_state(&mut socket, &claimed);
    let key = sender_handshake(&mut socket, &qr);
    let mut confirmation = accept_completion(accept(&peer, &listener), "add");
    claimed["receiverConfirmed"] = json!(true);
    write_response(confirmation.get_mut(), "200 OK", &claimed);
    claimed["senderConfirmed"] = json!(true);
    claimed["state"] = json!("completed");
    send_state(&mut socket, claimed);
    wait_for(
        || matches!(allowed.progress(), PairingProgress::Completed { .. }),
        "Add Sender completes after recovery",
    );
    let saved = read_registration(core.registration().path());
    assert_eq!(
        unprotect(&saved["active_pairings"]["second-pairing"]["protected_key"]),
        key
    );
    assert!(saved["active_pairings"]["pairing-1"].is_object());
    delivery.send(Message::Ping(vec![9].into())).unwrap();
    assert_eq!(delivery.read().unwrap(), Message::Pong(vec![9].into()));
    wait_for(
        || core.snapshot().delivery == DeliveryStatus::Ready,
        "readiness refreshed on the original socket",
    );
}
