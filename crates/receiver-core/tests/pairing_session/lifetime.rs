use super::*;
use std::sync::{
    Mutex,
    atomic::{AtomicBool, Ordering},
};

#[test]
fn a_late_claim_completion_cannot_replace_the_refreshed_qr() {
    let directory = tempfile::tempdir().unwrap();
    let core = start(&directory);
    let peer = Peer::new();
    thread::scope(|scope| {
        let (claim, _old, _) = peer.claim(&core, EXPIRY);
        assert!(core.observe_pairing().unwrap().qr().is_none());

        let second = scope.spawn(|| peer.run(&core));
        let mut fresh = peer.create("fresh", "restricted-fresh", EXPIRY);
        let mut current = peer.open("fresh", "restricted-fresh", &fresh);
        wait_for(&core, PairingStatus::Waiting { seconds: 300 });
        let code = core.observe_pairing().unwrap().qr().unwrap().0;
        core.run(async {
            assert_eq!(claim.interrupted().await, PairingOutcome::Canceled);
        });
        let (_, outcome) =
            claim.finish(PairingOutcome::KeyConfirmed(SessionState::CredentialReady));
        assert_eq!(outcome, PairingOutcome::Canceled);
        assert!(Arc::ptr_eq(
            &code,
            &core.observe_pairing().unwrap().qr().unwrap().0
        ));
        fresh["state"] = json!("expired");
        send_state(&mut current, &fresh);
        assert_eq!(second.join().unwrap(), PairingOutcome::Expired);
    });
}

#[test]
fn abandoning_the_waiting_future_or_claim_clears_the_active_attempt() {
    let directory = tempfile::tempdir().unwrap();
    let core = start(&directory);
    let peer = Peer::new();
    thread::scope(|scope| {
        let (stop, abandon) = tokio::sync::oneshot::channel::<()>();
        let worker = scope.spawn(|| {
            core.run(async {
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
    let (claim, _events, _) = peer.claim(&core, EXPIRY);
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
    directory: &tempfile::TempDir,
) -> (Core, Arc<AtomicBool>, mpsc::Receiver<()>, mpsc::Sender<()>) {
    let armed = Arc::new(AtomicBool::new(false));
    let pause = armed.clone();
    let (paused, ready) = mpsc::channel();
    let (release, proceed) = mpsc::channel();
    let proceed = Mutex::new(proceed);
    let core = start_with_wake(directory, move || {
        if pause.swap(false, Ordering::SeqCst) {
            paused.send(()).unwrap();
            proceed
                .lock()
                .unwrap()
                .recv_timeout(Duration::from_secs(5))
                .unwrap();
        }
    });
    (core, armed, ready, release)
}

#[test]
fn a_returning_observer_checks_token_expiry_while_the_countdown_is_paused() {
    let directory = tempfile::tempdir().unwrap();
    let (core, armed, ready, release) = pause_next_wake(&directory);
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
    let (core, armed, ready, release) = pause_next_wake(&directory);
    let peer = Peer::new();
    let (notify, notifications) = mpsc::channel();
    thread::scope(|scope| {
        let first = scope.spawn(|| {
            core.run(async {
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
fn a_claim_cannot_finish_with_the_wrong_milestone_or_after_expiry() {
    let directory = tempfile::tempdir().unwrap();
    let core = start(&directory);
    let peer = Peer::new();
    let (claim, _events, _) = peer.claim(&core, EXPIRY);
    let (_, outcome) = claim.finish(PairingOutcome::KeyConfirmed(SessionState::Completed));
    assert_eq!(outcome, PairingOutcome::Failed);
    assert_eq!(
        core.snapshot().pairing,
        Some(PairingStatus::Finished(outcome))
    );

    let expiry = OffsetDateTime::now_utc() + Duration::from_secs(2);
    let (claim, _events, _) = peer.claim(&core, &expiry.format(&Rfc3339).unwrap());
    core.run(async {
        assert_eq!(claim.interrupted().await, PairingOutcome::Expired);
    });
    let (_, outcome) = claim.finish(PairingOutcome::KeyConfirmed(SessionState::CredentialReady));
    assert_eq!(outcome, PairingOutcome::Expired);
    assert_eq!(
        core.snapshot().pairing,
        Some(PairingStatus::Finished(outcome))
    );
}
