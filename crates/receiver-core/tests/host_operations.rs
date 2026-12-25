use std::{
    cell::RefCell,
    fs, io,
    path::PathBuf,
    sync::{
        Arc, Mutex, Weak,
        atomic::{AtomicBool, Ordering},
        mpsc,
    },
    thread,
    time::{Duration, Instant},
};

use receiver_core::{
    Core, DeliveryStatus, PairingOutcome, PairingProgress, PairingSettings, PairingStart,
    ReceptionStartup, RegistrationStatus,
};

#[path = "support/pairing_peer.rs"]
mod peer;
#[path = "support/storage.rs"]
mod platform;

const TIMEOUT: Duration = Duration::from_secs(5);

fn settings() -> PairingSettings {
    PairingSettings {
        connectivity: Default::default(),
        unlocked_epoch: || Some(1),
        test_code: || None,
    }
}

#[test]
fn wake_can_restart_without_waiting_on_startup() {
    let directory = tempfile::tempdir().unwrap();
    fs::write(
        directory.path().join("registration.json"),
        r#"{"version":6,"receiver_id":"receiver","active_pairings":{}}"#,
    )
    .unwrap();
    let owner = Arc::new(Mutex::new(Weak::<Core>::new()));
    let host = owner.clone();
    let (observed, startup) = mpsc::channel();
    let armed = AtomicBool::new(false);
    let core = Arc::new(
        Core::start(platform::storage(&directory), true, move || {
            let core = host.lock().unwrap().upgrade();
            if let Some(core) = core
                && !armed.swap(true, Ordering::SeqCst)
            {
                while core.next_event().is_some() {}
                observed
                    .send(core.start_receiver(None, settings()).unwrap().0)
                    .unwrap();
            }
        })
        .unwrap(),
    );
    *owner.lock().unwrap() = Arc::downgrade(&core);
    while core.next_event().is_some() {}

    let runner = core.clone();
    let startup_task = thread::spawn(move || runner.start_receiver(None, settings()).unwrap().0);
    assert_eq!(
        startup.recv_timeout(TIMEOUT).unwrap(),
        ReceptionStartup::Registered
    );
    assert_eq!(startup_task.join().unwrap(), ReceptionStartup::Registered);
    assert_eq!(core.snapshot().delivery, DeliveryStatus::MissingCredential);
}

#[test]
fn enrollment_is_attachable_at_its_first_wake_and_owns_the_main_action() {
    let directory = tempfile::tempdir().unwrap();
    let storage = platform::storage(&directory);
    let path = directory.path().join("registration.json");
    fs::write(
        &path,
        serde_json::json!({
            "version": 6, "receiver_id": "existing", "protected_receiver_token":
                (storage.protect)(b"old-credential").unwrap(),
        })
        .to_string(),
    )
    .unwrap();
    let (at_wake, published) = mpsc::channel();
    let (release, released) = mpsc::channel();
    let gate = Arc::new(Mutex::new(None::<mpsc::Receiver<()>>));
    let pause = gate.clone();
    let core = Arc::new(
        Core::start(storage, true, move || {
            let wait = pause.lock().unwrap().take();
            if let Some(wait) = wait {
                if at_wake.send(()).is_err() {
                    return;
                }
                wait.recv_timeout(TIMEOUT).unwrap();
            }
        })
        .unwrap(),
    );
    while core.next_event().is_some() {}
    *gate.lock().unwrap() = Some(released);
    let (listener, service) = peer::listen();
    let runner = Arc::clone(&core);
    let connection = service.clone();
    let task = thread::spawn(move || {
        runner
            .start_pairing(Some(connection), PairingStart::Fresh, settings())
            .unwrap()
    });
    let tls = peer::acceptor();
    let waiting = peer::snapshot("replace", "awaiting_authorization", 30);
    published.recv_timeout(TIMEOUT).unwrap();
    assert!(!path.with_extension("pending.json").exists());
    let (startup, attached) = core
        .start_receiver(Some(service.clone()), settings())
        .unwrap();
    assert_eq!(
        startup,
        ReceptionStartup::PendingEnrollment {
            recovering_receiver: false
        }
    );
    let action = core.receiver_registration().pairing_action().unwrap();
    assert_eq!(action, PairingStart::PairOrResume);
    assert_eq!(
        core.start_pairing(Some(service.clone()), PairingStart::AddSender, settings())
            .err()
            .unwrap()
            .kind(),
        io::ErrorKind::WouldBlock
    );
    let from_main = core
        .start_pairing(Some(service), action, settings())
        .unwrap();
    release.send(()).unwrap();
    let operation = task.join().unwrap();
    peer::accept_creation(peer::accept(&tls, &listener), &waiting);
    let mut session = peer::accept_events(peer::accept(&tls, &listener), "replace");
    peer::send_state(&mut session, &waiting);
    let deadline = Instant::now() + TIMEOUT;
    let qr = loop {
        if let Some((qr, _)) = operation.qr() {
            break qr;
        }
        assert!(
            Instant::now() < deadline,
            "original attempt did not publish its QR"
        );
        thread::sleep(Duration::from_millis(10));
    };
    assert!(Arc::ptr_eq(&qr, &attached.unwrap().qr().unwrap().0));
    assert!(Arc::ptr_eq(&qr, &from_main.qr().unwrap().0));
    operation.cancel();
    peer::assert_delete(peer::accept(&tls, &listener), "replace");
    peer::assert_peer_left(&mut session);
}

