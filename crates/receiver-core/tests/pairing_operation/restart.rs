use super::*;
use receiver_core::{DeliveryStatus, Event, ReceptionStartup};

#[test]
fn recovery_restarts_after_saving_r_and_reconciles_before_exposing_associations() {
    let directory = tempdir().unwrap();
    let storage = test_storage::storage(&directory);
    let core = Core::start(storage.clone(), true, || {}).unwrap();
    let path = core.registration().path().to_owned();
    let previous = json!({
        "version": 5,
        "receiver_id": "receiver-1",
        "active_pairings": {
            "lost": {"sender_id":"approver", "protected_key": [], "name":"Unavailable"},
            "removed": {"sender_id":"other", "protected_key": protect(&[3;32]), "name":"Removed"},
            "surviving": {"sender_id":"backup", "protected_key": protect(&[4;32]), "name":"Backup"}
        }
    });
    fs::write(&path, previous.to_string()).unwrap();
    let (listener, service) = listen();
    let peer = acceptor();
    let options = settings();
    let operation = core
        .start_pairing(
            Some(service.clone()),
            PairingStart::RecoverReceiver,
            options.clone(),
        )
        .unwrap();
    assert!(operation.recovering_receiver);
    let mut request = BufReader::new(accept(&peer, &listener));
    let (line, _, body) = read_request_parts(&mut request);
    assert_eq!(line, "POST /v2/pairing-sessions HTTP/1.1\r\n");
    assert_eq!(
        serde_json::from_slice::<Value>(&body).unwrap(),
        json!({"mode":"recover_receiver", "receiverId":"receiver-1"})
    );
    let mut session = snapshot("recovery", "awaiting_authorization", 30);
    session["mode"] = json!("recover_receiver");
    write_response(
        request.get_mut(),
        "201 Created",
        &json!({
            "session": session, "pairingToken": TOKEN, "pairingTokenExpiresAt": session["expiresAt"]
        }),
    );
    let mut events = accept_events(accept(&peer, &listener), "recovery");
    send_state(&mut events, &session);
    wait_for(|| operation.qr().is_some(), "recovery QR");
    session["state"] = json!("awaiting_confirmation");
    session["senderId"] = json!("approver");
    send_state(&mut events, &session);
    let mut report = BufReader::new(accept(&peer, &listener));
    let (line, headers, body) = read_request_parts(&mut report);
    assert_eq!(
        line,
        "POST /v2/pairing-sessions/recovery/complete HTTP/1.1\r\n"
    );
    assert_bearer(&headers, TOKEN);
    assert_eq!(
        serde_json::from_slice::<Value>(&body).unwrap(),
        json!({
            "keyConfirmation":"confirmed", "retainedPairingIds":["removed","surviving"]
        })
    );
    session["receiverConfirmed"] = json!(true);
    write_response(report.get_mut(), "200 OK", &session);
    options.connectivity.set_suspended(true);
    session["state"] = json!("credential_ready");
    session["senderConfirmed"] = json!(true);
    send_state(&mut events, &session);
    let mut redemption = BufReader::new(accept(&peer, &listener));
    assert!(!assert_redeem(&mut redemption, "recovery", 0).is_empty());
    write_response(
        redemption.get_mut(),
        "200 OK",
        &json!({
            "receiverId":"receiver-1", "receiverToken": RECEIVER_TOKEN
        }),
    );
    wait_for(
        || operation.delivery_status() == DeliveryStatus::Suspended,
        "saved R before upgrade",
    );
    assert_eq!(read_registration(&path), previous);
    let staged_path = path.with_extension("pending.json");
    let mut staged = read_registration(&staged_path);
    assert!(staged["provisional_pairing"].is_null());
    assert_eq!(
        unprotect(&staged["enrollment"]["phase"]["Issued"]),
        RECEIVER_TOKEN.as_bytes()
    );
    core.stop();
    drop(core);
    // Restart after the original redemption deadline with an already issued R.
    staged["enrollment"]["expires_at"] = json!(std::time::UNIX_EPOCH);
    fs::write(&staged_path, staged.to_string()).unwrap();

    let restarted = Core::start(storage, true, || {}).unwrap();
    let options = settings();
    assert_eq!(
        restarted
            .start_reception(
                Some(service.clone()),
                &options.connectivity,
                || Some(7),
                || None
            )
            .unwrap(),
        ReceptionStartup::PendingEnrollment {
            recovering_receiver: true
        }
    );
    let resumed = restarted
        .start_pairing(Some(service), PairingStart::ResumePending, options)
        .unwrap();
    let first = accept_request(&peer, &listener, Duration::from_secs(5));
    assert!(
        !first.is_pairing_snapshot(),
        "snapshot requested before the first replacement upgrade"
    );
    let mut delivery = accept_delivery(first);
    let mut snapshot_response = accept_pairing_snapshot(&peer, &listener, RECEIVER_TOKEN);
    assert!(
        restarted
            .registration()
            .snapshot()
            .unwrap()
            .pairings
            .is_empty()
    );
    assert!(restarted.registration().recovery_refresh_pending().unwrap());
    use tokio_tungstenite::tungstenite::Message;
    send_authenticated_delivery(
        &mut delivery,
        "removed",
        "other",
        &[3; 32],
        ("before-reconciliation", 11),
        json!({"type":"verification_message", "smsText":"Removed SMS"}),
    );
    delivery.send(Message::Ping(vec![9].into())).unwrap();
    assert_eq!(delivery.read().unwrap(), Message::Pong(vec![9].into()));
    assert!(
        std::iter::from_fn(|| restarted.next_event())
            .all(|event| !matches!(event, Event::Original(_)))
    );
    write_response(
        &mut snapshot_response,
        "200 OK",
        &json!({
            "items": [{"pairingId":"surviving", "senderId":"backup"}]
        }),
    );
    wait_for(
        || restarted.snapshot().delivery == DeliveryStatus::Ready,
        "surviving association reconciled",
    );
    assert_eq!(resumed.progress(), PairingProgress::RecoveryConnected);
    assert_receipt(&mut delivery, "other", "before-reconciliation");
    assert!(!staged_path.exists());
    assert_eq!(
        read_registration(&path)["active_pairings"],
        json!({"surviving": {"sender_id":"backup", "protected_key":protect(&[4;32]), "name":"Backup"}})
    );
    drop(resumed);
    send_authenticated_delivery(
        &mut delivery,
        "surviving",
        "backup",
        &[4; 32],
        ("after-recovery", 17),
        json!({"type":"verification_message", "smsText":"Recovered SMS"}),
    );
    assert_receipt(&mut delivery, "backup", "after-recovery");
    wait_for(
        || {
            std::iter::from_fn(|| restarted.next_event()).any(|event| {
        matches!(event, Event::Original(message) if message.original.body == "Recovered SMS")
    })
        },
        "recovered original",
    );
    restarted.stop();
    assert_peer_left(&mut delivery);
}

