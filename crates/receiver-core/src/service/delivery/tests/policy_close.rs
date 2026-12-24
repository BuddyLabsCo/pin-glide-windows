use super::*;
use crate::{Core, Storage, registration::RegistrationStore};
use tokio_tungstenite::tungstenite::protocol::{CloseFrame, frame::coding::CloseCode};

#[test]
fn observed_policy_close_survives_shutdown_during_the_close_reply() {
    let directory = tempfile::tempdir().unwrap();
    let store = RegistrationStore::from_storage(Storage {
        directory: directory.path().into(),
        protect: |_| unreachable!(),
        unprotect: |bytes| Ok(zeroize::Zeroizing::new(bytes.to_vec())),
    });
    std::fs::write(store.path(), r#"{"version":4,"receiver_id":"receiver","protected_receiver_token":[114],"active_pairings":{}}"#).unwrap();
    let core = Core::start_with_registration(store.clone(), true, || {}).unwrap();
    let credential = store.receiver_credential().unwrap();
    core.run(async {
        let mut worker = DeliveryWorker::default();
        let queue = worker.start(None, None, |mut deliveries, _| async move {
            while deliveries.recv().await.is_some() {}
        });
        let cancel = worker.cancellation();
        let (client, peer) = tokio::io::duplex(4096);
        let (blocked, writing_reply) = tokio::sync::oneshot::channel();
        let client = DelayedWrite {
            stream: client,
            blocked: Some(blocked),
            delay: Box::pin(tokio::time::sleep(WRITE_LIMIT * 3)),
        };
        let socket = WebSocketStream::from_raw_socket(client, Role::Client, None).await;
        let mut peer = WebSocketStream::from_raw_socket(peer, Role::Server, None).await;
        peer.close(Some(CloseFrame {
            code: CloseCode::Policy,
            reason: "policy_violation".into(),
        }))
        .await
        .unwrap();
        let mut transport = Transport::new(socket, &TestHost, queue);
        transport.credential = credential.rejection();
        let mut power = TestHost;
        let (loss, ()) = timeout(WRITE_LIMIT / 2, async {
            tokio::join!(transport.run(&mut power), async {
                writing_reply.await.unwrap();
                cancel.cancel();
            })
        })
        .await
        .unwrap();
        assert_eq!(loss.status, DeliveryStatus::Disconnected);
        drop(transport);
        worker.finish(std::future::pending()).await;
    });
    drop(core);
    let restarted = Core::start_with_registration(store, true, || {}).unwrap();
    assert!(restarted.registration().receiver_credential().is_err());
    restarted.run(async {
        let service = Service::new("https://localhost:1").unwrap();
        assert!(matches!(
            credential.connect(&service).await,
            Err(SubscriptionError::CredentialUnavailable)
        ));
    });
}
