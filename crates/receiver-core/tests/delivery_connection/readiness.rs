use super::*;
use std::sync::atomic::{AtomicBool, Ordering};
use tokio::sync::mpsc as async_mpsc;

struct ObservedDisplay<'a> {
    core: &'a Core,
    statuses: async_mpsc::UnboundedSender<DeliveryStatus>,
}

impl DeliveryHost for ObservedDisplay<'_> {
    fn unlocked_epoch(&self) -> Option<u64> {
        Some(2)
    }
    fn delivery_status(&self, status: DeliveryStatus) {
        self.core
            .commands
            .submit(Command::Delivery(status))
            .unwrap();
        self.statuses.send(status).unwrap();
    }
}

async fn expect_readiness(
    statuses: &mut async_mpsc::UnboundedReceiver<DeliveryStatus>,
    expected: DeliveryStatus,
) {
    loop {
        let status = statuses.recv().await.unwrap();
        if matches!(status, DeliveryStatus::Ready | DeliveryStatus::Unregistered) {
            assert_eq!(status, expected);
            return;
        }
    }
}

pub(super) fn fixture_frame() -> Message {
    let nonce = [5; 12];
    let ciphertext = Aes256Gcm::new((&[7; 32]).into())
        .encrypt(
            &Nonce::from(nonce),
            br#"{"type":"verification_message","smsText":"Synthetic status fixture"}"#.as_slice(),
        )
        .unwrap();
    Message::text(json!({
        "type":"delivery","version":2,"receiverId":"fixture-receiver","senderId":"fixture-sender",
        "pairingId":"fixture-pairing","messageId":"readiness","cryptoVersion":1,
        "nonce":STANDARD.encode(nonce),"ciphertext":STANDARD.encode(ciphertext)
    }).to_string())
}

