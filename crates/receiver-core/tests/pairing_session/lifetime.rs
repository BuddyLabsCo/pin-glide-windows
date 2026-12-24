use super::*;
use std::sync::{
    Mutex,
    atomic::{AtomicBool, Ordering},
};

#[test]
fn replacing_an_in_flight_report_discards_the_staged_key() {
    let directory = tempfile::tempdir().unwrap();
    let core = Core::start(platform::storage(&directory), true, || {}).unwrap();
    let old_peer = Peer::new();
    let fresh_peer = Peer::new();
    thread::scope(|scope| {
        let ClaimFixture {
            claim,
            mut events,
            qr,
            ..
        } = old_peer.claim(&core, EXPIRY);
        let old = scope.spawn(|| {
            runtime::run(async {
                assert_eq!(
                    claim
                        .confirm(std::future::pending::<()>(), |_| {})
                        .await
                        .err(),
                    Some(PairingOutcome::Canceled)
                );
            });
        });
        let key = sender::sender_handshake(&mut events, &qr);
        let completion = confirmation::accept_report(&old_peer);
        confirmation::assert_provisional(&core, &key);
        let fresh = scope.spawn(|| fresh_peer.run(&core));
        let mut fresh_session = fresh_peer.create("fresh", "restricted-fresh", EXPIRY);
        let mut current = fresh_peer.open("fresh", "restricted-fresh", &fresh_session);
        wait_for(&core, PairingStatus::Waiting { seconds: 300 });
        let code = core.observe_pairing().unwrap().qr().unwrap().0;
        let mut delete = old_peer.delete("old", "restricted-old");
        drop(completion);
        delete.write_all(NO_CONTENT).unwrap();
        old.join().unwrap();
        assert_replacement_survives(&core, &code);
        fresh_session["state"] = json!("expired");
        send_state(&mut current, &fresh_session);
        assert_eq!(fresh.join().unwrap(), PairingOutcome::Expired);
    });
}

#[test]
fn a_late_claim_completion_cannot_replace_the_refreshed_qr() {
    let directory = tempfile::tempdir().unwrap();
    let (core, armed, ready, release) = pause_next_wake(platform::storage(&directory));
    let peer = Peer::new();
    thread::scope(|scope| {
        let ClaimFixture {
            claim,
            mut events,
            mut session,
            qr,
        } = peer.claim(&core, EXPIRY);
        let old = scope.spawn(|| {
            runtime::run(async {
                assert_eq!(
                    claim
                        .confirm(std::future::pending::<()>(), |_| {})
                        .await
                        .err(),
                    Some(PairingOutcome::Canceled)
                );
            });
        });
        let key = sender::sender_handshake(&mut events, &qr);
        let mut completion = confirmation::accept_report(&peer);
        confirmation::assert_provisional(&core, &key);
        // The observer wakes on an empty-to-nonempty event queue transition.
        while core.next_event().is_some() {}
        assert_eq!(core.snapshot().pairing, Some(PairingStatus::Confirming));
        armed.store(true, Ordering::SeqCst);
        session["receiverConfirmed"] = json!(true);
        confirmation::write_snapshot(&mut completion, &session).unwrap();
        session["state"] = json!("credential_ready");
        session["senderConfirmed"] = json!(true);
        send_state(&mut events, &session);
        ready.recv_timeout(Duration::from_secs(5)).unwrap();
        assert_eq!(core.snapshot().pairing, Some(PairingStatus::Registering));
        confirmation::assert_provisional(&core, &key);

        let fresh = scope.spawn(|| peer.run(&core));
        let mut fresh_session = peer.create("fresh", "restricted-fresh", EXPIRY);
        let mut current = peer.open("fresh", "restricted-fresh", &fresh_session);
        wait_for(&core, PairingStatus::Waiting { seconds: 300 });
        let code = core.observe_pairing().unwrap().qr().unwrap().0;
        release.send(()).unwrap();
        peer.delete("old", "restricted-old")
            .write_all(NO_CONTENT)
            .unwrap();
        old.join().unwrap();
        assert_replacement_survives(&core, &code);
        fresh_session["state"] = json!("expired");
        send_state(&mut current, &fresh_session);
        assert_eq!(fresh.join().unwrap(), PairingOutcome::Expired);
    });
}

fn assert_replacement_survives(core: &Core, code: &Arc<qrcode::QrCode>) {
    assert!(matches!(
        core.snapshot().pairing,
        Some(PairingStatus::Waiting { .. })
    ));
    assert!(Arc::ptr_eq(
        code,
        &core.observe_pairing().unwrap().qr().unwrap().0
    ));
    assert!(
        !core
            .registration()
            .path()
            .with_extension("pending.json")
            .exists()
    );
    assert!(core.registration().enrollment().unwrap().is_none());
}

#[test]
fn abandoning_the_waiting_future_or_claim_clears_the_active_attempt() {
    let directory = tempfile::tempdir().unwrap();
    let core = start(&directory);
    let peer = Peer::new();
    thread::scope(|scope| {
        let (stop, abandon) = tokio::sync::oneshot::channel::<()>();
        let worker = scope.spawn(|| {
            runtime::run(async {
                tokio::select! {
                    _ = abandon => {}
                    _ = core.pair(&peer.service, PairingTarget::NewReceiver,
                        std::future::pending::<()>(), |_| {}) => panic!("unexpected completion"),
                }
            })
        });
        let session = peer.create("first", "restricted-first", EXPIRY);
        let _events = peer.open("first", "restricted-first", &session);
        wait_for(&core, PairingStatus::Waiting { seconds: 300 });
        stop.send(()).unwrap();
        worker.join().unwrap();
        peer.delete("first", "restricted-first")
            .write_all(NO_CONTENT)
            .unwrap();
        assert!(core.observe_pairing().unwrap().qr().is_none());
        assert_eq!(
            core.snapshot().pairing,
            Some(PairingStatus::Finished(PairingOutcome::Canceled))
        );
    });
    let ClaimFixture {
        claim,
        events: _events,
        ..
    } = peer.claim(&core, EXPIRY);
    drop(claim);
    peer.delete("old", "restricted-old")
        .write_all(NO_CONTENT)
        .unwrap();
    assert_eq!(
        core.snapshot().pairing,
        Some(PairingStatus::Finished(PairingOutcome::Canceled))
    );
}

