use super::*;
use crate::registration::{DeliveryRejection, PairingReference, RegistrationStore, pending_add};
use aes_gcm::{Aes256Gcm, KeyInit, Nonce, aead::Aead};
use base64::{Engine, engine::general_purpose::STANDARD};

#[tokio::test]
async fn ordered_worker_releases_held_deliveries_before_later_arrivals_for_that_pairing() {
    let directory = tempfile::tempdir().unwrap();
    let store = RegistrationStore::from_storage(crate::Storage {
        directory: directory.path().into(),
        protect: |_| unreachable!(),
        unprotect: |_| unreachable!(),
    });
    let reference = PairingReference {
        session_id: "session",
        receiver_id: "receiver",
        sender_id: "new-sender",
        pairing_id: "pending",
    };
    let guard = pending_add::AddSenderGuard::new(&store, reference.session_id);
    pending_add::track_pending_add(&store, &reference);
    let mut worker = DeliveryWorker::default();
    let (send, mut processed) = tokio::sync::mpsc::unbounded_channel();
    let queue = worker.start_ordered(&store, "receiver", move |arrival, _, envelope, _| {
        send.send((arrival.order, envelope.pairing_id.to_owned()))
            .unwrap();
        Err(DeliveryRejection::InvalidEnvelope)
    });
    let (client, peer) = tokio::io::duplex(4096);
    let socket = WebSocketStream::from_raw_socket(client, Role::Client, None).await;
    let mut peer = WebSocketStream::from_raw_socket(peer, Role::Server, None).await;
    let host = PendingHost(&store);
    let mut transport = Transport::new(socket, &host, queue);
    let mut state = TestHost;
    let frame = |id: &str, sender: &str, pairing: &str| {
        Message::text(serde_json::json!({
        "type":"delivery", "version":2, "receiverId":"receiver", "messageId":id,
        "senderId":sender, "pairingId":pairing, "cryptoVersion":1, "nonce":"fixture", "ciphertext":"fixture",
    }).to_string())
    };
    timeout(WRITE_LIMIT, async {
        tokio::select! {
            loss = transport.run(&mut state) => panic!("connection ended: {loss:?}"),
            () = async {
                peer.send(frame("held", "new-sender", "pending")).await.unwrap();
                assert_receipt(peer.next().await.unwrap().unwrap(), "held");
                peer.send(frame("active", "old-sender", "active")).await.unwrap();
                assert_receipt(peer.next().await.unwrap().unwrap(), "active");
                let (active_order, active) = processed.recv().await.unwrap();
                assert_eq!(active, "active");
                drop(guard);
                peer.send(frame("later", "new-sender", "pending")).await.unwrap();
                assert_receipt(peer.next().await.unwrap().unwrap(), "later");
                let (held_order, held) = processed.recv().await.unwrap();
                let (later_order, later) = processed.recv().await.unwrap();
                assert_eq!([held.as_str(), later.as_str()], ["pending", "pending"]);
                assert!(held_order < active_order && active_order < later_order);
            } => {}
        }
    })
    .await
    .unwrap();
    drop(transport);
    timeout(WRITE_LIMIT, worker.finish(async {})).await.unwrap();
}

struct PendingHost<'a>(&'a RegistrationStore);

impl DeliveryHost for PendingHost<'_> {
    fn unlocked_epoch(&self) -> Option<u64> {
        None
    }
    fn delivery_status(&self, _: DeliveryStatus) {}
    fn control(&self, _: &str, _: &str) -> Result<(), DeliveryStatus> {
        Err(DeliveryStatus::Protocol)
    }
    fn hold(&self, text: &str, sender_id: Option<&str>) -> bool {
        hold_pending_delivery(self.0, "receiver", text, sender_id)
    }
}

#[test]
fn delivery_controls_reject_mismatched_identities_without_cancelling_or_removing_pairings() {
    let directory = tempfile::tempdir().unwrap();
    let store = RegistrationStore::from_storage(crate::Storage {
        directory: directory.path().into(),
        protect: |_| unreachable!(),
        unprotect: |_| unreachable!(),
    });
    let saved = r#"{"version":4,"receiver_id":"receiver","active_pairings":{"pair":{"sender_id":"sender","protected_key":[1],"name":"Fixture"}}}"#;
    std::fs::write(store.path(), saved).unwrap();
    let senders = store.watch_pairing_senders("receiver").unwrap();
    let inbox = std::sync::Mutex::new(crate::delivery::Inbox::default());
    let worker = DeliveryWorker::default();
    for (kind, payload) in [
        (
            "pairing_removed",
            r#"{"type":"pairing_removed","version":2,"pairingId":"pair","senderId":"other"}"#,
        ),
        (
            "device_revoked",
            r#"{"type":"device_revoked","version":2,"receiverId":"other"}"#,
        ),
    ] {
        assert_eq!(
            worker.apply_control(&store, "receiver", Some(&senders), &inbox, kind, payload),
            Err(DeliveryStatus::Protocol)
        );
    }
    assert!(inbox.lock().unwrap().accepts("pair"));
    assert!(!worker.cancellation().is_cancelled());
    assert_eq!(std::fs::read_to_string(store.path()).unwrap(), saved);
}

