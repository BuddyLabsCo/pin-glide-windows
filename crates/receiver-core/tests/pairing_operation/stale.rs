use std::{
    fs,
    io::BufReader,
    net::TcpListener,
    sync::mpsc,
    time::{Duration, Instant},
};

use native_tls::TlsAcceptor;
use serde_json::{Value, json};
use tempfile::tempdir;

use crate::{
    Core, DeliveryStatus, PairingOperation, PairingProgress, PairingSettings, PairingStart,
    PairingStatus, ReceptionStartup, pairing::PairingOutcome, pairing_fixture::*,
    registration_fixture::fixture_storage, service::Service,
};

#[test]
fn superseded_attempt_cannot_promote_its_authenticated_socket() {
    let directory = tempdir().unwrap();
    let mut core = Core::start(fixture_storage(&directory), true, || {}).unwrap();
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
    let (old, mut old_delivery) = authenticate_fresh(&core, &listener, &peer, &service);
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
    assert_eq!(
        serde_json::from_slice::<Value>(&fs::read(path).unwrap()).unwrap()["receiver_id"],
        "receiver-1"
    );
    core.stop();
    assert_peer_left(&mut resumed_delivery);
}

#[test]
fn startup_observing_live_enrollment_keeps_its_handle_after_promotion() {
    let directory = tempdir().unwrap();
    let mut core = Core::start(fixture_storage(&directory), true, || {}).unwrap();
    let (at_upgrade, upgrading) = mpsc::channel();
    let (promote, promoting) = mpsc::channel();
    let promoting = std::sync::Mutex::new(promoting);
    core.before_pairing_promotion_for_test(move || {
        at_upgrade.send(()).unwrap();
        promoting
            .lock()
            .unwrap()
            .recv_timeout(Duration::from_secs(5))
            .unwrap();
    });
    let (at_admission, admitted) = mpsc::channel();
    let (return_startup, returning) = mpsc::channel();
    let returning = std::sync::Mutex::new(returning);
    core.after_startup_attach = Some(Box::new(move || {
        at_admission.send(()).unwrap();
        returning
            .lock()
            .unwrap()
            .recv_timeout(Duration::from_secs(5))
            .unwrap();
    }));
    let (listener, service) = listen();
    let tls = acceptor();
    let (enrollment, mut socket) = authenticate_fresh(&core, &listener, &tls, &service);
    upgrading.recv_timeout(Duration::from_secs(5)).unwrap();

    std::thread::scope(|scope| {
        let startup = scope.spawn(|| {
            core.start_receiver(Some(service.clone()), settings())
                .unwrap()
        });
        admitted.recv_timeout(Duration::from_secs(5)).unwrap();
        promote.send(()).unwrap();
        write_response(
            &mut accept_pairing_snapshot(&tls, &listener, RECEIVER_TOKEN),
            "200 OK",
            &json!({"items":[{"pairingId":"pairing-1","senderId":"sender-1"}]}),
        );
        wait_for(
            || core.snapshot().delivery == DeliveryStatus::Ready,
            "enrollment promoted while startup was returning",
        );
        assert!(
            !core
                .registration()
                .path()
                .with_extension("pending.json")
                .exists()
        );
        let add_sender = core
            .start_pairing(Some(service.clone()), PairingStart::AddSender, settings())
            .unwrap();

        return_startup.send(()).unwrap();
        let (decision, attached) = startup.join().unwrap();
        assert_eq!(
            decision,
            ReceptionStartup::PendingEnrollment {
                recovering_receiver: false
            }
        );
        assert_eq!(attached.unwrap().progress(), enrollment.progress());
        assert!(matches!(
            enrollment.progress(),
            PairingProgress::Completed { .. }
        ));
        assert_eq!(add_sender.progress(), PairingProgress::Preparing);
        assert_eq!(core.snapshot().pairing, Some(PairingStatus::Preparing));
    });
    core.stop();
    assert_peer_left(&mut socket);
}

#[test]
fn retry_after_promotion_launch_failure_starts_registered_reception() {
    let directory = tempdir().unwrap();
    let core = Core::start(fixture_storage(&directory), true, || {}).unwrap();
    core.reception
        .fail_next_launch
        .store(true, std::sync::atomic::Ordering::Relaxed);
    let (listener, service) = listen();
    let tls = acceptor();
    let (pairing, mut first) = authenticate_fresh(&core, &listener, &tls, &service);
    assert_peer_left(&mut first);
    wait_for(
        || pairing.progress() == PairingProgress::Finished(PairingOutcome::EnrollmentUnavailable),
        "launch failure was reported after promotion",
    );
    let path = core.registration().path();
    let committed = fs::read(path).unwrap();
    assert!(!path.with_extension("pending.json").exists());

    let retry = core
        .refresh_pairing(&pairing, Some(service), settings())
        .unwrap();
    assert!(retry.is_none());
    let request = respond_before_delivery(
        &tls,
        &listener,
        &json!({"items":[{"pairingId":"pairing-1","senderId":"sender-1"}]}),
    );
    let mut delivery = accept_delivery(request);
    wait_for(
        || core.snapshot().delivery == DeliveryStatus::Ready,
        "committed registration resumed reception",
    );
    assert_eq!(fs::read(path).unwrap(), committed);
    assert_eq!(
        listener.accept().unwrap_err().kind(),
        std::io::ErrorKind::WouldBlock
    );
    core.stop();
    assert_peer_left(&mut delivery);
}

fn authenticate_fresh(
    core: &Core,
    listener: &TcpListener,
    peer: &TlsAcceptor,
    service: &Service,
) -> (PairingOperation, Socket) {
    let old = core
        .start_pairing(Some(service.clone()), PairingStart::Fresh, settings())
        .unwrap();
    let waiting = snapshot("session-1", "awaiting_authorization", 30);
    accept_creation(accept(peer, listener), &waiting);
    let mut events = accept_events(accept(peer, listener), "session-1");
    send_state(&mut events, &waiting);
    wait_for(|| old.qr().is_some(), "old QR");
    let qr = decode_qr(&old.qr().unwrap().0);
    let claim = claim(waiting);
    send_state(&mut events, &claim);
    sender_handshake(&mut events, &qr);
    let mut report = accept_completion(accept(peer, listener), "session-1");
    credential_ready(&mut events, report.get_mut(), claim);
    let mut redemption = BufReader::new(accept(peer, listener));
    assert_redeem(&mut redemption, "session-1", 0);
    write_response(
        redemption.get_mut(),
        "200 OK",
        &json!({
            "receiverId":"receiver-1", "receiverToken": RECEIVER_TOKEN
        }),
    );
    (old, accept_delivery(accept(peer, listener)))
}

fn settings() -> PairingSettings {
    PairingSettings {
        connectivity: Default::default(),
        unlocked_epoch: || None,
        test_code: || None,
    }
}

fn wait_for(mut ready: impl FnMut() -> bool, message: &str) {
    let deadline = Instant::now() + Duration::from_secs(5);
    while !ready() {
        assert!(Instant::now() < deadline, "{message}");
        std::thread::sleep(Duration::from_millis(5));
    }
}