#[test]
fn superseded_attempt_cannot_promote_its_authenticated_socket() {
    let directory = tempdir().unwrap();
    let core = Core::start(test_storage::storage(&directory), true, || {}).unwrap();
    let path = core.registration().path();
    let (listener, service) = listen();
    let peer = acceptor();
    let old = core
        .start_pairing(Some(service.clone()), PairingStart::Fresh, settings())
        .unwrap();
    let waiting = snapshot("session-1", "awaiting_authorization", 30);
    accept_creation(accept(&peer, &listener), &waiting);
    let mut events = accept_events(accept(&peer, &listener), "session-1");
    send_state(&mut events, &waiting);
    wait_for(|| old.qr().is_some(), "old QR");
    let qr = decode_qr(&old.qr().unwrap().0);
    let claim = claim(waiting);
    send_state(&mut events, &claim);
    sender_handshake(&mut events, &qr);
    let mut report = accept_completion(accept(&peer, &listener), "session-1");
    credential_ready(&mut events, report.get_mut(), claim);
    let mut redemption = BufReader::new(accept(&peer, &listener));
    assert_redeem(&mut redemption, "session-1", 0);
    write_response(
        redemption.get_mut(),
        "200 OK",
        &json!({
            "receiverId":"receiver-1", "receiverToken": RECEIVER_TOKEN
        }),
    );
    let upgrade = accept(&peer, &listener);
    assert!(!path.exists());

    let suspended = settings();
    suspended.connectivity.set_suspended(true);
    let replacement = core
        .start_pairing(
            Some(service),
            PairingStart::ResumePending,
            suspended.clone(),
        )
        .unwrap();
    assert_eq!(
        old.progress(),
        PairingProgress::Finished(PairingOutcome::Superseded)
    );
    assert!(old.qr().is_none());
    old.cancel();
    drop(old);
    drop(upgrade);
    wait_for(
        || replacement.delivery_status() == DeliveryStatus::Suspended,
        "replacement still owns the saved R",
    );
    assert!(!path.exists());
    suspended.connectivity.set_suspended(false);
    let mut resumed_delivery = accept_delivery(accept(&peer, &listener));
    wait_for(
        || matches!(replacement.progress(), PairingProgress::Completed { .. }),
        "only the replacement promotes the pending registration",
    );
    assert_eq!(read_registration(path)["receiver_id"], "receiver-1");
    core.stop();
    assert_peer_left(&mut resumed_delivery);
}

