use std::{
    fs,
    io::{BufReader, Write},
    net::{TcpListener, TcpStream},
    sync::{Arc, Mutex, mpsc},
    thread,
    time::{Duration, UNIX_EPOCH},
};

use aes_gcm::{Aes256Gcm, KeyInit, Nonce, aead::Aead};
use base64::{Engine, engine::general_purpose::STANDARD};
use native_tls::{TlsAcceptor, TlsStream};
use receiver_core::{
    Command, Core, DeliveryStatus, Event,
    delivery::Inbox,
    service::{
        Service, SubscriptionError,
        delivery::{
            ConnectionLoop, Connectivity, ConnectivitySource, DeliveryHost, DeliveryQueue,
            DeliveryWorker, OriginalTarget,
        },
    },
};
use serde_json::json;
use tokio::time::timeout;
use tokio_tungstenite::tungstenite::{Message, WebSocket, protocol::frame::coding::CloseCode};

#[path = "support/delivery_sender.rs"]
mod delivery_sender;
#[path = "delivery_connection/lifecycle.rs"]
mod lifecycle;
#[path = "support/storage.rs"]
mod platform;
#[path = "delivery_connection/readiness.rs"]
mod readiness;
#[path = "delivery_connection/reconciliation.rs"]
mod reconciliation;
#[path = "delivery_connection/reconnect.rs"]
mod reconnect;
#[path = "support/socket.rs"]
mod socket;
#[path = "support/tls.rs"]
mod tls;

const FIXTURE_TOKEN: &str = "fixture-receiver-r";

fn accept_delivery(listener: &TcpListener, tls: &TlsAcceptor) -> WebSocket<TlsStream<TcpStream>> {
    socket::accept_socket(
        tls.accept(tls::accept_loopback(listener)).unwrap(),
        "/v2/receiver/events",
        FIXTURE_TOKEN,
    )
}

fn registered_core() -> (tempfile::TempDir, Core) {
    let directory = tempfile::tempdir().unwrap();
    let storage = platform::storage(&directory);
    fs::write(
        directory.path().join("registration.json"),
        json!({
            "version": 4,
            "receiver_id": "fixture-receiver",
            "protected_receiver_token": (storage.protect)(FIXTURE_TOKEN.as_bytes()).unwrap(),
            "active_pairings": {
                "fixture-pairing": {"sender_id": "fixture-sender", "name": "Fixture", "protected_key": (storage.protect)(&[7; 32]).unwrap()}
            },
        })
        .to_string(),
    )
    .unwrap();
    let core = Core::start(storage, true, || {}).unwrap();
    (directory, core)
}

fn two_senders(core: &Core) {
    let path = core.registration().path();
    let mut saved: serde_json::Value = serde_json::from_slice(&fs::read(path).unwrap()).unwrap();
    saved["active_pairings"]["removed-pairing"] = json!({
        "sender_id": "removed-sender", "name": "Old Phone", "protected_key": (core.storage().protect)(&[8; 32]).unwrap()
    });
    fs::write(path, saved.to_string()).unwrap();
}

fn pairings(core: &Core) -> Vec<String> {
    core.registration()
        .snapshot()
        .unwrap()
        .pairings
        .into_iter()
        .map(|entry| entry.pairing_id)
        .collect()
}

#[tokio::test]
async fn connection_loop_stops_when_its_platform_state_source_closes() {
    for suspended in [false, true] {
        let sender = ConnectivitySource::new(Connectivity {
            suspended,
            ..Connectivity::default()
        });
        let state = sender.subscribe();
        drop(sender);
        let mut connection = ConnectionLoop::new(state);
        let result = timeout(
            Duration::from_secs(1),
            connection.open(
                false,
                || async { panic!("connect must stop once the platform state source is closed") },
                |_| {},
            ),
        )
        .await
        .unwrap();
        assert!(matches!(result, Err(SubscriptionError::Transport)));
    }
}

