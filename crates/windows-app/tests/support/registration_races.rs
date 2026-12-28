use std::{
    fs,
    io::{BufReader, ErrorKind},
    os::windows::fs::OpenOptionsExt,
    sync::{
        Arc, Mutex, OnceLock, Weak,
        atomic::{AtomicBool, Ordering},
        mpsc,
    },
    time::{Duration, SystemTime},
};

use receiver_core::{Command, Core, Event, PairingStatus, registration::ReceiverStartup};
use serde_json::json;
use tokio_tungstenite::tungstenite::Message;
use windows_app::service::{
    DeliveryStatus, PairingOperation, PairingOutcome, PairingProgress, PairingStart,
};

use super::{dpapi, fixture::*, support::wait_for};

#[path = "../../../../.core/crates/receiver-core/tests/support/storage.rs"]
pub(super) mod test_storage;

fn previous_registration() -> String {
    json!({
        "version":4, "receiver_id":"previous",
        "protected_receiver_token":dpapi::protect(b"previous-r"),
        "active_pairings":{"previous-pairing":{
            "sender_id":"previous-sender","name":"Previous","protected_key":dpapi::protect(&[7;32])
        }}
    })
    .to_string()
}

pub(super) fn block_reads(path: &std::path::Path) -> fs::File {
    fs::OpenOptions::new()
        .write(true)
        .share_mode(0)
        .open(path)
        .unwrap()
}

