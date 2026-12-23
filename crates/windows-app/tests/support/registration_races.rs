use std::{
    fs,
    io::BufReader,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
        mpsc,
    },
    time::Duration,
};

use receiver_core::{Command, Core, PairingStatus};
use serde_json::json;
use tokio_tungstenite::tungstenite::Message;
use windows_app::service::{
    DeliveryStatus, PairingOperation, PairingOutcome, PairingProgress, PairingStart,
};

use super::{dpapi, fixture::*, support::wait_for};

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

fn wait_for_cancellation(operation: &PairingOperation) {
    wait_for(
        || {
            matches!(
                operation.current(),
                PairingProgress::Finished(PairingOutcome::Canceled)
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
    wait_for_cancellation(&operation);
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
    wait_for_cancellation(&operation);
    assert_ne!(operation.delivery_status(), DeliveryStatus::Connecting);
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