#[tokio::test(start_paused = true)]
async fn network_improvement_does_not_connect_while_suspended() {
    let source = ConnectivitySource::new(Connectivity {
        suspended: true,
        ..Connectivity::default()
    });
    let mut connection = ConnectionLoop::new(source.subscribe());
    let observed = std::cell::Cell::new(None);
    let pending = connection.open(
        false,
        || async { panic!("a suspended connection must not attempt an upgrade") },
        |status| observed.set(Some(status)),
    );
    tokio::pin!(pending);

    assert!(
        timeout(Duration::from_secs(60), &mut pending)
            .await
            .is_err()
    );
    assert_eq!(observed.get(), Some(DeliveryStatus::Suspended));
    source.improved();
    assert!(
        timeout(Duration::from_secs(60), &mut pending)
            .await
            .is_err()
    );
    assert_eq!(observed.get(), Some(DeliveryStatus::Suspended));

    drop(source);
    let result = timeout(Duration::from_secs(1), &mut pending).await.unwrap();
    assert!(matches!(result, Err(SubscriptionError::Transport)));
}

#[test]
fn a_denied_delivery_upgrade_stops_retries_and_preserves_registration() {
    for (code, reason) in [(401, "Unauthorized"), (403, "Forbidden")] {
        let (directory, core) = registered_core();
        let path = directory.path().join("registration.json");
        let saved = fs::read(&path).unwrap();
        let (listener, origin) = tls::listen("localhost");
        let service = Service::with_trusted_root(&origin, tls::TEST_CA).unwrap();
        let (release, body_stalled) = mpsc::channel();
        let server = thread::spawn(move || {
            let stream = tls::acceptor()
                .accept(tls::accept_loopback(&listener))
                .unwrap();
            let mut stream = BufReader::new(stream);
            let (request, headers, body) = socket::read_request_parts(&mut stream);
            assert_eq!(request, "GET /v2/receiver/events HTTP/1.1\r\n");
            assert!(headers.iter().any(|header| {
                header.eq_ignore_ascii_case(&format!("Authorization: Bearer {FIXTURE_TOKEN}\r\n"))
            }));
            assert!(body.is_empty());
            write!(stream.get_mut(), "HTTP/1.1 {code} {reason}\r\nContent-Type: application/json\r\nContent-Length: 100\r\n\r\n{{").unwrap();
            stream.get_mut().flush().unwrap();
            body_stalled.recv_timeout(Duration::from_secs(8)).unwrap();
            assert_eq!(
                listener.accept().unwrap_err().kind(),
                std::io::ErrorKind::WouldBlock
            );
        });
        let credential = core.registration().receiver_credential().unwrap();
        let _power = ConnectivitySource::default();
        let state = _power.subscribe();
        let mut connection = ConnectionLoop::new(state);
        core.run(async {
            let result = timeout(
                Duration::from_secs(5),
                connection.open(
                    false,
                    || credential.connect(&service),
                    |status| {
                        core.commands.submit(Command::Delivery(status)).unwrap();
                    },
                ),
            )
            .await
            .unwrap();
            assert!(
                matches!(result, Err(SubscriptionError::Rejected { status, .. }) if status == code)
            );
        });
        assert_eq!(core.snapshot().delivery, DeliveryStatus::Credential);
        assert!(
            std::iter::from_fn(|| core.next_event()).all(|event| matches!(event, Event::State(_)))
        );
        assert_rejected_after_restart(&directory, core, &saved, &credential, &service);
        release.send(()).unwrap();
        server.join().unwrap();
    }
}

