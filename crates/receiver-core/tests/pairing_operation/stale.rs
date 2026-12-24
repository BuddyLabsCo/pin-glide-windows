use super::*;
use receiver_core::DeliveryStatus;

#[test]
fn superseded_attempt_cannot_promote_its_authenticated_socket() {
    let directory = tempdir().unwrap();
    let mut core = Core::start(test_storage::storage(&directory), true, || {}).unwrap();
    let (opened, authenticated) = mpsc::channel();
    let (resume, released) = mpsc::channel();
    let pause = std::sync::Mutex::new(Some((opened, released)));
    core.before_pairing_promotion_for_test(move || {
        if let Some((opened, released)) = pause.lock().unwrap().take() {
            opened.send(()).unwrap();
            released.recv_timeout(Duration::from_secs(5)).unwrap();
        }
    });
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
    let mut old_delivery = accept_delivery(accept(&peer, &listener));
    authenticated.recv_timeout(Duration::from_secs(5)).unwrap();
    let pending = path.with_extension("pending.json");
    let saved = fs::read(&pending).unwrap();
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
    resume.send(()).unwrap();
    assert_peer_left(&mut old_delivery);
    wait_for(
        || old.worker_finished(),
        "the authenticated stale worker has settled",
    );
    wait_for(
        || replacement.delivery_status() == DeliveryStatus::Suspended,
        "replacement still owns the saved R",
    );
    assert!(!path.exists());
    assert_eq!(fs::read(pending).unwrap(), saved);
    assert_eq!(core.snapshot().pairing, Some(PairingStatus::Registering));
    assert_eq!(core.snapshot().delivery, DeliveryStatus::Suspended);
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
