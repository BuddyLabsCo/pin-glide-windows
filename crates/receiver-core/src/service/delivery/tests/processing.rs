use super::*;
use crate::registration::{DeliveryRejection, PairingReference, RegistrationStore, pending_add};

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
    let queue = worker.start_ordered(
        &store,
        "receiver",
        (None, None),
        move |queued, _, envelope, _, _| {
            send.send((queued.arrival().order, envelope.pairing_id.to_owned()))
                .unwrap();
            Err(DeliveryRejection::InvalidEnvelope)
        },
    );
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

#[tokio::test]
async fn removing_a_pending_sender_releases_its_queue_while_confirmation_is_held() {
    let directory = tempfile::tempdir().unwrap();
    let store = RegistrationStore::from_storage(crate::Storage {
        directory: directory.path().into(),
        protect: |bytes| Ok(bytes.to_vec()),
        unprotect: |bytes| Ok(zeroize::Zeroizing::new(bytes.to_vec())),
    });
    let core = crate::Core::start_with_registration(store.clone(), true, || {}).unwrap();
    std::fs::write(store.path(), r#"{"version":4,"receiver_id":"receiver","protected_receiver_token":[1],"active_pairings":{"pair":{"sender_id":"sender","protected_key":[1]}}}"#).unwrap();
    let pending = |session_id, pairing_id, sender_id| PairingReference {
        session_id,
        receiver_id: "receiver",
        sender_id,
        pairing_id,
    };
    let old = pending("old-session", "old-pairing", "old-sender");
    let old_confirmation = pending_add::AddSenderGuard::new(&store, old.session_id);
    store.commit_provisional(&old, &[1; 32], true).unwrap();
    let mut worker = DeliveryWorker::default();
    let inbox = Arc::new(Mutex::new(Default::default()));
    let (send, mut observed) = tokio::sync::mpsc::unbounded_channel();
    let queue = worker.start_ordered(
        &store,
        "receiver",
        (None, None),
        move |_, _, envelope, _, _| {
            send.send(envelope.pairing_id.to_owned()).unwrap();
            Ok(())
        },
    );
    let host = ControlHost {
        core: &core,
        worker: &worker,
        senders: store.watch_pairing_senders("receiver", &inbox).unwrap(),
        inbox,
    };
    let (client, peer) = tokio::io::duplex(4096);
    let socket = WebSocketStream::from_raw_socket(client, Role::Client, None).await;
    let mut peer = WebSocketStream::from_raw_socket(peer, Role::Server, None).await;
    let mut power = TestHost;
    let delivery = |id, pairing, sender| {
        Message::text(serde_json::json!({
        "type":"delivery", "version":2, "receiverId":"receiver", "messageId":id,
        "senderId":sender, "pairingId":pairing, "cryptoVersion":1, "nonce":"fixture", "ciphertext":"fixture",
    }).to_string())
    };
    timeout(WRITE_LIMIT, async {
        tokio::select! {
            loss = async { Transport::new(socket, &host, queue).run(&mut power).await } => panic!("connection ended: {loss:?}"),
            () = async {
                for _ in 0..super::super::MAX_HELD_DELIVERIES {
                    peer.send(delivery("held", "old-pairing", "old-sender")).await.unwrap();
                    assert_receipt(peer.next().await.unwrap().unwrap(), "held");
                }
                peer.send(delivery("before", "pair", "sender")).await.unwrap();
                assert_receipt(peer.next().await.unwrap().unwrap(), "before");
                assert_eq!(observed.recv().await.unwrap(), "pair");
                peer.send(Message::text(r#"{"type":"pairing_removed","version":2,"pairingId":"old-pairing","senderId":"old-sender"}"#)).await.unwrap();
                old_confirmation.retired().await;
                peer.send(delivery("after", "pair", "sender")).await.unwrap();
                assert_receipt(peer.next().await.unwrap().unwrap(), "after");
                assert_eq!(observed.recv().await.unwrap(), "pair");
                assert!(observed.try_recv().is_err());
                assert_eq!(queue.hold_capacity.available_permits(), super::super::MAX_HELD_DELIVERIES);
                let replacement = pending("next-session", "next-pairing", "next-sender");
                let _next_confirmation = pending_add::AddSenderGuard::new(&store, replacement.session_id);
                store.commit_provisional(&replacement, &[2; 32], true).unwrap();
                peer.send(delivery("new", "next-pairing", "next-sender")).await.unwrap();
                assert_receipt(peer.next().await.unwrap().unwrap(), "new");
                drop(_next_confirmation);
            } => {}
        }
    }).await.unwrap();
    drop(old_confirmation);
    timeout(WRITE_LIMIT, worker.finish(std::future::pending()))
        .await
        .unwrap();
    tokio::task::spawn_blocking(move || drop(core))
        .await
        .unwrap();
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
    for recovery_refresh_pending in [false, true] {
        verify_delivery_control_identities(recovery_refresh_pending);
    }
}

fn verify_delivery_control_identities(recovery_refresh_pending: bool) {
    let directory = tempfile::tempdir().unwrap();
    let store = RegistrationStore::from_storage(crate::Storage {
        directory: directory.path().into(),
        protect: |_| unreachable!(),
        unprotect: |_| unreachable!(),
    });
    let saved = serde_json::json!({
        "version":6, "receiver_id":"receiver", "recovery_refresh_pending":recovery_refresh_pending,
        "active_pairings":{"pair":{"sender_id":"sender","protected_key":[1],"name":"Fixture"}}
    })
    .to_string();
    std::fs::write(store.path(), &saved).unwrap();
    let inbox = Arc::new(Mutex::new(crate::delivery::Inbox::default()));
    let senders = store.watch_pairing_senders("receiver", &inbox).unwrap();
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

    assert_eq!(
        senders.matches("pair", "sender").unwrap(),
        (!recovery_refresh_pending).then_some(true)
    );
    let removal =
        r#"{"type":"pairing_removed","version":2,"pairingId":"pair","senderId":"sender"}"#;
    assert_eq!(
        worker.apply_control(
            &store,
            "receiver",
            Some(&senders),
            &inbox,
            "pairing_removed",
            removal
        ),
        Ok(true)
    );
    assert!(!inbox.lock().unwrap().accepts("pair"));
}

pub(super) struct ControlHost<'a> {
    pub(super) core: &'a crate::Core,
    pub(super) worker: &'a DeliveryWorker,
    pub(super) senders: Arc<crate::registration::PairingSenders>,
    pub(super) inbox: Arc<Mutex<crate::delivery::Inbox>>,
}

#[test]
fn a_second_removal_and_pong_do_not_wait_for_journal_deletion() {
    use crate::registration::Cleanup;

    let directory = tempfile::tempdir().unwrap();
    let store = RegistrationStore::from_storage(crate::Storage {
        directory: directory.path().into(),
        protect: |_| unreachable!(),
        unprotect: |bytes| Ok(zeroize::Zeroizing::new(bytes.to_vec())),
    });
    std::fs::write(store.path(), r#"{"version":4,"receiver_id":"receiver","active_pairings":{"first":{"sender_id":"one","protected_key":[1]},"second":{"sender_id":"two","protected_key":[2]}}}"#).unwrap();
    let core = crate::Core::start_with_registration(store.clone(), true, || {}).unwrap();
    std::fs::write(
        store.path().with_extension("cleanup.json"),
        serde_json::to_vec(&[Cleanup::PairingRemoved {
            receiver_id: "receiver".into(),
            pairing_id: "first".into(),
            sender_id: "one".into(),
        }])
        .unwrap(),
    )
    .unwrap();
    let (deleting, delete_started) = std::sync::mpsc::channel();
    let (release, released) = std::sync::mpsc::channel();
    let cleanup = std::thread::spawn({
        let store = store.clone();
        move || {
            store
                .flush_cleanup_with(|path| {
                    deleting.send(()).unwrap();
                    let _ = released.recv_timeout(WRITE_LIMIT);
                    std::fs::remove_file(path)
                })
                .unwrap()
        }
    });
    delete_started.recv_timeout(WRITE_LIMIT).unwrap();

    let worker = DeliveryWorker::default();
    let inbox = Arc::new(Mutex::new(Default::default()));
    let senders = store.watch_pairing_senders("receiver", &inbox).unwrap();
    core.run(async {
        let (queue, _deliveries) = DeliveryQueue::channel();
        let host = ControlHost { core: &core, worker: &worker, senders, inbox: inbox.clone() };
        let (client, peer) = tokio::io::duplex(4096);
        let socket = WebSocketStream::from_raw_socket(client, Role::Client, None).await;
        let mut peer = WebSocketStream::from_raw_socket(peer, Role::Server, None).await;
        let mut transport = Transport::new(socket, &host, &queue);
        let mut power = TestHost;
        timeout(WRITE_LIMIT / 2, async {
            tokio::select! {
                loss = transport.run(&mut power) => panic!("connection ended: {loss:?}"),
                () = async {
                    peer.send(Message::text(r#"{"type":"pairing_removed","version":2,"pairingId":"second","senderId":"two"}"#)).await.unwrap();
                    peer.send(Message::Ping(vec![27].into())).await.unwrap();
                    assert_eq!(peer.next().await.unwrap().unwrap(), Message::Pong(vec![27].into()));
                    assert!(!inbox.lock().unwrap().accepts("second"));
                    assert!(store.snapshot().unwrap().pairings.is_empty());
                    release.send(()).unwrap();
                } => {}
            }
        }).await.unwrap();
    });
    cleanup.join().unwrap();
    drop(core);
    let reopened = crate::Core::start_with_registration(store, true, || {}).unwrap();
    assert!(
        reopened
            .registration()
            .snapshot()
            .unwrap()
            .pairings
            .is_empty()
    );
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
    fn hold(&self, text: &str, sender: Option<&str>) -> bool {
        hold_pending_delivery(self.core.registration(), "receiver", text, sender)
    }
}

#[test]
fn removal_answers_ping_while_authentication_is_delayed_and_discards_the_original() {
    let fixtures::PausedAuthentication {
        directory,
        core,
        entered,
        release,
    } = fixtures::PausedAuthentication::new();
    let mut worker = DeliveryWorker::default();
    let inbox = Arc::new(Mutex::new(crate::delivery::Inbox::default()));
    core.run(async {
        let senders = core.registration().watch_pairing_senders("receiver", &inbox).unwrap();
        let queue = worker.start_authenticated(core.registration(), "receiver", inbox.clone(), OriginalTarget::Events(core.commands.clone()), None, || None);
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
                        peer.send(fixtures::encrypted_original()).await.unwrap();
                        assert_receipt(peer.next().await.unwrap().unwrap(), "fixture");
                        entered.await.unwrap();
                        while core.snapshot().delivery != DeliveryStatus::Ready {
                            tokio::time::sleep(Duration::from_millis(5)).await;
                        }
                        peer.send(Message::text(r#"{"type":"pairing_removed","version":2,"pairingId":"pair","senderId":"sender"}"#)).await.unwrap();
                        peer.send(Message::Ping(vec![17].into())).await.unwrap();
                        assert_eq!(timeout(Duration::from_secs(1), peer.next()).await.unwrap().unwrap().unwrap(),Message::Pong(vec![17].into()));
                        assert_eq!(core.snapshot().delivery, DeliveryStatus::Unregistered);
                        release.send(()).unwrap();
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
