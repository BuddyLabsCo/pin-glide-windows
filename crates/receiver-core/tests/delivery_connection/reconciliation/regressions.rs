use super::*;
use receiver_core::registration::pending_add::AddSenderGuard;

#[test]
fn delivery_controls_verify_identities_across_authenticated_socket_replacements() {
    let (_directory, core) = registered_core();
    two_senders(&core);
    let (listener, origin) = tls::listen("localhost");
    let service = Service::with_trusted_root(&origin, tls::TEST_CA).unwrap();
    let (mismatches, rejected) = oneshot::channel();
    let (remove, removing) = mpsc::channel();
    let (removed, removal) = oneshot::channel();
    let (revoke, revocation) = mpsc::channel();
    let peer = thread::spawn(move || {
        let tls = tls::acceptor();
        let upgrade = || {
            socket::accept_socket(
                tls.accept(tls::accept_loopback(&listener)).unwrap(),
                "/v2/receiver/events",
                FIXTURE_TOKEN,
            )
        };
        for frame in [
            r#"{"type":"pairing_removed","version":2,"pairingId":"removed-pairing","senderId":"fixture-sender"}"#,
            r#"{"type":"device_revoked","version":2,"receiverId":"other-receiver"}"#,
        ] {
            let mut socket = upgrade();
            socket.send(Message::text(frame)).unwrap();
            assert!(
                matches!(socket.read().unwrap(), Message::Close(Some(frame)) if frame.code == CloseCode::Protocol)
            );
        }
        let mut socket = upgrade();
        mismatches.send(()).unwrap();
        removing.recv_timeout(Duration::from_secs(5)).unwrap();
        socket.send(Message::text(r#"{"type":"pairing_removed","version":2,"pairingId":"removed-pairing","senderId":"removed-sender"}"#)).unwrap();
        socket.send(Message::Ping(vec![17].into())).unwrap();
        assert_eq!(socket.read().unwrap(), Message::Pong(vec![17].into()));
        removed.send(()).unwrap();
        revocation.recv_timeout(Duration::from_secs(5)).unwrap();
        socket
            .send(Message::text(
                r#"{"type":"device_revoked","version":2,"receiverId":"fixture-receiver"}"#,
            ))
            .unwrap();
    });
    let store = core.registration();
    let credential = store.receiver_credential().unwrap();
    core.run(async {
        let power = ConnectivitySource::default();
        let mut connections = ConnectionLoop::new(power.subscribe());
        let host = SyntheticDisplay(&core);
        let connection = credential.connect(&service).await.unwrap();
        let mut worker = DeliveryWorker::default();
        let queue = worker.start_authenticated(
            store,
            credential.receiver_id(),
            Default::default(),
            OriginalTarget::Events(core.commands.clone()),
            None,
            || None,
        );
        timeout(Duration::from_secs(12), async {
            tokio::join!(
                connections.receive(connection, &host, queue, || credential.connect(&service)),
                async {
                    rejected.await.unwrap();
                    assert_eq!(pairings(&core), ["fixture-pairing", "removed-pairing"]);
                    assert!(store.receiver_credential().is_ok());
                    remove.send(()).unwrap();
                    removal.await.unwrap();
                    assert_eq!(pairings(&core), ["fixture-pairing"]);
                    assert!(store.receiver_credential().is_ok());
                    revoke.send(()).unwrap();
                }
            );
        })
        .await
        .unwrap();
        assert_eq!(core.snapshot().delivery, DeliveryStatus::Revoked);
        assert!(store.receiver_revoked());
        assert!(pairings(&core).is_empty());
        worker.finish(std::future::pending()).await;
    });
    peer.join().unwrap();
}

#[test]
fn pending_add_receipts_and_promotion_order_survive_socket_replacement() {
    let (_directory, core) = registered_core();
    let store = core.registration();
    let failed = provisional();
    let failed_guard = AddSenderGuard::new(store, failed.session_id);
    store.commit_provisional(&failed, &[9; 32], true).unwrap();
    let (listener, origin) = tls::listen("localhost");
    let service = Service::with_trusted_root(&origin, tls::TEST_CA).unwrap();
    let (retry, retrying) = mpsc::channel();
    let (promote, promoting) = mpsc::channel();
    let (stop, stopping) = mpsc::channel();
    let peer = thread::spawn(move || {
        let tls = tls::acceptor();
        let upgrade = || {
            socket::accept_socket(
                tls.accept(tls::accept_loopback(&listener)).unwrap(),
                "/v2/receiver/events",
                FIXTURE_TOKEN,
            )
        };
        let send = |socket: &mut tokio_tungstenite::tungstenite::WebSocket<_>,
                    sequence: u8,
                    body: &str,
                    pending: bool| {
            let (pairing, sender, key) = if pending {
                ("new-pairing", "new-sender", [9; 32])
            } else {
                ("fixture-pairing", "fixture-sender", [7; 32])
            };
            let nonce = [sequence; 12];
            let plaintext = json!({"type":"verification_message","smsText":body}).to_string();
            let ciphertext = Aes256Gcm::new((&key).into())
                .encrypt(&Nonce::from(nonce), plaintext.as_bytes())
                .unwrap();
            socket.send(Message::text(json!({
                "type":"delivery","version":2,"receiverId":"fixture-receiver","senderId":sender,
                "pairingId":pairing,"messageId":body,"cryptoVersion":1,
                "nonce":STANDARD.encode(nonce),"ciphertext":STANDARD.encode(ciphertext)
            }).to_string())).unwrap();
            let receipt = socket.read().unwrap();
            assert_eq!(
                serde_json::from_str::<serde_json::Value>(receipt.to_text().unwrap()).unwrap(),
                json!({"type":"receipt","version":2,"senderId":sender,"messageId":body}),
            );
        };
        let mut first = upgrade();
        send(&mut first, 1, "discard-on-rollback", true);
        send(&mut first, 2, "active-before-rollback", false);
        retrying.recv_timeout(Duration::from_secs(5)).unwrap();
        send(&mut first, 3, "held-before-reconnect", true);
        first.close(None).unwrap();
        let mut second = upgrade();
        send(&mut second, 4, "active-after-reconnect", false);
        promoting.recv_timeout(Duration::from_secs(5)).unwrap();
        send(&mut second, 5, "arrived-after-promotion", true);
        stopping.recv_timeout(Duration::from_secs(5)).unwrap();
    });
    let credential = store.receiver_credential().unwrap();
    core.run(async {
        let power = ConnectivitySource::default();
        let mut connections = ConnectionLoop::new(power.subscribe());
        let host = SyntheticDisplay(&core);
        let connection = credential.connect(&service).await.unwrap();
        let mut worker = DeliveryWorker::default();
        let queue = worker.start_authenticated(store, credential.receiver_id(), Default::default(), OriginalTarget::Events(core.commands.clone()), None, || None);
        let original = async || {
            loop {
                if let Some(Event::Original(message)) = core.next_event() {
                    break message.original.body;
                }
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        };
        timeout(Duration::from_secs(12), async {
            tokio::select! {
                () = connections.receive(connection, &host, queue, || credential.connect(&service)) => panic!("Delivery exited during add-Sender processing"),
                () = async {
                    assert_eq!(original().await, "active-before-rollback");
                    store.finish_add_sender(failed.session_id, failed.receiver_id, false).unwrap();
                    drop(failed_guard);
                    let replacement = PairingReference { session_id: "retry-session", ..failed };
                    let _guard = AddSenderGuard::new(store, replacement.session_id);
                    store.commit_provisional(&replacement, &[9; 32], true).unwrap();
                    retry.send(()).unwrap();
                    assert_eq!(original().await, "active-after-reconnect");
                    store.finish_add_sender(replacement.session_id, replacement.receiver_id, true).unwrap();
                    promote.send(()).unwrap();
                    assert_eq!(original().await, "held-before-reconnect");
                    assert_eq!(original().await, "arrived-after-promotion");
                } => {}
            }
        }).await.unwrap();
        worker.finish(std::future::pending()).await;
    });
    stop.send(()).unwrap();
    peer.join().unwrap();
}

#[test]
fn malformed_successes_preserve_both_keys_until_a_valid_empty_snapshot() {
    for malformed in [
        "[[]]",
        r#"{"items":[],"partial":true}"#,
        r#"{"items":[["fixture-pairing","fixture-sender"]]}"#,
        r#"{"items":[{"pairingId":"fixture-pairing","senderId":"fixture-sender","partial":true}]}"#,
        r#"{"items":[],"items":[]}"#,
    ] {
        let (_directory, core) = registered_core();
        two_senders(&core);
        let path = core.registration().path();
        let saved = fs::read(path).unwrap();
        let (listener, origin) = tls::listen("localhost");
        let service = Service::with_trusted_root(&origin, tls::TEST_CA).unwrap();
        let (retried, retry) = oneshot::channel();
        let (release, released) = mpsc::channel();
        let peer = thread::spawn(move || {
            let tls = tls::acceptor();
            respond(&listener, &tls, "200 OK", malformed);
            let query = query(&listener, &tls);
            retried.send(()).unwrap();
            released.recv_timeout(Duration::from_secs(5)).unwrap();
            reply(query, "200 OK", EMPTY).unwrap();
        });
        run_registered(&core, &service, &offline(), async {
            retry.await.unwrap();
            assert_eq!(
                pairings(&core),
                ["fixture-pairing", "removed-pairing"],
                "{malformed}"
            );
            assert_eq!(fs::read(path).unwrap(), saved);
            release.send(()).unwrap();
            wait_for(|| pairings(&core).is_empty()).await;
        });
        peer.join().unwrap();
    }
}

const PROVISIONAL: &str = r#"{"items":[{"pairingId":"fixture-pairing","senderId":"fixture-sender"},{"pairingId":"new-pairing","senderId":"new-sender"}]}"#;

#[test]
fn restart_surfaces_an_abandoned_provisional_pairing_without_its_key() {
    let (directory, core) = registered_core();
    let store = core.registration();
    let reference = provisional();
    let guard = AddSenderGuard::new(store, reference.session_id);
    store
        .commit_provisional(&reference, &[9; 32], true)
        .unwrap();
    drop(guard);
    drop(core);
    let core = Core::start(platform::storage(&directory), true, || {}).unwrap();
    let (listener, origin) = tls::listen("localhost");
    let service = Service::with_trusted_root(&origin, tls::TEST_CA).unwrap();
    let peer = thread::spawn(move || respond(&listener, &tls::acceptor(), "200 OK", PROVISIONAL));
    run_registered(&core, &service, &offline(), async {
        wait_for(|| pairings(&core) == ["fixture-pairing", "new-pairing"]).await;
        let snapshot = core.registration().snapshot().unwrap();
        assert!(snapshot.pairings[1].needs_repair);
    });
    peer.join().unwrap();
    let saved: serde_json::Value =
        serde_json::from_slice(&fs::read(core.registration().path()).unwrap()).unwrap();
    assert!(saved["provisional_pairing"].is_null());
    assert_eq!(
        saved["active_pairings"]["new-pairing"]["protected_key"],
        json!([])
    );
}

#[test]
fn a_listed_live_provisional_pairing_can_still_promote_its_key() {
    let (_directory, core) = registered_core();
    two_senders(&core);
    let store = core.registration();
    let reference = provisional();
    let _guard = AddSenderGuard::new(store, reference.session_id);
    store
        .commit_provisional(&reference, &[9; 32], true)
        .unwrap();
    let (listener, origin) = tls::listen("localhost");
    let service = Service::with_trusted_root(&origin, tls::TEST_CA).unwrap();
    let (refreshed, refresh) = oneshot::channel();
    let peer = thread::spawn(move || {
        let tls = tls::acceptor();
        respond(&listener, &tls, "200 OK", PROVISIONAL);
        let _retry = query(&listener, &tls);
        refreshed.send(()).unwrap();
    });
    run_registered(&core, &service, &offline(), async {
        refresh.await.unwrap();
        wait_for(|| pairings(&core) == ["fixture-pairing"]).await;
        assert_eq!(
            store
                .finish_add_sender(reference.session_id, reference.receiver_id, true)
                .unwrap()
                .as_deref(),
            Some("new-pairing")
        );
        let snapshot = store.snapshot().unwrap();
        assert!(!snapshot.pairings[1].needs_repair);
    });
    peer.join().unwrap();
}

fn provisional() -> PairingReference<'static> {
    PairingReference {
        session_id: "add",
        receiver_id: "fixture-receiver",
        pairing_id: "new-pairing",
        sender_id: "new-sender",
    }
}