struct ControlHost<'a> {
    core: &'a crate::Core,
    worker: &'a DeliveryWorker,
    senders: Arc<crate::registration::PairingSenders>,
    inbox: Arc<Mutex<crate::delivery::Inbox>>,
}

impl DeliveryHost for ControlHost<'_> {
    fn unlocked_epoch(&self) -> Option<u64> {
        Some(1)
    }
    fn delivery_status(&self, status: DeliveryStatus) {
        self.core
            .commands
            .submit(crate::Command::Delivery(status))
            .unwrap();
    }
    fn control(&self, kind: &str, text: &str) -> Result<(), DeliveryStatus> {
        self.worker.apply_control(
            self.core.registration(),
            "receiver",
            Some(&self.senders),
            &self.inbox,
            kind,
            text,
        )?;
        Ok(())
    }
    fn hold(&self, _: &str, _: Option<&str>) -> bool {
        false
    }
}

#[test]
fn removal_answers_ping_while_authentication_is_delayed_and_discards_the_original() {
    use std::sync::atomic::{AtomicUsize, Ordering};
    static KEY_READS: AtomicUsize = AtomicUsize::new(0);
    static LOOKUP: Mutex<()> = Mutex::new(());
    let directory = tempfile::tempdir().unwrap();
    std::fs::write(directory.path().join("registration.json"), serde_json::json!({
        "version":4,"receiver_id":"receiver","active_pairings":{"pair":{"sender_id":"sender","protected_key":vec![7u8;32],"name":"Fixture"}}
    }).to_string()).unwrap();
    let core = crate::Core::start(
        crate::Storage {
            directory: directory.path().into(),
            protect: |_| unreachable!(),
            unprotect: |bytes| {
                if KEY_READS.fetch_add(1, Ordering::SeqCst) > 0 {
                    drop(LOOKUP.lock().unwrap());
                }
                Ok(zeroize::Zeroizing::new(bytes.to_vec()))
            },
        },
        true,
        || {},
    )
    .unwrap();
    let held = LOOKUP.lock().unwrap();
    let mut worker = DeliveryWorker::default();
    let inbox = Arc::new(Mutex::new(crate::delivery::Inbox::default()));
    core.run(async {
        let senders = core.registration().watch_pairing_senders("receiver").unwrap();
        let queue = worker.start_authenticated(core.registration(), "receiver", inbox.clone(), OriginalTarget::Events(core.commands.clone()), || None);
        let (client, peer) = tokio::io::duplex(4096);
        let socket = WebSocketStream::from_raw_socket(client, Role::Client, None).await;
        let mut peer = WebSocketStream::from_raw_socket(peer, Role::Server, None).await;
        let mut state = TestHost;
        let (loss, ()) = {
            let host = ControlHost { core: &core, worker: &worker, senders, inbox: inbox.clone() };
            timeout(WRITE_LIMIT, async {
                tokio::join!(
                    async { Transport::new(socket, &host, queue).run(&mut state).await },
                    async {
                        let nonce = [3;12];
                        let plaintext = br#"{"type":"verification_message","smsText":"fixture-removed-content"}"#;
                        let ciphertext = Aes256Gcm::new((&[7;32]).into()).encrypt(&Nonce::from(nonce), plaintext.as_slice()).unwrap();
                        peer.send(Message::text(serde_json::json!({"type":"delivery","version":2,"receiverId":"receiver","senderId":"sender","pairingId":"pair","messageId":"fixture","cryptoVersion":1,"nonce":STANDARD.encode(nonce),"ciphertext":STANDARD.encode(ciphertext)}).to_string())).await.unwrap();
                        assert_receipt(peer.next().await.unwrap().unwrap(), "fixture");
                        while KEY_READS.load(Ordering::SeqCst) < 2 {
                            tokio::time::sleep(Duration::from_millis(5)).await;
                        }
                        while core.snapshot().delivery != DeliveryStatus::Ready {
                            tokio::time::sleep(Duration::from_millis(5)).await;
                        }
                        peer.send(Message::text(r#"{"type":"pairing_removed","version":2,"pairingId":"pair","senderId":"sender"}"#)).await.unwrap();
                        peer.send(Message::Ping(vec![17].into())).await.unwrap();
                        assert_eq!(timeout(Duration::from_secs(1), peer.next()).await.unwrap().unwrap().unwrap(),Message::Pong(vec![17].into()));
                        assert_eq!(core.snapshot().delivery, DeliveryStatus::Unregistered);
                        drop(held);
                        peer.send(Message::Close(None)).await.unwrap();
                    },
                )
            }).await.unwrap()
        };
        assert_eq!(loss.status, DeliveryStatus::Disconnected);
        timeout(WRITE_LIMIT, worker.finish(std::future::pending())).await.unwrap();
    });
    assert!(
        std::iter::from_fn(|| core.next_event())
            .all(|event| matches!(event, crate::Event::State(_)))
    );
    assert!(!inbox.lock().unwrap().accepts("pair"));
    assert!(!core.registration().has_pairings().unwrap());
    let diagnostic = std::fs::read_to_string(directory.path().join("diagnostics.log")).unwrap();
    assert!(diagnostic.ends_with(" PairingKeyUnavailable\n"));
    assert!(!diagnostic.contains("fixture-removed-content"));
}
