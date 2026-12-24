use super::*;

#[test]
fn recovery_reports_usable_local_keys_and_waits_for_both_participants() {
    for (sender_first, keep_key, foreign) in [
        (true, false, false),
        (false, true, false),
        (true, true, true),
    ] {
        let directory = tempfile::tempdir().unwrap();
        let core = Core::start(platform::storage(&directory), true, || {}).unwrap();
        let retained = if foreign { "foreign" } else { "retained" };
        std::fs::write(
            core.registration().path(),
            serde_json::to_vec(&json!({
                "version":5, "receiver_id":"receiver-1",
                "active_pairings":{
                    "lost":{"sender_id":"approving-sender","protected_key":[],"name":"Phone"},
                    (retained):{"sender_id":"other-sender","protected_key":
                        if keep_key { vec![55; 32] } else { vec![] }, "name":"Backup"}
                }
            }))
            .unwrap(),
        )
        .unwrap();
        let peer = Peer::new();
        thread::scope(|scope| {
            let worker = scope.spawn(|| {
                let mut result = None;
                runtime::run(async {
                    let claim = core
                        .pair(
                            &peer.service,
                            PairingTarget::RecoverReceiver,
                            std::future::pending::<()>(),
                            |_| {},
                        )
                        .await
                        .unwrap();
                    result = Some(claim.confirm(std::future::pending::<()>(), |_| {}).await);
                });
                result.unwrap()
            });
            let (mut session, mut events) = open_recovery(&peer);
            wait_for(&core, PairingStatus::Waiting { seconds: 300 });
            let qr = sender::decode_qr(&core.observe_pairing().unwrap().qr().unwrap().0);
            assert_eq!(qr["receiverId"], "receiver-1");
            assert_eq!(qr["sessionId"], "recovery");
            session["state"] = json!("awaiting_confirmation");
            session["senderId"] = json!("approving-sender");
            session["senderConfirmed"] = json!(sender_first);
            send_state(&mut events, &session);

            let mut request = BufReader::new(peer.accept());
            let (line, headers, body) = socket::read_request_parts(&mut request);
            assert_eq!(
                line,
                "POST /v2/pairing-sessions/recovery/complete HTTP/1.1\r\n"
            );
            assert!(
                headers
                    .iter()
                    .any(|h| h.eq_ignore_ascii_case("Authorization: Bearer recovery-b\r\n"))
            );
            let expected = if keep_key {
                json!({"keyConfirmation":"confirmed","retainedPairingIds":[retained]})
            } else {
                json!({"keyConfirmation":"not_available","retainedPairingIds":[]})
            };
            assert_eq!(serde_json::from_slice::<Value>(&body).unwrap(), expected);
            session["receiverConfirmed"] = json!(true);
            if sender_first {
                session["state"] = json!("credential_ready");
            }
            if foreign {
                send_state(&mut events, &session);
                respond(
                    request.get_mut(),
                    &json!({
                        "type":"about:blank", "title":"Validation failed", "status":422,
                        "code":"validation_failed", "requestId":"fixture", "detail":"Foreign Pairing"
                    }),
                    "422 Unprocessable Content",
                );
                peer.delete("recovery", "recovery-b")
                    .write_all(NO_CONTENT)
                    .unwrap();
                assert_eq!(worker.join().unwrap().err(), Some(PairingOutcome::Failed));
                assert!(
                    !core
                        .registration()
                        .path()
                        .with_extension("pending.json")
                        .exists()
                );
                return;
            }
            respond(request.get_mut(), &session, "200 OK");
            if !sender_first {
                events.send(Message::Ping(vec![7].into())).unwrap();
                assert_eq!(events.read().unwrap(), Message::Pong(vec![7].into()));
                assert!(!worker.is_finished());
                session["senderConfirmed"] = json!(true);
                session["state"] = json!("credential_ready");
                send_state(&mut events, &session);
            }
            let (session, _) = worker.join().unwrap().unwrap().unwrap();
            assert_eq!(session.receiver_id, "receiver-1");
            assert!(
                !core
                    .registration()
                    .path()
                    .with_extension("pending.json")
                    .exists()
            );
            assert_eq!(core.registration().snapshot().unwrap().pairings.len(), 2);
        });
    }
}

#[test]
fn recovery_rejects_a_reserved_pairing_id_on_both_channels() {
    for http_completion in [false, true] {
        let directory = tempfile::tempdir().unwrap();
        let core = Core::start(platform::storage(&directory), true, || {}).unwrap();
        std::fs::write(
            core.registration().path(),
            r#"{"version":5,"receiver_id":"receiver-1","active_pairings":{}}"#,
        )
        .unwrap();
        let peer = Peer::new();
        thread::scope(|scope| {
            let worker = scope.spawn(|| {
                let mut error = None;
                runtime::run(async {
                    error = match core
                        .pair(
                            &peer.service,
                            PairingTarget::RecoverReceiver,
                            std::future::pending::<()>(),
                            |_| {},
                        )
                        .await
                    {
                        Ok(claim) => claim
                            .confirm(std::future::pending::<()>(), |_| {})
                            .await
                            .err(),
                        Err(outcome) => Some(outcome),
                    };
                });
                error
            });
            let (mut session, mut events) = open_recovery(&peer);
            wait_for(&core, PairingStatus::Waiting { seconds: 300 });
            session["state"] = json!("awaiting_confirmation");
            session["senderId"] = json!("approving-sender");
            session["senderConfirmed"] = json!(true);
            if !http_completion {
                session["pairingId"] = json!("impossible");
            }
            send_state(&mut events, &session);
            if http_completion {
                let mut request = BufReader::new(peer.accept());
                assert_eq!(
                    socket::read_request_parts(&mut request).0,
                    "POST /v2/pairing-sessions/recovery/complete HTTP/1.1\r\n"
                );
                session["state"] = json!("credential_ready");
                session["pairingId"] = json!("impossible");
                session["receiverConfirmed"] = json!(true);
                respond(request.get_mut(), &session, "200 OK");
            }
            peer.delete("recovery", "recovery-b")
                .write_all(NO_CONTENT)
                .unwrap();
            assert_eq!(worker.join().unwrap(), Some(PairingOutcome::Failed));
            assert!(
                !core
                    .registration()
                    .path()
                    .with_extension("pending.json")
                    .exists()
            );
        });
    }
}

fn open_recovery(peer: &Peer) -> (Value, Socket) {
    let mut request = BufReader::new(peer.accept());
    let (line, headers, body) = socket::read_request_parts(&mut request);
    assert_eq!(line, "POST /v2/pairing-sessions HTTP/1.1\r\n");
    assert!(
        !headers
            .iter()
            .any(|h| h.to_lowercase().starts_with("authorization:"))
    );
    assert_eq!(
        serde_json::from_slice::<Value>(&body).unwrap(),
        json!({"mode":"recover_receiver","receiverId":"receiver-1"})
    );
    let session = json!({
        "sessionId":"recovery", "mode":"recover_receiver", "receiverId":"receiver-1",
        "state":"awaiting_authorization", "expiresAt":EXPIRY,
        "senderConfirmed":false, "receiverConfirmed":false
    });
    respond(
        request.get_mut(),
        &json!({
            "session":session, "pairingToken":"recovery-b", "pairingTokenExpiresAt":EXPIRY
        }),
        "201 Created",
    );
    drop(request);
    let events = peer.open("recovery", "recovery-b", &session);
    (session, events)
}

fn respond(connection: &mut Connection, body: &Value, status: &str) {
    let body = body.to_string();
    write!(connection, "HTTP/1.1 {status}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}", body.len()).unwrap();
}
