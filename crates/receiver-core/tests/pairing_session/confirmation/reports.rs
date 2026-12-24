use super::*;

#[test]
fn transport_loss_after_the_receiver_report_uses_the_matching_ready_state() {
    let directory = tempfile::tempdir().unwrap();
    let core = Core::start(platform::storage(&directory), true, || {}).unwrap();
    let peer = Peer::new();
    let expected = PairingOutcome::KeyConfirmed(SessionState::CredentialReady);
    let actual = report(
        &core,
        &peer,
        peer.claim(&core, EXPIRY),
        expected,
        |connection, events, mut session| {
            drop(connection);
            session["state"] = json!("credential_ready");
            session["receiverConfirmed"] = json!(true);
            session["senderConfirmed"] = json!(true);
            send_state(events, &session);
        },
    );
    assert_eq!(actual, expected);
}

#[test]
fn rejected_reports_discard_the_staged_key_in_both_transport_orders() {
    for (status, code, truncated, expected) in [
        (
            "401 Unauthorized",
            "credential_invalid",
            false,
            PairingOutcome::Failed,
        ),
        (
            "409 Conflict",
            "operation_superseded",
            false,
            PairingOutcome::Superseded,
        ),
        (
            "409 Conflict",
            "operation_superseded",
            true,
            PairingOutcome::Failed,
        ),
        (
            "410 Gone",
            "pairing_session_expired",
            false,
            PairingOutcome::Expired,
        ),
        (
            "410 Gone",
            "pairing_session_closed",
            false,
            PairingOutcome::Failed,
        ),
    ] {
        for report_first in [false, true] {
            let directory = tempfile::tempdir().unwrap();
            let core = Core::start(platform::storage(&directory), true, || {}).unwrap();
            let peer = Peer::new();
            let actual = report(
                &core,
                &peer,
                peer.claim(&core, EXPIRY),
                expected,
                |connection, events, mut session| {
                    session["state"] = json!("credential_ready");
                    session["receiverConfirmed"] = json!(true);
                    session["senderConfirmed"] = json!(true);
                    if !report_first {
                        send_state(events, &session);
                    }
                    write_rejection(connection, status, code, truncated);
                    if report_first {
                        send_state(events, &session);
                    }
                },
            );
            assert_eq!(
                actual, expected,
                "{status}, truncated: {truncated}, report first: {report_first}"
            );
            assert!(
                !core
                    .registration()
                    .path()
                    .with_extension("pending.json")
                    .exists()
            );
        }
    }
}

#[test]
fn a_removed_add_sender_discards_held_delivery_before_session_delete_finishes() {
    verify_add_sender_retirement(true);
}

#[test]
fn a_canceled_add_sender_discards_held_delivery_before_session_delete_finishes() {
    verify_add_sender_retirement(false);
}