#[test]
fn sender_removal_invalidates_the_source_after_the_startup_registration_returns() {
    let (_directory, core) = registered_core();
    let store = core.registration();
    let saved = fs::read(store.path()).unwrap();
    let (listener, origin) = tls::listen("localhost");
    let service = Service::with_trusted_root(&origin, tls::TEST_CA).unwrap();
    let (deliver, delivering) = mpsc::channel();
    let (remove, removing) = mpsc::channel();
    let (pong, received) = tokio::sync::oneshot::channel();
    let (stop, stopping) = mpsc::channel();
    let peer = thread::spawn(move || {
        let mut socket = accept_delivery(&listener, &tls::acceptor());
        delivering.recv_timeout(Duration::from_secs(5)).unwrap();
        socket.send(fixture_frame()).unwrap();
        let receipt = socket.read().unwrap();
        assert_eq!(
            serde_json::from_str::<serde_json::Value>(receipt.to_text().unwrap()).unwrap(),
            json!({"type":"receipt","version":2,"senderId":"fixture-sender","messageId":"readiness"}),
        );
        removing.recv_timeout(Duration::from_secs(5)).unwrap();
        socket.send(Message::text(r#"{"type":"pairing_removed","version":2,"pairingId":"fixture-pairing","senderId":"fixture-sender"}"#)).unwrap();
        socket.send(Message::Ping(vec![23].into())).unwrap();
        assert_eq!(socket.read().unwrap(), Message::Pong(vec![23].into()));
        pong.send(()).unwrap();
        stopping.recv_timeout(Duration::from_secs(5)).unwrap();
    });
    let credential = store.receiver_credential().unwrap();
    core.run(async {
        let socket = credential.connect(&service).await.unwrap();
        fs::write(store.path(), "{").unwrap();
        let mut worker = DeliveryWorker::default();
        let queue = worker.start_authenticated(
            store, credential.receiver_id(), Default::default(),
            OriginalTarget::Events(core.commands.clone()), None, || None,
        );
        let power = ConnectivitySource::default();
        let mut state = power.subscribe();
        let (statuses, mut observed) = async_mpsc::unbounded_channel();
        let host = ObservedDisplay { core: &core, statuses };
        timeout(Duration::from_secs(6), async {
            tokio::select! {
                loss = socket.run(&host, &mut state, queue) => panic!("socket ended: {loss:?}"),
                () = async {
                    for expected in [DeliveryStatus::RegistrationUnavailable, DeliveryStatus::Unregistered] {
                        loop {
                            let status = observed.recv().await.unwrap();
                            assert_ne!(status, DeliveryStatus::Ready, "Ready before registration returned");
                            if status == expected {
                                break;
                            }
                        }
                        if expected == DeliveryStatus::RegistrationUnavailable {
                            fs::remove_file(store.path()).unwrap();
                        }
                    }
                    fs::write(store.path(), saved).unwrap();
                    deliver.send(()).unwrap();
                    while observed.recv().await.unwrap() != DeliveryStatus::Ready {}
                    let source = loop {
                        if let Some(Event::Original(message)) = core.next_event() {
                            break message.source;
                        }
                        tokio::time::sleep(Duration::from_millis(5)).await;
                    };
                    assert!(source.is_active());
                    remove.send(()).unwrap();
                    received.await.unwrap();
                    assert!(!source.is_active(), "removal left the delivered source active");
                    assert!(store.snapshot().unwrap().pairings.is_empty());
                    assert!(store.receiver_credential().is_ok());
                } => {}
            }
        }).await.unwrap();
        worker.finish(std::future::pending()).await;
    });
    stop.send(()).unwrap();
    peer.join().unwrap();
}

#[test]
fn a_failed_resume_read_recovers_on_the_same_socket() {
    let (_directory, core) = registered_core();
    let path = core.registration().path();
    let saved = fs::read(path).unwrap();
    let (listener, origin) = tls::listen("localhost");
    let service = Service::with_trusted_root(&origin, tls::TEST_CA).unwrap();
    let (send, sending) = mpsc::channel();
    let (stop, stopped) = mpsc::channel();
    let server = thread::spawn(move || {
        let tls = tls::acceptor();
        let stream = tls.accept(tls::accept_loopback(&listener)).unwrap();
        let mut socket = socket::accept_socket(stream, "/v2/receiver/events", FIXTURE_TOKEN);
        assert!(socket.read().unwrap().is_ping());
        socket.flush().unwrap();
        sending.recv_timeout(Duration::from_secs(5)).unwrap();
        socket.send(fixture_frame()).unwrap();
        assert!(socket.read().unwrap().is_text());
        stopped.recv_timeout(Duration::from_secs(5)).unwrap();
    });
    let credential = core.registration().receiver_credential().unwrap();
    core.run(async {
        let power = ConnectivitySource::default();
        let mut state = power.subscribe();
        let (statuses, mut observed) = async_mpsc::unbounded_channel();
        let host = ObservedDisplay {
            core: &core,
            statuses,
        };
        let socket = credential.connect(&service).await.unwrap();
        let mut worker = DeliveryWorker::default();
        let queue = worker.start_authenticated(
            core.registration(),
            "fixture-receiver",
            Default::default(),
            OriginalTarget::Events(core.commands.clone()),
            Some((&service, &credential)),
            || None,
        );
        timeout(Duration::from_secs(5), async {
            tokio::select! {
                loss = socket.run(&host, &mut state, queue) => panic!("socket ended: {loss:?}"),
                () = async {
                    expect_readiness(&mut observed, DeliveryStatus::Ready).await;
                    fs::write(path, "{").unwrap();
                    power.set_suspended(true);
                    while observed.recv().await.unwrap() != DeliveryStatus::Suspended {}
                    power.set_suspended(false);
                    loop {
                        let status = observed.recv().await.unwrap();
                        assert_ne!(status, DeliveryStatus::Credential);
                        if status == DeliveryStatus::RegistrationUnavailable { break; }
                    }
                    fs::write(path, &saved).unwrap();
                    assert!(core.registration().receiver_credential().is_ok());
                    expect_readiness(&mut observed, DeliveryStatus::Ready).await;
                    send.send(()).unwrap();
                    loop {
                        if let Some(Event::Original(message)) = core.next_event() {
                            assert_eq!(message.original.body, "Synthetic status fixture");
                            break;
                        }
                        tokio::time::sleep(Duration::from_millis(5)).await;
                    }
                } => {}
            }
        })
        .await
        .unwrap();
        worker.finish(std::future::pending()).await;
    });
    stop.send(()).unwrap();
    server.join().unwrap();
}

fn replace_socket(
    listener: &TcpListener,
    replacing: mpsc::Receiver<()>,
    replace_timeout: Duration,
) -> WebSocket<native_tls::TlsStream<TcpStream>> {
    let tls = tls::acceptor();
    let open = || {
        socket::accept_socket(
            tls.accept(tls::accept_loopback(listener)).unwrap(),
            "/v2/receiver/events",
            FIXTURE_TOKEN,
        )
    };
    let mut first = open();
    replacing.recv_timeout(replace_timeout).unwrap();
    first.close(None).unwrap();
    open()
}

#[test]
fn core_observes_connection_changes_without_usable_pairings() {
    let (directory, core) = registered_core();
    let path = directory.path().join("registration.json");
    let mut saved: serde_json::Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
    saved["active_pairings"] = json!({});
    fs::write(&path, saved.to_string()).unwrap();
    let (listener, origin) = tls::listen("localhost");
    let service = Service::with_trusted_root(&origin, tls::TEST_CA).unwrap();
    let (replace, replacing) = mpsc::channel();
    let (stop, stopped) = mpsc::channel();
    let server = thread::spawn(move || {
        let _second = replace_socket(&listener, replacing, Duration::from_secs(5));
        stopped.recv_timeout(Duration::from_secs(8)).unwrap();
    });
    let credential = core.registration().receiver_credential().unwrap();
    let state_events = || {
        std::iter::from_fn(|| core.next_event())
            .filter_map(|event| match event {
                Event::State(snapshot) => Some(snapshot.delivery),
                Event::Original(_) | Event::PopupUpdate(_) => panic!("no fixture message was sent"),
                Event::Refresh => None,
            })
            .collect::<Vec<_>>()
    };
    core.run(async {
        let power = ConnectivitySource::default();
        let mut connections = ConnectionLoop::new(power.subscribe());
        let (statuses, mut observed) = async_mpsc::unbounded_channel();
        let host = ObservedDisplay { core: &core, statuses };
        let connection = connections.open(false, || credential.connect(&service), |status| host.delivery_status(status)).await.unwrap();
        let mut worker = DeliveryWorker::default();
        let queue = worker.start_authenticated(core.registration(), "fixture-receiver", Default::default(), OriginalTarget::Events(core.commands.clone()), Some((&service, &credential)), || None);
        timeout(Duration::from_secs(8), async {
            tokio::select! {
                () = connections.receive(connection, &host, queue, || credential.connect(&service)) => panic!("fixture disconnected"),
                () = async {
                    expect_readiness(&mut observed, DeliveryStatus::Unregistered).await;
                    let first = state_events();
                    assert_eq!(first.last(), Some(&DeliveryStatus::Unregistered));
                    assert!(!first.contains(&DeliveryStatus::Ready));
                    replace.send(()).unwrap();
                    while observed.recv().await.unwrap() != DeliveryStatus::Disconnected {}
                    expect_readiness(&mut observed, DeliveryStatus::Unregistered).await;
                    let second = state_events();
                    assert_eq!(second.first(), Some(&DeliveryStatus::Disconnected));
                    assert_eq!(second.last(), Some(&DeliveryStatus::Unregistered));
                    assert!(!second.contains(&DeliveryStatus::Ready));
                } => {}
            }
        }).await.unwrap();
        timeout(Duration::from_secs(5), worker.finish(async {})).await.unwrap();
    });
    stop.send(()).unwrap();
    server.join().unwrap();
}

#[test]
fn reconnect_and_resume_revalidate_key_availability_and_authentication_recovers_readiness() {
    static KEY_AVAILABLE: AtomicBool = AtomicBool::new(true);
    for initial in [true, false] {
        KEY_AVAILABLE.store(initial, Ordering::SeqCst);
        let (directory, saved_core) = registered_core();
        drop(saved_core);
        let mut storage = platform::storage(&directory);
        storage.unprotect = |bytes| {
            if bytes == [!7u8; 32] && !KEY_AVAILABLE.load(Ordering::SeqCst) {
                return Err(std::io::ErrorKind::PermissionDenied.into());
            }
            Ok(zeroize::Zeroizing::new(
                bytes.iter().map(|byte| !byte).collect(),
            ))
        };
        let core = Core::start(storage, true, || {}).unwrap();
        let path = directory.path().join("registration.json");
        let saved = fs::read(&path).unwrap();
        let (listener, origin) = tls::listen("localhost");
        let service = Service::with_trusted_root(&origin, tls::TEST_CA).unwrap();
        let (replace, replacing) = mpsc::channel();
        let (send, sending) = mpsc::channel();
        let (stop, stopped) = mpsc::channel();
        let server = thread::spawn(move || {
            let mut second = replace_socket(&listener, replacing, Duration::from_secs(8));
            assert!(second.read().unwrap().is_ping());
            second.flush().unwrap();
            if !initial {
                sending.recv_timeout(Duration::from_secs(8)).unwrap();
                second.send(fixture_frame()).unwrap();
                let receipt: serde_json::Value =
                    serde_json::from_str(second.read().unwrap().to_text().unwrap()).unwrap();
                assert_eq!(receipt["messageId"], "readiness");
            }
            stopped.recv_timeout(Duration::from_secs(8)).unwrap();
        });
        let credential = core.registration().receiver_credential().unwrap();
        let expected = |usable| {
            if usable {
                DeliveryStatus::Ready
            } else {
                DeliveryStatus::Unregistered
            }
        };
        core.run(async {
            let power = ConnectivitySource::default();
            let mut connections = ConnectionLoop::new(power.subscribe());
            let (statuses, mut observed) = async_mpsc::unbounded_channel();
            let host = ObservedDisplay { core: &core, statuses };
            let connection = connections.open(false, || credential.connect(&service), |status| host.delivery_status(status)).await.unwrap();
            let mut worker = DeliveryWorker::default();
            let inbox = Arc::new(Mutex::new(Inbox::default()));
            let queue = worker.start_authenticated(core.registration(), "fixture-receiver", inbox.clone(), OriginalTarget::Events(core.commands.clone()), Some((&service, &credential)), || None);
            timeout(Duration::from_secs(15), async {
                tokio::select! {
                    () = connections.receive(connection, &host, queue, || credential.connect(&service)) => panic!("fixture disconnected"),
                    () = async {
                        expect_readiness(&mut observed, expected(initial)).await;
                        KEY_AVAILABLE.store(!initial, Ordering::SeqCst);
                        replace.send(()).unwrap();
                        while observed.recv().await.unwrap() != DeliveryStatus::Disconnected {}
                        expect_readiness(&mut observed, expected(!initial)).await;
                        KEY_AVAILABLE.store(initial, Ordering::SeqCst);
                        power.set_suspended(true);
                        while observed.recv().await.unwrap() != DeliveryStatus::Suspended {}
                        power.set_suspended(false);
                        expect_readiness(&mut observed, expected(initial)).await;
                        if !initial {
                            KEY_AVAILABLE.store(true, Ordering::SeqCst);
                            send.send(()).unwrap();
                            expect_readiness(&mut observed, DeliveryStatus::Ready).await;
                            loop {
                                if let Some(Event::Original(message)) = core.next_event() {
                                    assert_eq!(message.original.body, "Synthetic status fixture");
                                    break;
                                }
                                tokio::time::sleep(Duration::from_millis(5)).await;
                            }
                        }
                    } => {}
                }
            }).await.unwrap();
            // Finish the accepted work after the connection future leaves scope.
            timeout(Duration::from_secs(5), worker.finish(async {})).await.unwrap();
        });
        stop.send(()).unwrap();
        server.join().unwrap();
        assert_eq!(fs::read(path).unwrap(), saved);
    }
}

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
    core.run(async {
        let power = ConnectivitySource::default();
        let mut connections = ConnectionLoop::new(power.subscribe());
        let (statuses, mut observed) = async_mpsc::unbounded_channel();
        let host = ObservedDisplay { core: &core, statuses };
        let connection = connections.open(false, || credential.connect(&service), |status| host.delivery_status(status)).await.unwrap();
        let mut worker = DeliveryWorker::default();
        let queue = worker.start_authenticated(core.registration(), "fixture-receiver", Default::default(), OriginalTarget::Events(core.commands.clone()), Some((&service, &credential)), || None);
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
        timeout(Duration::from_secs(5), worker.finish(async {})).await.unwrap();
    });
    stop.send(()).unwrap();
    server.join().unwrap();
    assert!(core.registration().has_pairings().unwrap());
}