fn assert_rejected_after_restart(
    directory: &tempfile::TempDir,
    core: Core,
    saved: &[u8],
    cached: &receiver_core::registration::ReceiverCredential,
    service: &Service,
) {
    drop(core);
    let restarted = Core::start(platform::storage(directory), true, || {}).unwrap();
    let store = restarted.registration();
    assert!(store.receiver_credential().is_err());
    assert_eq!(
        store.receiver_authorization_failure(),
        Some(DeliveryStatus::Credential)
    );
    assert!(!store.receiver_revoked());
    let initial: serde_json::Value = serde_json::from_slice(saved).unwrap();
    let stored: serde_json::Value =
        serde_json::from_slice(&fs::read(store.path()).unwrap()).unwrap();
    assert_eq!(stored["active_pairings"], initial["active_pairings"]);
    assert_eq!(
        stored["protected_receiver_token"],
        initial["protected_receiver_token"]
    );
    restarted.run(async {
        assert!(matches!(
            cached.connect(service).await,
            Err(SubscriptionError::CredentialUnavailable)
        ));
    });

    let replacement = receiver_core::registration::PairingReference {
        session_id: "replacement",
        receiver_id: "fixture-receiver",
        sender_id: "next-sender",
        pairing_id: "next-pairing",
    };
    store
        .commit_provisional(&replacement, &[42; 32], false)
        .unwrap();
    let protected = |bytes| (store.storage().protect)(bytes).unwrap();
    let enrollment = receiver_core::registration::Enrollment::new(
        service.origin().into(),
        replacement.session_id.into(),
        replacement.receiver_id.into(),
        "replacement".into(),
        std::time::SystemTime::now() + Duration::from_secs(60),
        protected(b"replacement-b"),
    );
    store
        .save_enrollment(&enrollment, &enrollment.phase)
        .unwrap();
    store
        .save_enrollment(
            &enrollment,
            &receiver_core::pairing::EnrollmentPhase::Issued(protected(b"replacement-r")),
        )
        .unwrap();
    store.finish_enrollment("replacement", true).unwrap();
    assert!(store.receiver_credential().is_ok());
    assert_eq!(store.receiver_authorization_failure(), None);
    assert_eq!(store.snapshot().unwrap().pairings.len(), 2);
    restarted.run(async {
        assert!(matches!(
            cached.connect(service).await,
            Err(SubscriptionError::CredentialUnavailable)
        ));
    });
}

struct ClosedDisplay;

impl DeliveryHost for ClosedDisplay {
    fn unlocked_epoch(&self) -> Option<u64> {
        None
    }
    fn delivery_status(&self, _: DeliveryStatus) {}
}

#[test]
fn malformed_correlation_on_an_authenticated_tls_socket_is_closed_without_a_receipt() {
    let (_directory, core) = registered_core();
    let (listener, origin) = tls::listen("localhost");
    let service = Service::with_trusted_root(&origin, tls::TEST_CA).unwrap();
    let server = thread::spawn(move || {
        let stream = tls::acceptor()
            .accept(tls::accept_loopback(&listener))
            .unwrap();
        let mut socket = socket::accept_socket(stream, "/v2/receiver/events", FIXTURE_TOKEN);
        let frame =
            json!({"type": "delivery", "version": 2, "senderId": "sender", "messageId": " "});
        socket.send(Message::text(frame.to_string())).unwrap();
        assert!(
            matches!(socket.read().unwrap(), Message::Close(Some(frame)) if frame.code == CloseCode::Protocol)
        );
    });
    let credential = core.registration().receiver_credential().unwrap();
    core.run(async {
        let connection = credential.connect(&service).await.unwrap();
        let _power = ConnectivitySource::default();
        let mut state = _power.subscribe();
        let (queue, mut deliveries) = DeliveryQueue::channel();
        let loss = timeout(
            Duration::from_secs(5),
            connection.run(&ClosedDisplay, &mut state, &queue),
        )
        .await
        .unwrap();
        assert_eq!(loss.status, DeliveryStatus::Protocol);
        drop(queue);
        assert!(deliveries.recv().await.is_none());
    });
    server.join().unwrap();
    assert!(std::iter::from_fn(|| core.next_event()).all(|event| matches!(event, Event::State(_))));
}

struct SyntheticDisplay<'a>(&'a Core);

impl DeliveryHost for SyntheticDisplay<'_> {
    fn unlocked_epoch(&self) -> Option<u64> {
        Some(2)
    }
    fn delivery_status(&self, status: DeliveryStatus) {
        self.0.commands.submit(Command::Delivery(status)).unwrap();
    }
}