#[test]
fn automatic_resume_preserves_pending_enrollment_when_its_next_read_fails() {
    let directory = tempfile::tempdir().unwrap();
    let storage = test_storage::storage(&directory);
    let protect = |bytes: &[u8]| storage.protect(bytes).unwrap();
    let path = directory.path().join("registration.json");
    let prior = json!({
        "version": 4, "receiver_id": "previous",
        "protected_receiver_token": protect(b"previous-r"), "active_pairings": {}
    })
    .to_string();
    fs::write(&path, &prior).unwrap();
    let (listener, service) = listen();
    listener.set_nonblocking(true).unwrap();
    let staged = json!({
        "version": 4, "active_pairings": {},
        "provisional_pairing": {
            "session_id": "resume", "receiver_id": "receiver-1",
            "pairing_id": "pairing-1", "sender_id": "sender-1", "protected_key": protect(&[8; 32])
        },
        "enrollment": {
            "origin": service.origin(), "session_id": "resume", "receiver_id": "receiver-1",
            "operation_id": "original-operation", "expires_at": SystemTime::now() + Duration::from_secs(60),
            "phase": {"Attempt0": protect(TOKEN.as_bytes())}
        }
    })
    .to_string();
    let pending = path.with_extension("pending.json");
    fs::write(&pending, &staged).unwrap();
    let running = Arc::new(OnceLock::<Weak<Core>>::new());
    let lock_next_save = Arc::new(AtomicBool::new(false));
    let locked_pending = Arc::new(Mutex::new(None));
    let core = Arc::new(
        Core::start(storage, true, {
            let running = running.clone();
            let lock_next_save = lock_next_save.clone();
            let locked_pending = locked_pending.clone();
            let pending = pending.clone();
            move || {
                let Some(core) = running.get().and_then(Weak::upgrade) else {
                    return;
                };
                while let Some(event) = core.next_event() {
                    // The worker publishes Checking before its pre-redemption save.
                    if matches!(event, Event::Refresh)
                        && core.snapshot().pairing == Some(PairingStatus::Registering)
                        && lock_next_save.swap(false, Ordering::SeqCst)
                    {
                        *locked_pending.lock().unwrap() = Some(block_reads(&pending));
                    }
                }
            }
        })
        .unwrap(),
    );
    assert!(running.set(Arc::downgrade(&core)).is_ok());
    while core.next_event().is_some() {}
    assert!(matches!(
        core.registration().startup(),
        ReceiverStartup::PendingEnrollment {
            recovering_receiver: false
        }
    ));

    let resume = || {
        let service = service.clone();
        PairingOperation::start_on(
            &core,
            || Some(0),
            move || Some(service),
            PairingStart::ResumePending,
        )
    };
    let no_connection = || {
        assert!(
            matches!(listener.accept(), Err(error) if error.kind() == ErrorKind::WouldBlock),
            "automatic resume contacted the Service without reading a pending enrollment"
        );
    };
    let assert_retryable = || {
        let failed = resume();
        wait_for(
            || {
                no_connection();
                matches!(
                    failed.current(),
                    PairingProgress::Finished(PairingOutcome::EnrollmentUnavailable)
                )
            },
            "the unavailable pending enrollment did not report a retryable result",
        );
        failed.shutdown();
        no_connection();
    };
    for locked in [&path, &pending] {
        let blocked = block_reads(locked);
        assert!(matches!(
            core.registration().startup(),
            ReceiverStartup::Unavailable
        ));
        assert_retryable();
        drop(blocked);
        assert_eq!(fs::read(&path).unwrap(), prior.as_bytes());
        assert_eq!(fs::read(&pending).unwrap(), staged.as_bytes());
    }

    let parked = pending.with_extension("parked");
    assert!(matches!(
        core.registration().startup(),
        ReceiverStartup::PendingEnrollment { .. }
    ));
    fs::rename(&pending, &parked).unwrap();
    assert_retryable();
    assert!(!pending.exists());
    assert_eq!(fs::read(&path).unwrap(), prior.as_bytes());
    fs::rename(&parked, &pending).unwrap();

    lock_next_save.store(true, Ordering::SeqCst);
    assert_retryable();
    drop(
        locked_pending
            .lock()
            .unwrap()
            .take()
            .expect("pre-redemption lock was not acquired"),
    );
    assert_eq!(fs::read(&path).unwrap(), prior.as_bytes());
    assert_eq!(fs::read(&pending).unwrap(), staged.as_bytes());

    let retry = resume();
    let tls = acceptor();
    let mut redemption = BufReader::new(accept(&tls, &listener));
    assert_eq!(
        assert_redeem(&mut redemption, "resume", 1),
        "original-operation"
    );
    write_response(
        redemption.get_mut(),
        "200 OK",
        &json!({
            "receiverId": "receiver-1", "receiverToken": RECEIVER_TOKEN
        }),
    );
    let mut delivery = accept_delivery(accept(&tls, &listener));
    wait_for(
        || retry.delivery_status() == DeliveryStatus::Ready,
        "the original pending enrollment did not complete after restoring reads",
    );
    assert!(!pending.exists());
    retry.shutdown();
    assert_peer_left(&mut delivery);
}

#[test]
fn registered_startup_retries_the_saved_receiver_after_a_read_is_denied() {
    use receiver_core::{
        ReceptionStartup,
        service::delivery::{Connectivity, ConnectivitySource},
    };

    let directory = tempfile::tempdir().unwrap();
    let storage = test_storage::storage(&directory);
    let core = Arc::new(Core::start(storage.clone(), true, || {}).unwrap());
    let path = core.registration().path();
    let saved = json!({
        "version": 4, "receiver_id": "receiver-1", "active_pairings": {
            "pairing-1": {"sender_id": "sender-1", "protected_key": storage.protect(&[8; 32]).unwrap(), "name": "Phone"}
        },
        "protected_receiver_token": storage.protect(RECEIVER_TOKEN.as_bytes()).unwrap()
    }).to_string();
    fs::write(path, &saved).unwrap();
    let (listener, service) = listen();
    listener.set_nonblocking(true).unwrap();
    let power = ConnectivitySource::new(Connectivity {
        suspended: true,
        ..Default::default()
    });
    assert_eq!(
        core.start_reception(Some(service), &power, Arc::new(|| Some(0)), || None)
            .unwrap(),
        ReceptionStartup::Registered
    );
    let tls = acceptor();
    let mut snapshot = accept_pairing_snapshot(&tls, &listener, RECEIVER_TOKEN);
    write_response(&mut snapshot, "503 Service Unavailable", &json!({}));
    drop(snapshot);
    let blocked = block_reads(path);
    power.set_suspended(false);
    wait_for(
        || core.snapshot().delivery == DeliveryStatus::Disconnected,
        "the saved Receiver did not wait for readable registration",
    );
    assert!(matches!(listener.accept(), Err(error) if error.kind() == ErrorKind::WouldBlock));
    drop(blocked);

    let mut delivery = accept_delivery(accept(&acceptor(), &listener));
    wait_for(
        || core.snapshot().delivery == DeliveryStatus::Ready,
        "the saved Receiver did not reconnect after reading became possible",
    );
    assert_eq!(fs::read(path).unwrap(), saved.as_bytes());
    core.stop();
    assert_peer_left(&mut delivery);
}