#[test]
fn cancel_and_refresh_leave_only_the_refreshed_qr_available() {
    let directory = tempdir().unwrap();
    let core = Core::start(test_storage::storage(&directory), true, || {}).unwrap();
    let (listener, service) = listen();
    let peer = acceptor();
    let options = settings();
    let first = core
        .start_pairing(
            Some(service.clone()),
            PairingStart::PairOrResume,
            options.clone(),
        )
        .unwrap();
    let waiting = snapshot("first", "awaiting_authorization", 30);
    accept_creation(accept(&peer, &listener), &waiting);
    let mut events = accept_events(accept(&peer, &listener), "first");
    send_state(&mut events, &waiting);
    wait_for(|| first.qr().is_some(), "first QR");
    assert!(
        core.refresh_pairing(&first, Some(service.clone()), options.clone())
            .is_err()
    );
    core.pairing_operation().unwrap().cancel();
    assert_delete(accept(&peer, &listener), "first");
    wait_for(
        || first.progress() == PairingProgress::Finished(PairingOutcome::Canceled),
        "first cancellation",
    );
    assert!(first.qr().is_none());

    let next = core
        .refresh_pairing(&first, Some(service.clone()), options.clone())
        .unwrap();
    let waiting = snapshot("refreshed", "awaiting_authorization", 30);
    accept_creation(accept(&peer, &listener), &waiting);
    let mut events = accept_events(accept(&peer, &listener), "refreshed");
    send_state(&mut events, &waiting);
    wait_for(|| next.qr().is_some(), "refreshed QR");
    assert_eq!(decode_qr(&next.qr().unwrap().0)["sessionId"], "refreshed");
    assert!(
        core.refresh_pairing(&first, Some(service), options)
            .is_err()
    );
    first.cancel();
    assert!(next.qr().is_some());
    core.stop();
}

#[test]
fn refreshing_an_implicit_pair_request_cannot_replace_a_registered_receiver() {
    let directory = tempdir().unwrap();
    let core = Core::start(test_storage::storage(&directory), true, || {}).unwrap();
    let previous = json!({
        "version": 5, "receiver_id": "receiver-1",
        "protected_receiver_token": protect(RECEIVER_TOKEN.as_bytes()),
        "active_pairings": {},
    });
    let path = core.registration().path();
    fs::write(path, previous.to_string()).unwrap();
    let (listener, service) = listen();
    listener.set_nonblocking(true).unwrap();
    let first = core
        .start_pairing(
            Some(service.clone()),
            PairingStart::PairOrResume,
            settings(),
        )
        .unwrap();
    let denied = PairingProgress::Finished(PairingOutcome::CreateFailed);
    wait_for(
        || first.progress() == denied,
        "implicit pairing cannot replace saved R",
    );
    let refreshed = core
        .refresh_pairing(&first, Some(service), settings())
        .unwrap();
    wait_for(
        || refreshed.progress() == denied,
        "refresh preserves the original request",
    );
    assert_eq!(read_registration(path), previous);
    assert_eq!(
        listener.accept().unwrap_err().kind(),
        std::io::ErrorKind::WouldBlock
    );
    core.stop();
}