fn verify_add_sender_retirement(remote_removal: bool) {
    use crate::delivery_sender::DeliverySender;
    use receiver_core::service::delivery::{
        ConnectivitySource, DeliveryHost, DeliveryWorker, OriginalTarget,
    };

    struct Display;
    impl DeliveryHost for Display {
        fn unlocked_epoch(&self) -> Option<u64> {
            Some(0)
        }

        fn delivery_status(&self, _: receiver_core::DeliveryStatus) {}
    }

    let directory = tempfile::tempdir().unwrap();
    let core = registered_core(&directory);
    let peer = Peer::new();
    let credential = core.registration().receiver_credential().unwrap();
    let ClaimFixture {
        claim,
        mut events,
        qr,
        ..
    } = peer.claim_for(&core, EXPIRY, PairingTarget::AddSender(&credential));
    thread::scope(|scope| {
        let delivery = scope.spawn(|| {
            runtime::run(async {
                let connection = credential.connect(&peer.service).await.unwrap();
                let mut worker = DeliveryWorker::default();
                let cancellation = worker.cancellation();
                let queue = worker.start_authenticated(
                    core.registration(),
                    credential.receiver_id(),
                    Default::default(),
                    OriginalTarget::Events(core.commands.clone()),
                    None,
                    || None,
                );
                let power = ConnectivitySource::default();
                let loss = tokio::time::timeout(
                    Duration::from_secs(10),
                    connection.run(&Display, &mut power.subscribe(), queue),
                )
                .await
                .unwrap();
                assert_eq!(loss.status, receiver_core::DeliveryStatus::Disconnected);
                tokio::time::timeout(
                    Duration::from_secs(3),
                    worker.finish(std::future::pending()),
                )
                .await
                .expect("held Delivery did not drain before the DELETE response");
                assert!(!cancellation.is_cancelled());
            });
        });
        let mut delivery_socket =
            socket::accept_socket(peer.accept(), "/v2/receiver/events", "receiver-r");
        let worker = scope.spawn(|| {
            runtime::run(async {
                assert_eq!(
                    confirmation_failure(claim).await,
                    Some(PairingOutcome::Canceled)
                );
            });
        });
        let key = sender::sender_handshake(&mut events, &qr);
        let _report = accept_report(&peer);
        assert_provisional(&core, &key);
        DeliverySender {
            receiver: "receiver-1",
            sender: "sender-1",
            pairing: "pairing-1",
            key,
        }
        .send_and_expect_receipt(&mut delivery_socket, 1, "Discarded message");
        if remote_removal {
            send_event(
                &mut delivery_socket,
                json!({
                    "type":"pairing_removed","version":2,"pairingId":"pairing-1","senderId":"sender-1"
                }),
            );
        } else {
            core.commands.submit(Command::CancelPairing).unwrap();
        }
        let mut deletion = peer.delete("old", "restricted-old");
        assert!(
            core.registration()
                .finish_add_sender("old", "receiver-1", true)
                .is_err()
        );
        delivery_socket.close(None).unwrap();
        delivery.join().unwrap();
        assert!(
            !worker.is_finished(),
            "Pairing confirmation finished before the Delivery drain was verified"
        );
        assert!(!directory.path().join("diagnostics.log").exists());
        assert!(
            std::iter::from_fn(|| core.next_event()).all(|event| matches!(event, Event::State(_)))
        );
        deletion.write_all(NO_CONTENT).unwrap();
        worker.join().unwrap();
    });
}

#[test]
fn aborting_add_sender_confirmation_retires_its_staged_key_and_sender_index() {
    let directory = tempfile::tempdir().unwrap();
    let core = registered_core(&directory);
    let store = core.registration();
    let inbox = Arc::new(std::sync::Mutex::new(Default::default()));
    let senders = store.watch_pairing_senders("receiver-1", &inbox).unwrap();
    let peer = Peer::new();
    let credential = store.receiver_credential().unwrap();
    let ClaimFixture {
        claim,
        mut events,
        qr,
        ..
    } = peer.claim_for(&core, EXPIRY, PairingTarget::AddSender(&credential));

    thread::scope(|scope| {
        let (abort, requested) = tokio::sync::oneshot::channel();
        let worker = scope.spawn(move || {
            runtime::run(async {
                let task = tokio::spawn(claim.confirm(std::future::pending::<()>(), |_| {}));
                requested.await.unwrap();
                task.abort();
                assert!(matches!(task.await, Err(error) if error.is_cancelled()));
            });
        });
        let key = sender::sender_handshake(&mut events, &qr);
        let _report = accept_report(&peer);
        assert_provisional(&core, &key);
        assert_eq!(
            senders.matches("pairing-1", "sender-1").unwrap(),
            Some(true)
        );
        abort.send(()).unwrap();
        worker.join().unwrap();
        peer.delete("old", "restricted-old")
            .write_all(NO_CONTENT)
            .unwrap();
    });
    wait_for(&core, PairingStatus::Finished(PairingOutcome::Canceled));
    let saved: Value = serde_json::from_slice(&std::fs::read(store.path()).unwrap()).unwrap();
    assert!(saved["provisional_pairing"].is_null());
    assert_eq!(senders.matches("pairing-1", "sender-1").unwrap(), None);
}