#[test]
fn a_live_connection_without_usable_pairings_never_publishes_ready() {
    for pairings in [
        json!({}),
        json!({"lost":{"sender_id":"fixture-sender","protected_key":[1,2],"name":"Lost"}}),
    ] {
        let (directory, core) = registered_core();
        let path = directory.path().join("registration.json");
        let mut registration: serde_json::Value =
            serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
        registration["active_pairings"] = pairings;
        fs::write(&path, registration.to_string()).unwrap();
        let log = directory.path().join("diagnostics.log");
        let (listener, origin) = tls::listen("localhost");
        let service = Service::with_trusted_root(&origin, tls::TEST_CA).unwrap();
        let (stop, stopped) = mpsc::channel();
        let server = thread::spawn(move || {
            let stream = tls::acceptor()
                .accept(tls::accept_loopback(&listener))
                .unwrap();
            let mut socket = socket::accept_socket(stream, "/v2/receiver/events", FIXTURE_TOKEN);
            socket.send(Message::Ping(vec![17].into())).unwrap();
            assert_eq!(socket.read().unwrap(), Message::Pong(vec![17].into()));
            socket.send(Message::text(json!({"type":"delivery","version":2,"receiverId":"fixture-receiver","senderId":"fixture-sender","pairingId":"lost","messageId":"unusable","cryptoVersion":1,"nonce":"fixture","ciphertext":"fixture"}).to_string())).unwrap();
            let receipt: serde_json::Value =
                serde_json::from_str(socket.read().unwrap().to_text().unwrap()).unwrap();
            assert_eq!(
                receipt,
                json!({"type":"receipt","version":2,"senderId":"fixture-sender","messageId":"unusable"})
            );
            stopped.recv_timeout(Duration::from_secs(5)).unwrap();
        });
        let credential = core.registration().receiver_credential().unwrap();
        core.run(async {
            let power = ConnectivitySource::default();
            let mut connections = ConnectionLoop::new(power.subscribe());
            let host = SyntheticDisplay(&core);
            let socket = connections.open(false, || credential.connect(&service), |status| host.delivery_status(status)).await.unwrap();
            let mut worker = DeliveryWorker::default();
            let queue = worker.start_authenticated(core.registration(), "fixture-receiver", Default::default(), OriginalTarget::Events(core.commands.clone()), Some((&service, &credential)), || None);
            timeout(Duration::from_secs(5), async {
                tokio::select! {
                    () = connections.receive(socket, &host, queue, || credential.connect(&service)) => panic!("not-ready fixture disconnected"),
                    () = async {
                        loop {
                            while let Some(event) = core.next_event() {
                                let Event::State(snapshot) = event else { panic!("unexpected original") };
                                assert_ne!(snapshot.delivery, DeliveryStatus::Ready);
                            }
                            if fs::read_to_string(&log).is_ok_and(|log| log.ends_with(" PairingKeyUnavailable\n")) {
                                break;
                            }
                            tokio::time::sleep(Duration::from_millis(5)).await;
                        }
                    } => {}
                }
            }).await.unwrap();
            assert_eq!(core.snapshot().delivery, DeliveryStatus::Unregistered);
            timeout(Duration::from_secs(5), worker.finish(async {})).await.unwrap();
        });
        stop.send(()).unwrap();
        server.join().unwrap();
    }
}

