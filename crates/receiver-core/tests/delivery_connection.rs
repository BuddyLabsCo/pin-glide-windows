use std::{
    fs,
    io::{BufReader, Write},
    sync::{Arc, Mutex, mpsc},
    thread,
    time::{Duration, UNIX_EPOCH},
};

use aes_gcm::{Aes256Gcm, KeyInit, Nonce, aead::Aead};
use base64::{Engine, engine::general_purpose::STANDARD};
use receiver_core::{
    Command, Core, DeliveryStatus, Event,
    delivery::{Envelope, Inbox, ReceiveError},
    registration::DeliveryRejection,
    service::{
        Service, SubscriptionError,
        delivery::{ConnectionLoop, Connectivity, DeliveryHost, DeliveryQueue, DeliveryWorker},
    },
};
use serde_json::json;
use tokio::{sync::watch, time::timeout};
use tokio_tungstenite::tungstenite::{Message, protocol::frame::coding::CloseCode};

#[path = "support/storage.rs"]
mod platform;
#[path = "support/socket.rs"]
mod socket;
#[path = "support/tls.rs"]
mod tls;

const FIXTURE_TOKEN: &str = "fixture-receiver-r";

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

#[tokio::test]
async fn connection_loop_stops_when_its_platform_state_source_closes() {
    for suspended in [false, true] {
        let (sender, state) = watch::channel(Connectivity {
            suspended,
            ..Connectivity::default()
        });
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

#[test]
fn a_denied_delivery_upgrade_stops_retries_and_preserves_registration() {
    for (code, reason) in [(401, "Unauthorized"), (403, "Forbidden")] {
        let (directory, core) = registered_core();
        let path = directory.path().join("registration.json");
        let saved = fs::read(&path).unwrap();
        let (listener, origin) = tls::listen("localhost");
        let service = Service::with_trusted_root(&origin, tls::TEST_CA).unwrap();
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
            let problem = r#"{"code":"credential_invalid"}"#;
            write!(stream.get_mut(), "HTTP/1.1 {code} {reason}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{problem}", problem.len()).unwrap();
        });
        let credential = core.registration().receiver_credential().unwrap();
        let (_power, state) = watch::channel(Connectivity::default());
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
        server.join().unwrap();
        assert_eq!(core.snapshot().delivery, DeliveryStatus::Credential);
        assert!(
            std::iter::from_fn(|| core.next_event()).all(|event| matches!(event, Event::State(_)))
        );
        assert_eq!(fs::read(path).unwrap(), saved);
    }
}

struct ClosedDisplay;

impl DeliveryHost for ClosedDisplay {
    fn unlocked_epoch(&self) -> Option<u64> {
        None
    }
    fn delivery_status(&self, _: DeliveryStatus) {}
    fn control(&self, _: &str, _: &str) -> Result<(), DeliveryStatus> {
        Err(DeliveryStatus::Protocol)
    }
    fn hold(&self, _: &str, _: Option<&str>) -> bool {
        false
    }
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
        let (_power, mut state) = watch::channel(Connectivity::default());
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

#[test]
fn a_ciphertext_with_the_wrong_pairing_key_receives_a_receipt_but_no_original() {
    let (directory, core) = registered_core();
    let (listener, origin) = tls::listen("localhost");
    let service = Service::with_trusted_root(&origin, tls::TEST_CA).unwrap();
    let server = thread::spawn(move || {
        let stream = tls::acceptor()
            .accept(tls::accept_loopback(&listener))
            .unwrap();
        let mut socket = socket::accept_socket(stream, "/v2/receiver/events", FIXTURE_TOKEN);
        let nonce = [3; 12];
        let ciphertext = Aes256Gcm::new((&[8; 32]).into())
            .encrypt(
                &Nonce::from(nonce),
                br#"{"type":"verification_message","smsText":"fixture-private-content"}"#
                    .as_slice(),
            )
            .unwrap();
        let frame = json!({
            "type": "delivery", "version": 2, "receiverId": "fixture-receiver",
            "senderId": "fixture-sender", "pairingId": "fixture-pairing", "messageId": "invalid-content",
            "cryptoVersion": 1, "nonce": STANDARD.encode(nonce), "ciphertext": STANDARD.encode(ciphertext),
        });
        socket.send(Message::text(frame.to_string())).unwrap();
        let received: serde_json::Value =
            serde_json::from_str(socket.read().unwrap().to_text().unwrap()).unwrap();
        assert_eq!(
            received,
            json!({"type":"receipt", "version":2, "senderId":"fixture-sender", "messageId":"invalid-content"})
        );
        socket.send(Message::Close(None)).unwrap();
    });
    let credential = core.registration().receiver_credential().unwrap();
    core.run(async {
        let connection = credential.connect(&service).await.unwrap();
        let (_power, mut state) = watch::channel(Connectivity::default());
        let (queue, mut deliveries) = DeliveryQueue::channel();
        timeout(Duration::from_secs(5), async {
            let (loss, ()) =
                tokio::join!(connection.run(&ClosedDisplay, &mut state, &queue), async {
                    let queued = deliveries.recv().await.unwrap();
                    let wire: pin_glide_wss::Delivery =
                        serde_json::from_str(queued.text()).unwrap();
                    let result = core.registration().receive(
                        &wire.receiver_id,
                        &wire.sender_id,
                        queued.arrival(),
                        Envelope {
                            pairing_id: &wire.pairing_id,
                            crypto_version: wire.crypto_version,
                            nonce: &wire.nonce,
                            ciphertext: &wire.ciphertext,
                        },
                        &Default::default(),
                    );
                    let Err(DeliveryRejection::Receive(ReceiveError::AuthenticationFailed)) =
                        result
                    else {
                        panic!("invalid Pairing key must reject the synthetic plaintext");
                    };
                    core.registration()
                        .record_delivery_rejection(DeliveryRejection::Receive(
                            ReceiveError::AuthenticationFailed,
                        ))
                        .unwrap();
                });
            assert_eq!(loss.status, DeliveryStatus::Disconnected);
        })
        .await
        .unwrap();
    });
    server.join().unwrap();
    assert!(std::iter::from_fn(|| core.next_event()).all(|event| matches!(event, Event::State(_))));
    let log = fs::read_to_string(directory.path().join("diagnostics.log")).unwrap();
    assert!(log.ends_with(" AuthenticationFailed\n"));
    assert!(!log.contains("fixture-private-content"));
}

struct SyntheticDisplay<'a>(&'a Core);