fn pause_next_wake(
    storage: Storage,
) -> (Core, Arc<AtomicBool>, mpsc::Receiver<()>, mpsc::Sender<()>) {
    let armed = Arc::new(AtomicBool::new(false));
    let pause = armed.clone();
    let (paused, ready) = mpsc::channel();
    let (release, proceed) = mpsc::channel();
    let proceed = Mutex::new(proceed);
    let core = Core::start(storage, true, move || {
        if pause.swap(false, Ordering::SeqCst) {
            paused.send(()).unwrap();
            proceed
                .lock()
                .unwrap()
                .recv_timeout(Duration::from_secs(5))
                .unwrap();
        }
    })
    .unwrap();
    (core, armed, ready, release)
}

#[test]
fn a_returning_observer_checks_token_expiry_while_the_countdown_is_paused() {
    let directory = tempfile::tempdir().unwrap();
    let (core, armed, ready, release) = pause_next_wake(unclaimed_storage(&directory));
    let peer = Peer::new();
    thread::scope(|scope| {
        let worker = scope.spawn(|| peer.run(&core));
        let expiry = OffsetDateTime::now_utc() + Duration::from_secs(2);
        let session = peer.create_session(
            "first",
            "restricted-first",
            EXPIRY,
            &expiry.format(&Rfc3339).unwrap(),
            false,
        );
        wait_for(&core, PairingStatus::Preparing);
        armed.store(true, Ordering::SeqCst);
        let _events = peer.open("first", "restricted-first", &session);
        ready.recv_timeout(Duration::from_secs(5)).unwrap();
        assert!(core.observe_pairing().unwrap().qr().is_some());
        thread::sleep(Duration::from_millis(2100));
        let observer = core.observe_pairing().unwrap();
        let qr = observer.qr();
        let status = observer.status();
        let snapshot = core.snapshot();
        release.send(()).unwrap();
        assert_eq!(worker.join().unwrap(), PairingOutcome::Expired);
        assert!(qr.is_none());
        assert_eq!(
            status,
            Some(PairingStatus::Finished(PairingOutcome::Expired))
        );
        assert_eq!(snapshot.pairing, status);
    });
}

#[test]
fn a_replacement_invalidates_a_waiting_notification_paused_in_wake() {
    let directory = tempfile::tempdir().unwrap();
    let (core, armed, ready, release) = pause_next_wake(unclaimed_storage(&directory));
    let peer = Peer::new();
    let (notify, notifications) = mpsc::channel();
    thread::scope(|scope| {
        let first = scope.spawn(|| {
            runtime::run(async {
                let _ = core
                    .pair(
                        &peer.service,
                        PairingTarget::NewReceiver,
                        std::future::pending::<()>(),
                        |observer| notify.send(observer).unwrap(),
                    )
                    .await;
            })
        });
        let old = peer.create("old", "restricted-old", EXPIRY);
        wait_for(&core, PairingStatus::Preparing);
        armed.store(true, Ordering::SeqCst);
        let _old = peer.open("old", "restricted-old", &old);
        ready.recv_timeout(Duration::from_secs(5)).unwrap();
        let previous = core.observe_pairing().unwrap();
        assert_eq!(previous.qr().unwrap().1, 300);
        let second = scope.spawn(|| peer.run(&core));
        let expiry = OffsetDateTime::now_utc() + Duration::from_secs(30);
        let mut fresh = peer.create(
            "fresh",
            "restricted-fresh",
            &expiry.format(&Rfc3339).unwrap(),
        );
        let mut current = peer.open("fresh", "restricted-fresh", &fresh);
        wait_for(&core, PairingStatus::Waiting { seconds: 30 });
        assert!(previous.qr().is_none());
        assert_eq!(core.observe_pairing().unwrap().qr().unwrap().1, 30);
        release.send(()).unwrap();
        peer.delete("old", "restricted-old")
            .write_all(NO_CONTENT)
            .unwrap();
        first.join().unwrap();
        fresh["state"] = json!("expired");
        send_state(&mut current, &fresh);
        assert_eq!(second.join().unwrap(), PairingOutcome::Expired);
        assert!(
            notifications.try_recv().is_err(),
            "obsolete QR notification"
        );
    });
}

#[test]
fn a_claim_cannot_finish_after_expiry() {
    let directory = tempfile::tempdir().unwrap();
    let core = start(&directory);
    let peer = Peer::new();
    let expiry = OffsetDateTime::now_utc() + Duration::from_secs(2);
    let ClaimFixture {
        claim,
        events: _events,
        ..
    } = peer.claim(&core, &expiry.format(&Rfc3339).unwrap());
    runtime::run(async {
        assert_eq!(
            claim
                .confirm(std::future::pending::<()>(), |_| {})
                .await
                .err(),
            Some(PairingOutcome::Expired)
        );
    });
    assert_eq!(
        core.snapshot().pairing,
        Some(PairingStatus::Finished(PairingOutcome::Expired))
    );
}