fn wait_for_terminal(operation: &PairingOperation, outcome: PairingOutcome) {
    wait_for(
        || {
            matches!(
                operation.current(),
                PairingProgress::Finished(actual) if actual == outcome
            )
        },
        "registration did not observe cancellation",
    );
}

#[test]
fn cancellation_during_redemption_preserves_the_previous_receiver() {
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("registration.json");
    let previous = previous_registration();
    fs::write(&path, &previous).unwrap();
    let core = Arc::new(
        Core::start(
            windows_app::platform_storage(directory.path().into()),
            true,
            || {},
        )
        .unwrap(),
    );
    let (listener, service) = listen();
    let tls = acceptor();
    let connect = || accept(&tls, &listener);
    let operation = PairingOperation::start_on(
        &core,
        || Some(0),
        move || Some(service),
        PairingStart::Fresh,
    );
    let waiting = snapshot("fresh", "awaiting_authorization", 30);
    accept_creation(connect(), &waiting);
    let mut events = accept_events(connect(), "fresh");
    send_state(&mut events, &waiting);
    wait_for(
        || matches!(operation.current(), PairingProgress::Waiting { .. }),
        "missing QR",
    );
    let PairingProgress::Waiting { code, .. } = operation.current() else {
        panic!("lost QR")
    };
    let claimed = claim(waiting);
    send_state(&mut events, &claimed);
    sender_handshake(&mut events, &decode_qr(&code));
    let mut complete = accept_completion(connect(), "fresh");
    credential_ready(&mut events, complete.get_mut(), claimed);
    let mut redeem = BufReader::new(connect());
    assert_redeem(&mut redeem, "fresh", 0);
    core.commands.submit(Command::CancelPairing).unwrap();
    wait_for_terminal(&operation, PairingOutcome::Canceled);
    assert_eq!(
        core.snapshot().pairing,
        Some(PairingStatus::Finished(PairingOutcome::Canceled))
    );
    assert_eq!(fs::read_to_string(&path).unwrap(), previous);
    assert!(!path.with_extension("pending.json").exists());
    operation.shutdown();
}

fn resume(core: &Arc<Core>, path: &std::path::Path) -> (PairingOperation, Connection) {
    let (listener, service) = listen();
    let tls = acceptor();
    let staged = json!({
        "version":4, "active_pairings":{},
        "provisional_pairing":{
            "session_id":"resume", "receiver_id":"receiver-1", "pairing_id":"pairing-1",
            "sender_id":"sender-1", "protected_key":dpapi::protect(&[8;32])
        },
        "enrollment":{
            "origin":service.origin(),"session_id":"resume","receiver_id":"receiver-1",
            "operation_id":"resume","expires_at":{"secs_since_epoch":1,"nanos_since_epoch":0},
            "phase":{"Issued":dpapi::protect(RECEIVER_TOKEN.as_bytes())}
        }
    });
    fs::write(path.with_extension("pending.json"), staged.to_string()).unwrap();
    let operation = PairingOperation::start_on(
        core,
        || Some(0),
        move || Some(service),
        PairingStart::ResumePending,
    );
    (operation, accept(&tls, &listener))
}