impl DeliveryHost for SyntheticDisplay<'_> {
    fn unlocked_epoch(&self) -> Option<u64> {
        Some(2)
    }
    fn delivery_status(&self, status: DeliveryStatus) {
        let status = if status == DeliveryStatus::Ready {
            self.0.registration().connected_delivery_status()
        } else {
            status
        };
        self.0.commands.submit(Command::Delivery(status)).unwrap();
    }
    fn control(&self, _: &str, _: &str) -> Result<(), DeliveryStatus> {
        Err(DeliveryStatus::Protocol)
    }
    fn hold(&self, _: &str, _: Option<&str>) -> bool {
        false
    }
}

#[test]
fn local_encrypted_fixture_reaches_the_targeted_core_event_after_receipt() {
    const BODY: &str = "Synthetic parcel fixture";
    const SENDER: &str = "Renamed fixture";
    let (_directory, core) = registered_core();
    let (listener, origin) = tls::listen("localhost");
    let service = Service::with_trusted_root(&origin, tls::TEST_CA).unwrap();
    let (send, sending) = mpsc::channel();
    let (stop, stopped) = mpsc::channel();
    let server = thread::spawn(move || {
        let stream = tls::acceptor()
            .accept(tls::accept_loopback(&listener))
            .unwrap();
        let mut socket = socket::accept_socket(stream, "/v2/receiver/events", FIXTURE_TOKEN);
        sending.recv_timeout(Duration::from_secs(5)).unwrap();
        let nonce = [4; 12];
        let plaintext = json!({"type":"verification_message", "smsText":BODY, "receivedAt":"1970-01-01T00:00:42Z"}).to_string();
        let ciphertext = Aes256Gcm::new((&[7; 32]).into())
            .encrypt(&Nonce::from(nonce), plaintext.as_bytes())
            .unwrap();
        let frame = json!({
            "type":"delivery", "version":2, "receiverId":"fixture-receiver", "senderId":"fixture-sender",
            "pairingId":"fixture-pairing", "messageId":"synthetic-message", "cryptoVersion":1,
            "nonce":STANDARD.encode(nonce), "ciphertext":STANDARD.encode(ciphertext),
        });
        socket.send(Message::text(frame.to_string())).unwrap();
        let receipt: serde_json::Value =
            serde_json::from_str(socket.read().unwrap().to_text().unwrap()).unwrap();
        assert_eq!(
            receipt,
            json!({"type":"receipt", "version":2, "senderId":"fixture-sender", "messageId":"synthetic-message"})
        );
        stopped.recv_timeout(Duration::from_secs(5)).unwrap();
    });
    let credential = core.registration().receiver_credential().unwrap();
    let inbox = Arc::new(Mutex::new(Inbox::default()));
    let worker_inbox = inbox.clone();
    let store = core.registration().clone();
    let commands = core.commands.clone();
    core.run(async {
        let (_power, state) = watch::channel(Connectivity::default());
        let mut connections = ConnectionLoop::new(state);
        let host = SyntheticDisplay(&core);
        let connection = connections.open(false, || credential.connect(&service), |status| host.delivery_status(status)).await.unwrap();
        core.registration().rename_sender("fixture-pairing", &SENDER.encode_utf16().collect::<Vec<_>>()).unwrap();
        let mut worker = DeliveryWorker::default();
        let queue = worker.start_ordered(core.registration(), "fixture-receiver", move |arrival, sender, envelope, cancelled| {
            assert_eq!(sender, "fixture-sender");
            assert_eq!(envelope.pairing_id, "fixture-pairing");
            let (original, sender_name) = store.receive("fixture-receiver", sender, arrival, envelope, &worker_inbox)?;
            assert_eq!(original.body, BODY);
            if !*cancelled.borrow() {
                commands.submit(Command::Received(original.from_sender(sender_name, &worker_inbox))).unwrap();
            }
            Ok(())
        });
        send.send(()).unwrap();
        timeout(Duration::from_secs(5), async {
            tokio::select! {
                () = connections.receive(connection, &host, queue, || credential.connect(&service)) => panic!("fixture connection ended before the original event"),
                () = async {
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
}
