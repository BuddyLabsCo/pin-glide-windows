use super::*;
use delivery_sender::DeliverySender;
use receiver_core::{
    ReceptionStartup,
    registration::{PairingReference, pending_add::AddSenderGuard},
};
use tokio::sync::oneshot;

fn with_reconnecting_delivery(core: &Core, service: &Service, verify: impl AsyncFnOnce()) {
    let store = core.registration();
    let credential = store.receiver_credential().unwrap();
    runtime::run(async {
        let power = ConnectivitySource::default();
        let mut connections = ConnectionLoop::new(power.subscribe());
        let host = SyntheticDisplay(core);
        let connection = credential.connect(service).await.unwrap();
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
            let mut verify = std::pin::pin!(verify());
            tokio::select! {
                () = connections.receive(connection, &host, queue, || credential.connect(service)) => verify.await,
                () = &mut verify => {}
            }
        }).await.unwrap();
        timeout(
            Duration::from_secs(5),
            worker.finish(std::future::pending()),
        )
        .await
        .unwrap();
    });
}

#[test]
fn delivery_controls_verify_identities_across_authenticated_socket_replacements() {
    use reconciliation::{BOTH, respond};

    let (_directory, core) = registered_core();
    two_senders(&core);
    let (listener, origin) = tls::listen("localhost");
    let service = Service::with_trusted_root(&origin, tls::TEST_CA).unwrap();
    let power = ConnectivitySource::new(Connectivity {
        suspended: true,
        ..Default::default()
    });
    let (refreshed, refresh) = oneshot::channel();
    let (mismatches, rejected) = oneshot::channel();
    let (remove, removing) = mpsc::channel();
    let (removed, removal) = oneshot::channel();
    let (revoke, revocation) = mpsc::channel();
    let peer = thread::spawn(move || {
        let tls = tls::acceptor();
        respond(&listener, &tls, "200 OK", BOTH);
        refreshed.send(()).unwrap();
        for frame in [
            r#"{"type":"pairing_removed","version":2,"pairingId":"removed-pairing","senderId":"fixture-sender"}"#,
            r#"{"type":"device_revoked","version":2,"receiverId":"other-receiver"}"#,
        ] {
            let mut socket = accept_delivery(&listener, &tls);
            respond(&listener, &tls, "200 OK", BOTH);
            if frame.contains("pairing_removed") {
                ACTIVE_SENDER.send_and_expect_receipt(&mut socket, 1, "before replacement");
            }
            socket.send(Message::text(frame)).unwrap();
            assert!(
                matches!(socket.read().unwrap(), Message::Close(Some(frame)) if frame.code == CloseCode::Protocol)
            );
        }
        let mut socket = accept_delivery(&listener, &tls);
        respond(&listener, &tls, "200 OK", BOTH);
        ACTIVE_SENDER.send_and_expect_receipt(&mut socket, 2, "after replacement");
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
    assert_eq!(
        core.start_reception(Some(service.clone()), &power, || Some(2), || None)
            .unwrap(),
        ReceptionStartup::Registered
    );
    assert_eq!(
        core.start_reception(Some(service), &power, || Some(2), || None)
            .unwrap(),
        ReceptionStartup::Registered
    );
    runtime::run(async {
        timeout(Duration::from_secs(13), async {
            refresh.await.unwrap();
            power.set_suspended(false);
            rejected.await.unwrap();
            let mut originals = Vec::new();
            while originals.len() < 2 {
                if let Some(Event::Original(message)) = core.next_event() {
                    originals.push(message.original.body);
                } else {
                    tokio::time::sleep(Duration::from_millis(5)).await;
                }
            }
            assert_eq!(originals, ["before replacement", "after replacement"]);
            assert_eq!(pairings(&core), ["fixture-pairing", "removed-pairing"]);
            assert!(store.receiver_credential().is_ok());
            remove.send(()).unwrap();
            removal.await.unwrap();
            assert_eq!(pairings(&core), ["fixture-pairing"]);
            assert!(store.receiver_credential().is_ok());
            revoke.send(()).unwrap();
            while core.snapshot().delivery != DeliveryStatus::Revoked {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
            assert!(store.receiver_revoked());
            assert!(pairings(&core).is_empty());
        })
        .await
        .unwrap();
    });
    core.stop();
    peer.join().unwrap();
    let restarted = tempfile::tempdir().unwrap();
    let path = store.path();
    fs::copy(path, restarted.path().join("registration.json")).unwrap();
    let journal = path.with_extension("cleanup.json");
    if journal.exists() {
        fs::copy(journal, restarted.path().join("registration.cleanup.json")).unwrap();
    }
    let reopened = Core::start(platform::storage(&restarted), true, || {}).unwrap();
    assert!(reopened.registration().receiver_revoked());
    assert!(pairings(&reopened).is_empty());
}

const ACTIVE_SENDER: DeliverySender = DeliverySender {
    receiver: "fixture-receiver",
    sender: "fixture-sender",
    pairing: "fixture-pairing",
    key: [7; 32],
};

const ADDED_SENDER: DeliverySender = DeliverySender {
    receiver: "fixture-receiver",
    sender: "new-sender",
    pairing: "new-pairing",
    key: [9; 32],
};

// The first delivery crosses the socket replacement and counts toward the 32-slot limit.
const HELD: std::ops::RangeInclusive<u8> = 10..=41;

#[test]
fn full_pending_add_queue_releases_in_order_across_socket_replacement() {
    let (directory, core) = registered_core();
    let store = core.registration();
    let failed = PairingReference {
        session_id: "failed-session",
        receiver_id: ADDED_SENDER.receiver,
        sender_id: ADDED_SENDER.sender,
        pairing_id: ADDED_SENDER.pairing,
    };
    let failed_guard = AddSenderGuard::new(store, failed.session_id);
    store
        .commit_provisional(&failed, &ADDED_SENDER.key, true)
        .unwrap();
    let (listener, origin) = tls::listen("localhost");
    let service = Service::with_trusted_root(&origin, tls::TEST_CA).unwrap();
    let (retry, retrying) = mpsc::channel();
    let (fill, filling) = mpsc::channel();
    let (promote, promoting) = mpsc::channel();
    let (stop, stopping) = mpsc::channel();
    let peer = thread::spawn(move || {
        let tls = tls::acceptor();
        let mut first = accept_delivery(&listener, &tls);
        ADDED_SENDER.send_and_expect_receipt(&mut first, 1, "discard-on-rollback");
        ACTIVE_SENDER.send_and_expect_receipt(&mut first, 2, "active-before-rollback");
        retrying.recv_timeout(Duration::from_secs(5)).unwrap();
        let first_held = *HELD.start();
        ADDED_SENDER.send_and_expect_receipt(&mut first, first_held, &format!("held-{first_held}"));
        first.close(None).unwrap();

        let mut second = accept_delivery(&listener, &tls);
        ACTIVE_SENDER.send_and_expect_receipt(&mut second, 3, "active-after-reconnect");
        filling.recv_timeout(Duration::from_secs(5)).unwrap();
        for sequence in HELD.skip(1) {
            ADDED_SENDER.send_and_expect_receipt(
                &mut second,
                sequence,
                &format!("held-{sequence}"),
            );
        }
        second.send(ADDED_SENDER.frame(42, "overflow")).unwrap();
        ACTIVE_SENDER.send_and_expect_receipt(&mut second, 4, "active-while-full");
        promoting.recv_timeout(Duration::from_secs(5)).unwrap();
        ADDED_SENDER.send_and_expect_receipt(&mut second, 43, "arrived-after-promotion");
        stopping.recv_timeout(Duration::from_secs(5)).unwrap();
    });
    with_reconnecting_delivery(&core, &service, async || {
        let original = async || {
            loop {
                if let Some(Event::Original(message)) = core.next_event() {
                    break message.original.body;
                }
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        };
        assert_eq!(original().await, "active-before-rollback");
        store
            .finish_add_sender(failed.session_id, failed.receiver_id, false)
            .unwrap();
        drop(failed_guard);
        let replacement = PairingReference {
            session_id: "retry-session",
            ..failed
        };
        let _guard = AddSenderGuard::new(store, replacement.session_id);
        store
            .commit_provisional(&replacement, &ADDED_SENDER.key, true)
            .unwrap();
        retry.send(()).unwrap();
        assert_eq!(original().await, "active-after-reconnect");
        fill.send(()).unwrap();
        assert_eq!(original().await, "active-while-full");
        assert_eq!(
            store
                .finish_add_sender(replacement.session_id, replacement.receiver_id, true)
                .unwrap()
                .as_deref(),
            Some(ADDED_SENDER.pairing),
        );
        promote.send(()).unwrap();
        for sequence in HELD {
            assert_eq!(original().await, format!("held-{sequence}"));
        }
        assert_eq!(original().await, "arrived-after-promotion");
    });
    stop.send(()).unwrap();
    peer.join().unwrap();
    assert!(std::iter::from_fn(|| core.next_event()).all(|event| matches!(event, Event::State(_))));
    assert!(!directory.path().join("diagnostics.log").exists());
}