#[test]
fn local_encrypted_fixture_reaches_the_targeted_core_event_after_receipt() {
    const BODY: &str = "Synthetic parcel fixture";
    const SENDER: &str = "Renamed fixture";
    let (directory, core) = registered_core();
    let log = directory.path().join("diagnostics.log");
    let (listener, origin) = tls::listen("localhost");
    let service = Service::with_trusted_root(&origin, tls::TEST_CA).unwrap();
    let (send, sending) = mpsc::channel();
    let (follow, following) = mpsc::channel();
    let (stop, stopped) = mpsc::channel();
    let server = thread::spawn(move || {
        let stream = tls::acceptor()
            .accept(tls::accept_loopback(&listener))
            .unwrap();
        let mut socket = socket::accept_socket(stream, "/v2/receiver/events", FIXTURE_TOKEN);
        sending.recv_timeout(Duration::from_secs(5)).unwrap();
        for (key, sequence, id, body) in [
            ([8; 32], 3, "invalid-content", "fixture-private-content"),
            ([7; 32], 4, "synthetic-message", BODY),
        ] {
            if sequence == 4 {
                following.recv_timeout(Duration::from_secs(5)).unwrap();
            }
            let nonce = [sequence; 12];
            let plaintext = json!({"type":"verification_message", "smsText":body, "receivedAt":"1970-01-01T00:00:42Z"}).to_string();
            let ciphertext = Aes256Gcm::new((&key).into())
                .encrypt(&Nonce::from(nonce), plaintext.as_bytes())
                .unwrap();
            let frame = json!({
                "type":"delivery", "version":2, "receiverId":"fixture-receiver", "senderId":"fixture-sender",
                "pairingId":"fixture-pairing", "messageId":id, "cryptoVersion":1,
                "nonce":STANDARD.encode(nonce), "ciphertext":STANDARD.encode(ciphertext),
            });
            socket.send(Message::text(frame.to_string())).unwrap();
            let receipt: serde_json::Value =
                serde_json::from_str(socket.read().unwrap().to_text().unwrap()).unwrap();
            assert_eq!(
                receipt,
                json!({"type":"receipt", "version":2, "senderId":"fixture-sender", "messageId":id})
            );
        }
        stopped.recv_timeout(Duration::from_secs(5)).unwrap();
    });
    let credential = core.registration().receiver_credential().unwrap();
    let inbox = Arc::new(Mutex::new(Inbox::default()));
    core.run(async {
        let _power = ConnectivitySource::default();
        let state = _power.subscribe();
        let mut connections = ConnectionLoop::new(state);
        let host = SyntheticDisplay(&core);
        let connection = connections.open(false, || credential.connect(&service), |status| host.delivery_status(status)).await.unwrap();
        core.registration().rename_sender("fixture-pairing", &SENDER.encode_utf16().collect::<Vec<_>>()).unwrap();
        let mut worker = DeliveryWorker::default();
        let queue = worker.start_authenticated(core.registration(), "fixture-receiver", inbox.clone(), OriginalTarget::Events(core.commands.clone()), Some((&service, &credential)), || None);
        send.send(()).unwrap();
        timeout(Duration::from_secs(5), async {
            tokio::select! {
                () = connections.receive(connection, &host, queue, || credential.connect(&service)) => panic!("fixture connection ended before the original event"),
                () = async {
                    loop {
                        while let Some(event) = core.next_event() {
                            assert!(matches!(event, Event::State(_)), "invalid content emitted an original");
                        }
                        if fs::read_to_string(&log).is_ok_and(|log| log.ends_with(" AuthenticationFailed\n")) {
                            break;
                        }
                        tokio::time::sleep(Duration::from_millis(5)).await;
                    }
                    follow.send(()).unwrap();
                    loop {
                        if let Some(Event::Original(message)) = core.next_event() {
                            assert_eq!(message.original.body, BODY);
                            assert_eq!(message.original.pairing_id, "fixture-pairing");
                            assert_eq!(message.sender_name, SENDER);
                            assert_eq!(message.original.arrival.unlocked_epoch, Some(2));
                            assert_eq!(message.original.source_time, UNIX_EPOCH + Duration::from_secs(42));
                            assert!(message.source.is_active());
                            assert_eq!(core.snapshot().delivery, DeliveryStatus::Ready);
                            break;
                        }
                        tokio::time::sleep(Duration::from_millis(5)).await;
                    }
                } => {}
            }
        }).await.unwrap();
        // The fixture socket has left the connection loop; its accepted work must finish.
        timeout(Duration::from_secs(5), worker.finish(async {})).await.unwrap();
    });
    stop.send(()).unwrap();
    server.join().unwrap();
    assert!(inbox.lock().unwrap().latest().is_none());
    let diagnostic = fs::read_to_string(log).unwrap();
    assert_eq!(diagnostic.lines().count(), 1);
    assert!(diagnostic.ends_with(" AuthenticationFailed\n"));
    assert!(!diagnostic.contains("fixture-private-content"));
    assert!(!diagnostic.contains(BODY));
}
