use super::*;

#[test]
fn completing_a_different_receiver_does_not_make_the_old_socket_ready() {
    let (directory, core) = registered_core();
    let path = directory.path().join("registration.json");
    let mut saved: serde_json::Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
    saved["active_pairings"] = json!({});
    fs::write(&path, saved.to_string()).unwrap();
    let log = directory.path().join("diagnostics.log");
    let (listener, origin) = tls::listen("localhost");
    let service = Service::with_trusted_root(&origin, tls::TEST_CA).unwrap();
    let (send, sending) = mpsc::channel();
    let (probe, probing) = mpsc::channel();
    let (pong, ponged) = tokio::sync::oneshot::channel();
    let (stop, stopped) = mpsc::channel();
    let server = thread::spawn(move || {
        let stream = tls::acceptor()
            .accept(tls::accept_loopback(&listener))
            .unwrap();
        let mut socket = socket::accept_socket(stream, "/v2/receiver/events", FIXTURE_TOKEN);
        sending.recv_timeout(Duration::from_secs(5)).unwrap();
        socket.send(fixture_frame()).unwrap();
        let receipt: serde_json::Value =
            serde_json::from_str(socket.read().unwrap().to_text().unwrap()).unwrap();
        assert_eq!(receipt["messageId"], "readiness");
        probing.recv_timeout(Duration::from_secs(5)).unwrap();
        socket.send(Message::Ping(vec![19].into())).unwrap();
        assert_eq!(socket.read().unwrap(), Message::Pong(vec![19].into()));
        pong.send(()).unwrap();
        stopped.recv_timeout(Duration::from_secs(5)).unwrap();
    });
    let credential = core.registration().receiver_credential().unwrap();
    runtime::run(async {
        let power = ConnectivitySource::default();
        let mut connections = ConnectionLoop::new(power.subscribe());
        let (statuses, mut observed) = async_mpsc::unbounded_channel();
        let host = ObservedDisplay {
            core: &core,
            statuses,
        };
        let connection = connections
            .open(
                false,
                || credential.connect(&service),
                |status| host.delivery_status(status),
            )
            .await
            .unwrap();
        let mut worker = DeliveryWorker::default();
        let queue = worker.start_authenticated(
            core.registration(),
            "fixture-receiver",
            Default::default(),
            OriginalTarget::Events(core.commands.clone()),
            Some((&service, &credential)),
            || None,
        );
        timeout(Duration::from_secs(8), async {
            tokio::select! {
                () = connections.receive(connection, &host, queue, || credential.connect(&service)) => panic!("old socket disconnected"),
                () = async {
                    expect_readiness(&mut observed, DeliveryStatus::Unregistered).await;
                    fs::write(path.with_extension("pending.json"), json!({
                        "version":4,"active_pairings":{},
                        "provisional_pairing":{"session_id":"replacement","receiver_id":"replacement-receiver","pairing_id":"fixture-pairing","sender_id":"fixture-sender","protected_key":(core.storage().protect)(&[7;32]).unwrap()},
                        "enrollment":{"origin":origin,"session_id":"replacement","receiver_id":"replacement-receiver","operation_id":"replacement","expires_at":{"secs_since_epoch":1,"nanos_since_epoch":0},"phase":{"Issued":(core.storage().protect)(b"replacement-token").unwrap()}}
                    }).to_string()).unwrap();
                    assert_eq!(core.registration().finish_enrollment("replacement", true).unwrap().as_deref(), Some("fixture-pairing"));
                    send.send(()).unwrap();
                    while !fs::read_to_string(&log).is_ok_and(|log| log.ends_with(" PairingKeyUnavailable\n")) {
                        while let Ok(status) = observed.try_recv() { assert_ne!(status, DeliveryStatus::Ready); }
                        tokio::time::sleep(Duration::from_millis(5)).await;
                    }
                    probe.send(()).unwrap();
                    ponged.await.unwrap();
                    // Both the registration refresh and queued rejection have completed.
                    while let Ok(status) = observed.try_recv() { assert_ne!(status, DeliveryStatus::Ready); }
                    assert_eq!(core.snapshot().delivery, DeliveryStatus::Unregistered);
                } => {}
            }
        }).await.unwrap();
        timeout(Duration::from_secs(5), worker.finish(async {}))
            .await
            .unwrap();
    });
    stop.send(()).unwrap();
    server.join().unwrap();
    assert!(core.registration().has_pairings().unwrap());
}
