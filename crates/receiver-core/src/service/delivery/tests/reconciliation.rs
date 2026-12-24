use std::{io::Write, sync::mpsc, thread};

use super::*;
use crate::{
    Core,
    registration::RegistrationStore,
    registration_fixture::{TOKEN, store_with},
    service::tests::{socket, tls},
};
use processing::ControlHost;
use tokio::sync::oneshot;

#[path = "../../../../tests/support/pairing_snapshot.rs"]
mod pairing_snapshot;

const SURVIVOR: &str = r#"{"items":[{"pairingId":"pair","senderId":"sender"}]}"#;
const OLDER_REPAIR: &str = r#"{"items":[{"pairingId":"pair","senderId":"sender"},{"pairingId":"remote-only","senderId":"removed-sender"}]}"#;

#[test]
fn a_snapshot_waiting_for_the_writer_keeps_pong_and_receipt_live_and_dies_with_the_socket() {
    held_snapshot(false);
}

#[test]
fn a_live_removal_for_an_unknown_pairing_supersedes_a_staged_repair() {
    held_snapshot(true);
}

fn held_snapshot(remove_unknown: bool) {
    let directory = tempfile::tempdir().unwrap();
    let mut store = store_with(&directory, |saved| {
        saved["active_pairings"]["pair"] = serde_json::json!({
            "sender_id":"sender", "protected_key":vec![7u8; 32]
        });
    });
    let (entered, entered_storage) = oneshot::channel();
    let (release, released) = mpsc::channel();
    let writer = if remove_unknown {
        let stage = Mutex::new(Some((entered, released)));
        store.before_repair_persist = Some(Arc::new(move || {
            if let Some((entered, released)) = stage.lock().unwrap().take() {
                entered.send(()).unwrap();
                released.recv_timeout(WRITE_LIMIT * 2).unwrap();
            }
        }));
        None
    } else {
        let entered = Mutex::new(Some(entered));
        store.before_reconcile = Some(Arc::new(move || {
            if let Some(entered) = entered.lock().unwrap().take() {
                entered.send(()).unwrap();
            }
        }));
        let (entered, held) = mpsc::channel();
        let store = store.clone();
        let writer = thread::spawn(move || {
            store
                .flush_cleanup_with(|_| {
                    entered.send(()).unwrap();
                    released.recv_timeout(WRITE_LIMIT * 2).unwrap();
                    Ok(())
                })
                .unwrap()
        });
        held.recv_timeout(WRITE_LIMIT).unwrap();
        Some(writer)
    };
    let core = Core::start_with_registration(store.clone(), true, || {}).unwrap();
    let credential = store.receiver_credential().unwrap();
    let (listener, origin) = tls::listen("localhost");
    let service = Service::with_trusted_root(&origin, tls::TEST_CA).unwrap();
    let (requested, request) = oneshot::channel();
    let (reply, replying) = mpsc::channel();
    let (retried, retry) = oneshot::channel();
    let (finish, finishing) = mpsc::channel();
    let (refreshed, refresh) = oneshot::channel();
    let http = thread::spawn(move || {
        let tls = tls::acceptor();
        let query = || {
            pairing_snapshot::read_query(
                tls.accept(tls::accept_loopback(&listener)).unwrap(),
                TOKEN,
            )
        };
        let stream = query();
        requested.send(()).unwrap();
        replying.recv_timeout(WRITE_LIMIT).unwrap();
        if remove_unknown {
            reply_with(stream, OLDER_REPAIR);
            let fresh = query();
            retried.send(()).unwrap();
            finishing.recv_timeout(WRITE_LIMIT).unwrap();
            reply_with(fresh, SURVIVOR);
            refreshed.send(()).unwrap();
        } else {
            reply_with(stream, r#"{"items":[]}"#);
        }
    });
    core.run(async {
        let mut worker = DeliveryWorker::default();
        let inbox = Arc::new(Mutex::new(Default::default()));
        let senders = store.watch_pairing_senders("receiver", &inbox).unwrap();
        let queue = worker.start_authenticated(
            &store, "receiver", inbox.clone(),
            OriginalTarget::Host(Arc::new(drop)), None, || None,
        );
        let host = ControlHost { core: &core, worker: &worker, senders, inbox };
        let (client, peer) = tokio::io::duplex(4096);
        let socket = WebSocketStream::from_raw_socket(client, Role::Client, None).await;
        let mut peer = WebSocketStream::from_raw_socket(peer, Role::Server, None).await;
        let mut transport = Transport::new(socket, &host, queue);
        transport.reconciliation = Some((&service, &credential));
        let mut power = TestHost;
        {
            let mut running = std::pin::pin!(transport.run(&mut power));
            timeout(WRITE_LIMIT, async {
                tokio::select! {
                    loss = &mut running => panic!("connection ended early: {loss:?}"),
                    () = async {
                        request.await.unwrap();
                        reply.send(()).unwrap();
                        entered_storage.await.unwrap();
                        if remove_unknown {
                            peer.send(Message::text(r#"{"type":"pairing_removed","version":2,"pairingId":"remote-only","senderId":"removed-sender"}"#)).await.unwrap();
                        }
                        peer.send(Message::Ping(vec![42].into())).await.unwrap();
                        assert_eq!(peer.next().await.unwrap().unwrap(), Message::Pong(vec![42].into()));
                        peer.send(fixtures::encrypted_original()).await.unwrap();
                        let receipt = peer.next().await.unwrap().unwrap();
                        assert_eq!(serde_json::from_str::<serde_json::Value>(receipt.to_text().unwrap()).unwrap()["messageId"], "fixture");
                        assert!(store.has_pairings().unwrap());
                        if remove_unknown {
                            release.send(()).unwrap();
                            retry.await.unwrap();
                            assert_only_survivor(&store);
                            finish.send(()).unwrap();
                            refresh.await.unwrap();
                        }
                    } => {}
                }
                peer.close(None).await.unwrap();
                assert_eq!(running.await.status, DeliveryStatus::Disconnected);
            }).await.unwrap();
        }
        if !remove_unknown {
            release.send(()).unwrap();
        }
        timeout(WRITE_LIMIT, worker.finish(std::future::pending())).await.unwrap();
    });
    if let Some(writer) = writer {
        writer.join().unwrap();
    }
    http.join().unwrap();
    drop(core);
    assert_only_survivor(&RegistrationStore::from_storage(store.storage().clone()));
}

fn assert_only_survivor(store: &RegistrationStore) {
    let pairings = store.snapshot().unwrap().pairings;
    assert_eq!(pairings.len(), 1);
    assert_eq!(pairings[0].pairing_id, "pair");
    assert!(!pairings[0].needs_repair);
}

#[cfg(windows)]
#[test]
fn an_immediate_upgrade_serves_delivery_while_a_startup_journal_delays_the_first_query() {
    use crate::registration::Cleanup;
    use std::{fs, io, os::windows::fs::OpenOptionsExt};

    let directory = tempfile::tempdir().unwrap();
    let store = store_with(&directory, |saved| {
        saved["active_pairings"] = serde_json::json!({
            "pair":{"sender_id":"sender","protected_key":vec![7u8; 32]},
            "removed":{"sender_id":"old-sender","protected_key":vec![8u8; 32]}
        });
    });
    let journal = store.path().with_extension("cleanup.json");
    fs::write(
        &journal,
        serde_json::to_vec(&[Cleanup::PairingRemoved {
            receiver_id: "receiver".into(),
            pairing_id: "removed".into(),
            sender_id: "old-sender".into(),
        }])
        .unwrap(),
    )
    .unwrap();
    let blocked = fs::OpenOptions::new()
        .read(true)
        .share_mode(1)
        .open(store.path())
        .unwrap();
    let core = Core::start_with_registration(store.clone(), true, || {}).unwrap();
    let credential = store.receiver_credential().unwrap();
    let (listener, origin) = tls::listen("localhost");
    let service = Service::with_trusted_root(&origin, tls::TEST_CA).unwrap();
    let (checked, check) = oneshot::channel();
    let (requested, request) = oneshot::channel();
    let (stop, stopped) = mpsc::channel();
    let peer = thread::spawn(move || {
        let tls = tls::acceptor();
        let delivery = tls.accept(tls::accept_loopback(&listener)).unwrap();
        let mut delivery = socket::accept_socket(delivery, "/v2/receiver/events", TOKEN);
        delivery.send(Message::Ping(vec![42].into())).unwrap();
        assert_eq!(delivery.read().unwrap(), Message::Pong(vec![42].into()));
        delivery.send(fixtures::encrypted_original()).unwrap();
        let receipt = delivery.read().unwrap();
        assert_eq!(
            serde_json::from_str::<serde_json::Value>(receipt.to_text().unwrap()).unwrap()["messageId"],
            "fixture"
        );
        let deadline = std::time::Instant::now() + Duration::from_millis(400);
        while std::time::Instant::now() < deadline {
            assert_eq!(
                listener.accept().unwrap_err().kind(),
                io::ErrorKind::WouldBlock
            );
            thread::sleep(Duration::from_millis(10));
        }
        assert!(journal.exists());
        checked.send(()).unwrap();
        let query = pairing_snapshot::read_query(
            tls.accept(tls::accept_loopback(&listener)).unwrap(),
            TOKEN,
        );
        assert!(!journal.exists());
        reply_with(query, SURVIVOR);
        requested.send(()).unwrap();
        stopped.recv_timeout(WRITE_LIMIT).unwrap();
    });
    core.run(async {
        let mut worker = DeliveryWorker::default();
        let queue = worker.start_authenticated(
            &store, "receiver", Default::default(),
            OriginalTarget::Host(Arc::new(drop)), None, || None,
        );
        let connectivity = ConnectivitySource::default();
        let mut connections = ConnectionLoop::new(connectivity.subscribe());
        timeout(WRITE_LIMIT * 2, async {
            tokio::select! {
                () = connections.receive_registered(&service, &credential, &TestHost, queue) => panic!("connection ended early"),
                () = async {
                    check.await.unwrap();
                    drop(blocked);
                    request.await.unwrap();
                    assert_only_survivor(&store);
                } => {}
            }
        }).await.unwrap();
        timeout(WRITE_LIMIT, worker.finish(std::future::pending())).await.unwrap();
    });
    stop.send(()).unwrap();
    peer.join().unwrap();
}

fn reply_with(mut stream: impl Write, body: &str) {
    write!(
        stream,
        "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    )
    .unwrap();
    stream.flush().unwrap();
}
