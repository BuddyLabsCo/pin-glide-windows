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
fn a_removed_add_sender_releases_held_deliveries_before_session_delete_finishes() {
    verify_add_sender_release(true);
}

#[test]
fn a_canceled_add_sender_releases_held_deliveries_before_session_delete_finishes() {
    verify_add_sender_release(false);
}

fn verify_add_sender_release(remote_removal: bool) {
    use receiver_core::service::delivery::{DeliveryWorker, hold_pending_delivery};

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
    let held = || {
        hold_pending_delivery(
            core.registration(),
            "receiver-1",
            r#"{"receiverId":"receiver-1","pairingId":"pairing-1"}"#,
            Some("sender-1"),
        )
    };
    thread::scope(|scope| {
        let worker = scope.spawn(|| {
            core.run(async {
                assert_eq!(
                    claim.confirm(std::future::pending::<()>()).await.err(),
                    Some(PairingOutcome::Canceled)
                );
            });
        });
        sender::sender_handshake(&mut events, &qr);
        let _report = accept_report(&peer);
        assert!(held());
        if remote_removal {
            let inbox = std::sync::Arc::new(std::sync::Mutex::new(Default::default()));
            let senders = core
                .registration()
                .watch_pairing_senders("receiver-1", &inbox)
                .unwrap();
            assert_eq!(DeliveryWorker::default().apply_control(
                core.registration(), "receiver-1", Some(&senders), &inbox, "pairing_removed",
                r#"{"type":"pairing_removed","version":2,"pairingId":"pairing-1","senderId":"sender-1"}"#,
            ), Ok(true));
            assert!(!held());
        } else {
            core.commands.submit(Command::CancelPairing).unwrap();
        }
        let mut deletion = peer.delete("old", "restricted-old");
        assert!(
            !held(),
            "a canceled association must release deliveries before DELETE completes"
        );
        assert!(
            core.registration()
                .finish_add_sender("old", "receiver-1", true)
                .is_err()
        );
        deletion.write_all(NO_CONTENT).unwrap();
        worker.join().unwrap();
    });
}