#[test]
fn missing_credential_replacement_distinguishes_bad_data_and_storage_errors() {
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("registration.json");
    fs::write(
        &path,
        r#"{"version":6,"receiver_id":"receiver","active_pairings":{}}"#,
    )
    .unwrap();
    let core = Core::start(platform::storage(&directory), true, || {}).unwrap();
    let registration = core.receiver_registration();
    assert_eq!(
        registration.snapshot().status,
        RegistrationStatus::MissingCredential
    );

    fs::write(&path, b"{").unwrap();
    assert_eq!(
        registration.snapshot().status,
        RegistrationStatus::Malformed
    );
    assert_eq!(registration.pairing_action(), Some(PairingStart::Fresh));

    for file in [
        path.with_extension("pending.json"),
        path.with_extension("cleanup.json"),
    ] {
        fs::write(&file, b"{").unwrap();
        assert_eq!(
            registration.snapshot().status,
            RegistrationStatus::Unavailable
        );
        assert_eq!(
            registration.pairing_action(),
            Some(PairingStart::StartupUnavailable)
        );
        fs::remove_file(file).unwrap();
    }

    fs::write(&path, br#"{"version":99}"#).unwrap();
    assert_eq!(
        registration.snapshot().status,
        RegistrationStatus::Unavailable
    );
    assert_eq!(
        registration.pairing_action(),
        Some(PairingStart::StartupUnavailable)
    );

    fs::remove_file(&path).unwrap();
    fs::create_dir(&path).unwrap();
    assert_eq!(
        registration.snapshot().status,
        RegistrationStatus::Unavailable
    );
    assert_eq!(
        registration.pairing_action(),
        Some(PairingStart::StartupUnavailable)
    );
}

#[test]
fn stopped_sender_handles_cannot_edit_a_reopened_registration() {
    let directory = tempfile::tempdir().unwrap();
    let storage = platform::storage(&directory);
    let path = directory.path().join("registration.json");
    let saved = br#"{"version":6,"receiver_id":"receiver","active_pairings":{"pair":{"sender_id":"sender","protected_key":[],"name":"Old"}}}"#;
    fs::write(&path, saved).unwrap();
    let core = Core::start(storage.clone(), false, || {}).unwrap();
    let old = core.receiver_registration();
    core.stop();
    let next = Core::start(storage, false, || {}).unwrap();
    let name: Vec<_> = "New".encode_utf16().collect();
    assert!(old.rename_sender("pair", &name).is_err());
    assert_eq!(
        old.delete_unreadable_pairing("pair").unwrap_err().kind(),
        io::ErrorKind::BrokenPipe
    );
    assert_eq!(fs::read(&path).unwrap(), saved);
    assert_eq!(
        next.receiver_registration()
            .rename_sender("pair", &name)
            .unwrap(),
        "New"
    );
}

#[test]
fn retry_uses_current_startup_admission_and_rejects_a_superseded_view() {
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("registration.json");
    fs::write(&path, br#"{"version":99}"#).unwrap();
    let core = Core::start(platform::storage(&directory), true, || {}).unwrap();
    let (startup, unavailable) = core.start_receiver(None, settings()).unwrap();
    assert_eq!(startup, ReceptionStartup::Unavailable);
    let unavailable = unavailable.unwrap();
    let failure = PairingProgress::Finished(PairingOutcome::EnrollmentUnavailable);
    wait_for_failure(&unavailable, &failure);

    let retry = core
        .refresh_pairing(&unavailable, None, settings())
        .unwrap()
        .unwrap();
    wait_for_failure(&retry, &failure);
    assert_eq!(
        core.snapshot().delivery,
        DeliveryStatus::RegistrationUnavailable
    );

    fs::write(
        &path,
        br#"{"version":6,"receiver_id":"receiver","active_pairings":{}}"#,
    )
    .unwrap();
    assert_eq!(
        core.refresh_pairing(&unavailable, None, settings())
            .err()
            .unwrap()
            .kind(),
        io::ErrorKind::BrokenPipe
    );
    assert!(
        core.refresh_pairing(&retry, None, settings())
            .unwrap()
            .is_none()
    );
    assert_eq!(core.snapshot().delivery, DeliveryStatus::MissingCredential);
}

thread_local! {
    static DAMAGE_ON_UNPROTECT: RefCell<Option<PathBuf>> = const { RefCell::new(None) };
}

#[test]
fn retry_reports_unavailable_storage_that_changes_during_credential_recovery() {
    let directory = tempfile::tempdir().unwrap();
    let mut storage = platform::storage(&directory);
    storage.unprotect = |protected| {
        let opened =
            zeroize::Zeroizing::new(protected.iter().map(|byte| !byte).collect::<Vec<_>>());
        DAMAGE_ON_UNPROTECT.with(|damage| {
            if let Some(path) = damage.borrow_mut().take() {
                assert_eq!(opened.as_slice(), peer::RECEIVER_TOKEN.as_bytes());
                fs::write(path, b"{").unwrap();
            }
        });
        Ok(opened)
    };
    let path = directory.path().join("registration.json");
    fs::write(&path, br#"{"version":99}"#).unwrap();
    let saved = serde_json::json!({
        "version":6,"receiver_id":"receiver-1",
        "protected_receiver_token":(storage.protect)(peer::RECEIVER_TOKEN.as_bytes()).unwrap(),
        "active_pairings":{"pairing-1":{
            "sender_id":"sender-1","name":"Saved","protected_key":(storage.protect)(&[7; 32]).unwrap()
        }}
    }).to_string();
    let core = Core::start(storage, true, || {}).unwrap();
    let (_, operation) = core.start_receiver(None, settings()).unwrap();
    let operation = operation.unwrap();
    wait_for_failure(
        &operation,
        &PairingProgress::Finished(PairingOutcome::EnrollmentUnavailable),
    );

    fs::write(&path, &saved).unwrap();
    let (listener, service) = peer::listen();
    DAMAGE_ON_UNPROTECT.with(|damage| damage.replace(Some(path.clone())));
    let retry = core
        .refresh_pairing(&operation, Some(service.clone()), settings())
        .unwrap()
        .expect("failed admission must return a retry operation");
    wait_for_failure(
        &retry,
        &PairingProgress::Finished(PairingOutcome::EnrollmentUnavailable),
    );
    assert_eq!(fs::read(&path).unwrap(), b"{");
    assert_eq!(
        core.snapshot().delivery,
        DeliveryStatus::RegistrationUnavailable
    );
    listener.set_nonblocking(true).unwrap();
    assert!(matches!(listener.accept(), Err(error) if error.kind() == io::ErrorKind::WouldBlock));

    fs::write(path, saved).unwrap();
    assert!(
        core.refresh_pairing(&retry, Some(service), settings())
            .unwrap()
            .is_none()
    );
    let tls = peer::acceptor();
    let items = serde_json::json!({"items":[{"pairingId":"pairing-1","senderId":"sender-1"}]});
    let upgrade = peer::respond_before_delivery(&tls, &listener, &items);
    let mut socket = peer::accept_delivery(upgrade);
    peer::write_response(
        &mut peer::accept_pairing_snapshot(&tls, &listener, peer::RECEIVER_TOKEN),
        "200 OK",
        &items,
    );
    let deadline = Instant::now() + TIMEOUT;
    while core.snapshot().delivery != DeliveryStatus::Ready {
        assert!(
            Instant::now() < deadline,
            "the admitted Receiver never became ready"
        );
        thread::sleep(Duration::from_millis(10));
    }
    core.stop();
    peer::assert_peer_left(&mut socket);
}

fn wait_for_failure(operation: &receiver_core::PairingOperation, expected: &PairingProgress) {
    let deadline = Instant::now() + TIMEOUT;
    while operation.progress() != *expected {
        assert!(
            Instant::now() < deadline,
            "retry did not reach its terminal state"
        );
        thread::sleep(Duration::from_millis(10));
    }
}