fn interrupt_resume(supersede: bool) {
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("registration.json");
    let previous = previous_registration();
    fs::write(&path, &previous).unwrap();
    let core = Arc::new(
        Core::start(
            windows_app::platform_storage(directory.path().into()),
            true,
            || {},
        )
        .unwrap(),
    );
    let (operation, connection) = resume(&core, &path);
    let pending = path.with_extension("pending.json");
    let saved = fs::read(&pending).unwrap();
    let mut upgrade = BufReader::new(connection);
    assert_eq!(
        read_request_parts(&mut upgrade).0,
        "GET /v2/receiver/events HTTP/1.1\r\n"
    );
    let replacement = if supersede {
        Some(core.resume_registration().unwrap())
    } else {
        core.commands.submit(Command::CancelPairing).unwrap();
        None
    };
    wait_for_terminal(
        &operation,
        if supersede {
            PairingOutcome::Superseded
        } else {
            PairingOutcome::Canceled
        },
    );
    use std::io::Read;
    let mut byte = [0];
    match upgrade.read(&mut byte) {
        Ok(0) => {}
        Err(error)
            if matches!(
                error.kind(),
                ErrorKind::ConnectionReset
                    | ErrorKind::UnexpectedEof
                    | ErrorKind::ConnectionAborted
            ) => {}
        result => panic!("old upgrade stayed open: {result:?}"),
    }
    assert_eq!(core.snapshot().delivery, DeliveryStatus::Unregistered);
    if supersede {
        assert!(fs::read(&pending).unwrap() == saved);
    } else {
        assert!(!pending.exists());
    }
    assert_eq!(fs::read_to_string(&path).unwrap(), previous);
    assert_eq!(
        core.snapshot().pairing,
        Some(if replacement.is_some() {
            PairingStatus::Registering
        } else {
            PairingStatus::Finished(PairingOutcome::Canceled)
        })
    );
    operation.shutdown();
}

#[test]
fn cancellation_interrupts_a_resumed_delivery_upgrade() {
    interrupt_resume(false);
}

#[test]
fn supersession_interrupts_a_resumed_delivery_upgrade() {
    interrupt_resume(true);
}

#[test]
fn a_committed_receiver_starts_reception_even_if_a_new_attempt_starts_during_wake() {
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("registration.json");
    fs::write(&path, previous_registration()).unwrap();
    let armed = Arc::new(AtomicBool::new(false));
    let pause = armed.clone();
    let (entered, ready) = mpsc::channel();
    let (release, proceed) = mpsc::channel();
    let proceed = Mutex::new(proceed);
    let core = Arc::new(
        Core::start(
            windows_app::platform_storage(directory.path().into()),
            true,
            move || {
                if pause.swap(false, Ordering::SeqCst) {
                    entered.send(()).unwrap();
                    proceed
                        .lock()
                        .unwrap()
                        .recv_timeout(Duration::from_secs(5))
                        .unwrap();
                }
            },
        )
        .unwrap(),
    );
    let (operation, connection) = resume(&core, &path);
    while core.next_event().is_some() {}
    armed.store(true, Ordering::SeqCst);
    let mut socket = accept_delivery(connection);
    ready.recv_timeout(Duration::from_secs(5)).unwrap();
    let stored: serde_json::Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
    assert_eq!(stored["receiver_id"], "receiver-1");
    let _replacement = core.resume_registration().unwrap();
    release.send(()).unwrap();
    socket.send(Message::Ping(vec![42].into())).unwrap();
    assert_eq!(socket.read().unwrap(), Message::Pong(vec![42].into()));
    assert!(matches!(
        operation.current(),
        PairingProgress::Completed { .. }
    ));
    wait_for(
        || operation.delivery_status() == DeliveryStatus::Ready,
        "committed Receiver did not become Ready",
    );
    assert_eq!(core.snapshot().pairing, Some(PairingStatus::Registering));
    operation.shutdown();
}
