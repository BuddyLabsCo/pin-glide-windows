use super::*;
use std::time::UNIX_EPOCH;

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
    runtime::run(async {
        let _power = ConnectivitySource::default();
        let state = _power.subscribe();
        let mut connections = ConnectionLoop::new(state);
        let host = SyntheticDisplay(&core);
        let connection = connections
            .open(
                false,
                || credential.connect(&service),
                |status| host.delivery_status(status),
            )
            .await
            .unwrap();
        core.registration()
            .rename_sender(
                "fixture-pairing",
                &SENDER.encode_utf16().collect::<Vec<_>>(),
            )
            .unwrap();
        let mut worker = DeliveryWorker::default();
        let queue = worker.start_authenticated(
            core.registration(),
            "fixture-receiver",
            inbox.clone(),
            OriginalTarget::Events(core.commands.clone()),
            Some((&service, &credential)),
            || None,
        );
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
        timeout(Duration::from_secs(5), worker.finish(async {}))
            .await
            .unwrap();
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
