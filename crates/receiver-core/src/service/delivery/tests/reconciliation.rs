use std::{fs, io::Write, sync::mpsc, thread};

use super::*;
use crate::{
    Core, Storage,
    registration::RegistrationStore,
    service::tests::{socket, tls},
};
use tokio::sync::oneshot;

#[path = "../../../../tests/support/pairing_snapshot.rs"]
mod pairing_snapshot;

#[test]
fn a_snapshot_waiting_for_the_writer_keeps_pong_and_receipt_live_and_dies_with_the_socket() {
    let directory = tempfile::tempdir().unwrap();
    let store = RegistrationStore::from_storage(Storage {
        directory: directory.path().into(),
        protect: |bytes| Ok(bytes.to_vec()),
        unprotect: |bytes| Ok(zeroize::Zeroizing::new(bytes.to_vec())),
    });
    fs::write(
        store.path(),
        serde_json::json!({
            "version":4, "receiver_id":"receiver", "protected_receiver_token":[82],
            "active_pairings":{"pair":{"sender_id":"sender","protected_key":vec![7u8; 32]}}
        })
        .to_string(),
    )
    .unwrap();
    let core = Core::start_with_registration(store.clone(), true, || {}).unwrap();
    let credential = store.receiver_credential().unwrap();
    let (listener, origin) = tls::listen("localhost");
    let service = Service::with_trusted_root(&origin, tls::TEST_CA).unwrap();
    let (requested, request) = oneshot::channel();
    let (reply, replying) = mpsc::channel();
    let http = thread::spawn(move || {
        let stream = tls::acceptor()
            .accept(tls::accept_loopback(&listener))
            .unwrap();
        let mut stream = pairing_snapshot::read_query(stream, "R");
        requested.send(()).unwrap();
        replying.recv_timeout(WRITE_LIMIT).unwrap();
        stream
            .write_all(
                b"HTTP/1.1 200 OK\r\nContent-Length: 12\r\nConnection: close\r\n\r\n{\"items\":[]}",
            )
            .unwrap();
        stream.flush().unwrap();
    });
    let (entered, held) = mpsc::channel();
    let (release, released) = mpsc::channel();
    let writer = thread::spawn({
        let store = store.clone();
        move || {
            store
                .flush_cleanup_with(|_| {
                    entered.send(()).unwrap();
                    released.recv_timeout(WRITE_LIMIT * 2).unwrap();
                    Ok(())
                })
                .unwrap()
        }
    });
    held.recv_timeout(WRITE_LIMIT).unwrap();

    core.run(async {
        let mut worker = DeliveryWorker::default();
        let queue = worker.start_authenticated(
            &store, "receiver", Default::default(),
            OriginalTarget::Host(Arc::new(drop)), || None,
        );
        let (client, peer) = tokio::io::duplex(4096);
        let socket = WebSocketStream::from_raw_socket(client, Role::Client, None).await;
        let mut peer = WebSocketStream::from_raw_socket(peer, Role::Server, None).await;
        let mut transport = Transport::new(socket, &TestHost, queue);
        transport.reconciliation = Some((&service, &credential));
        let mut power = TestHost;
        {
            let mut running = std::pin::pin!(transport.run(&mut power));
            timeout(WRITE_LIMIT, async {
                tokio::select! {
                    loss = &mut running => panic!("connection ended early: {loss:?}"),
                    () = async {
                        request.await.unwrap();
                        while queue.reconciliation_jobs.lock().unwrap().try_join_next().is_none() {
                            tokio::task::yield_now().await;
                        }
                        reply.send(()).unwrap();
                        while queue.reconciliation_jobs.lock().unwrap().is_empty() {
                            tokio::task::yield_now().await;
                        }
                        peer.send(Message::Ping(vec![42].into())).await.unwrap();
                        assert_eq!(peer.next().await.unwrap().unwrap(), Message::Pong(vec![42].into()));
                        peer.send(fixtures::encrypted_original()).await.unwrap();
                        let receipt = peer.next().await.unwrap().unwrap();
                        assert_eq!(serde_json::from_str::<serde_json::Value>(receipt.to_text().unwrap()).unwrap()["messageId"], "fixture");
                        assert!(store.has_pairings().unwrap());
                    } => {}
                }
                peer.close(None).await.unwrap();
                assert_eq!(running.await.status, DeliveryStatus::Disconnected);
            }).await.unwrap();
        }
        release.send(()).unwrap();
        timeout(WRITE_LIMIT, worker.finish(std::future::pending())).await.unwrap();
    });
    writer.join().unwrap();
    http.join().unwrap();
    assert!(store.has_pairings().unwrap());
}
