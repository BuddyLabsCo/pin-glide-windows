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
    for (status, code, expected) in [
        (
            "401 Unauthorized",
            "credential_invalid",
            PairingOutcome::Failed,
        ),
        (
            "409 Conflict",
            "operation_superseded",
            PairingOutcome::Superseded,
        ),
        (
            "410 Gone",
            "pairing_session_expired",
            PairingOutcome::Expired,
        ),
        ("410 Gone", "pairing_session_closed", PairingOutcome::Failed),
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
                |mut connection, events, mut session| {
                    session["state"] = json!("credential_ready");
                    session["receiverConfirmed"] = json!(true);
                    session["senderConfirmed"] = json!(true);
                    if !report_first {
                        send_state(events, &session);
                    }
                    let body = json!({
                        "type":format!("/problems/{code}"),
                        "status":status[..3].parse::<u16>().unwrap(),
                        "code":code,
                        "title":"Rejected",
                        "detail":"Fixture rejection",
                        "requestId":"fixture"
                    })
                    .to_string();
                    write!(connection,"HTTP/1.1 {status}\r\nContent-Type: application/problem+json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",body.len()).unwrap();
                    connection.flush().unwrap();
                    if report_first {
                        send_state(events, &session);
                    }
                },
            );
            assert_eq!(actual, expected, "{status}, report first: {report_first}");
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
fn a_canceled_add_sender_releases_held_deliveries_before_session_delete_finishes() {
    use receiver_core::service::delivery::hold_pending_delivery;

    let directory = tempfile::tempdir().unwrap();
    let storage = platform::storage(&directory);
    let saved = json!({
        "version":4, "receiver_id":"receiver-1", "active_pairings":{},
        "protected_receiver_token": (storage.protect)(b"receiver-r").unwrap(),
    });
    std::fs::write(
        directory.path().join("registration.json"),
        saved.to_string(),
    )
    .unwrap();
    let core = Core::start(storage, true, || {}).unwrap();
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
        core.commands.submit(Command::CancelPairing).unwrap();
        let mut deletion = peer.delete("old", "restricted-old");
        assert!(
            !held(),
            "a canceled association must release deliveries before DELETE completes"
        );
        assert_eq!(
            serde_json::from_slice::<Value>(&std::fs::read(core.registration().path()).unwrap())
                .unwrap()["provisional_pairing"],
            Value::Null
        );
        deletion.write_all(NO_CONTENT).unwrap();
        worker.join().unwrap();
    });
}
