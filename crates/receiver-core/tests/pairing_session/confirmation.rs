use super::*;

fn report(
    core: &Core,
    peer: &Peer,
    ClaimFixture {
        claim,
        mut events,
        session,
        qr,
    }: ClaimFixture,
    expected: PairingOutcome,
    respond: impl FnOnce(Connection, &mut Socket, Value),
) -> PairingOutcome {
    thread::scope(|scope| {
        let result = scope.spawn(|| {
            let mut outcome = None;
            runtime::run(async {
                outcome = Some(
                    match claim.confirm(std::future::pending::<()>(), |_| {}).await {
                        Ok(Some(_)) => {
                            assert_eq!(core.snapshot().pairing, Some(PairingStatus::Registering));
                            PairingOutcome::KeyConfirmed(SessionState::CredentialReady)
                        }
                        Ok(None) => PairingOutcome::KeyConfirmed(SessionState::Completed),
                        Err(result) => result,
                    },
                );
            });
            outcome.unwrap()
        });
        let key = sender::sender_handshake(&mut events, &qr);
        let connection = accept_report(peer);
        assert_provisional(core, &key);
        respond(connection, &mut events, session);
        if expected == PairingOutcome::Failed {
            peer.delete("old", "restricted-old")
                .write_all(NO_CONTENT)
                .unwrap();
        }
        result.join().unwrap()
    })
}

pub(super) fn accept_report(peer: &Peer) -> Connection {
    let mut request = BufReader::new(peer.accept());
    let (line, headers, body) = socket::read_request_parts(&mut request);
    assert_eq!(line, "POST /v2/pairing-sessions/old/complete HTTP/1.1\r\n");
    assert!(
        headers
            .iter()
            .any(|h| h.eq_ignore_ascii_case("Authorization: Bearer restricted-old\r\n"))
    );
    assert_eq!(
        serde_json::from_slice::<Value>(&body).unwrap(),
        json!({"keyConfirmation":"confirmed"})
    );
    request.into_inner()
}

pub(super) fn assert_provisional(core: &Core, key: &[u8; 32]) {
    let path = core.registration().path();
    let staged_path = if path.with_extension("pending.json").exists() {
        path.with_extension("pending.json")
    } else {
        path.to_owned()
    };
    let staged: Value = serde_json::from_slice(&std::fs::read(staged_path).unwrap()).unwrap();
    let provisional = &staged["provisional_pairing"];
    assert_eq!(provisional["session_id"], "old");
    assert_eq!(provisional["sender_id"], "sender-1");
    assert_eq!(provisional["pairing_id"], "pairing-1");
    assert_eq!(provisional["receiver_id"], "receiver-1");
    let protected: Vec<u8> = serde_json::from_value(provisional["protected_key"].clone()).unwrap();
    assert_eq!(
        (core.storage().unprotect)(&protected).unwrap().as_slice(),
        key
    );
}

#[test]
fn credential_ready_must_match_the_session_deadline_before_confirmation() {
    for (expiry, expected) in [
        ("malformed", PairingOutcome::Failed),
        ("2099-01-01T00:05:01Z", PairingOutcome::Failed),
        (
            EXPIRY,
            PairingOutcome::KeyConfirmed(SessionState::CredentialReady),
        ),
    ] {
        let directory = tempfile::tempdir().unwrap();
        let core = Core::start(platform::storage(&directory), true, || {}).unwrap();
        let peer = Peer::new();
        let actual = report(
            &core,
            &peer,
            peer.claim(&core, EXPIRY),
            expected,
            |mut connection, events, mut session| {
                session["receiverConfirmed"] = json!(true);
                write_snapshot(&mut connection, &session).unwrap();
                let ready = json!({
                    "type":"credential_ready","version":2,"expiresAt":expiry,
                    "sessionId":"old","receiverId":"receiver-1"
                });
                events.send(Message::text(ready.to_string())).unwrap();
                session["state"] = json!("credential_ready");
                session["senderConfirmed"] = json!(true);
                let state = json!({"type":"pairing_state","version":2,"session":session});
                let _ = events.send(Message::text(state.to_string()));
            },
        );
        assert_eq!(actual, expected);
    }
}

fn registered_core(directory: &tempfile::TempDir) -> Core {
    let storage = platform::storage(directory);
    let saved = json!({
        "version": 4, "receiver_id": "receiver-1", "active_pairings": {},
        "protected_receiver_token": (storage.protect)(b"receiver-r").unwrap(),
    });
    std::fs::write(
        directory.path().join("registration.json"),
        saved.to_string(),
    )
    .unwrap();
    Core::start(storage, true, || {}).unwrap()
}

#[test]
fn add_sender_completion_callback_can_observe_the_committed_snapshot() {
    let directory = tempfile::tempdir().unwrap();
    let core = Arc::new(registered_core(&directory));
    let peer = Peer::new();
    let credential = core.registration().receiver_credential().unwrap();
    let ClaimFixture {
        claim,
        mut events,
        mut session,
        qr,
    } = peer.claim_for(&core, EXPIRY, PairingTarget::AddSender(&credential));
    let observer = Arc::clone(&core);
    let (done, finished) = mpsc::channel();
    let worker = thread::spawn(move || {
        runtime::run(async {
            let completion = claim.confirm(std::future::pending::<()>(), move |id| {
                assert_eq!(id, "pairing-1");
                assert_eq!(
                    observer.snapshot().pairing,
                    Some(PairingStatus::Finished(PairingOutcome::KeyConfirmed(
                        SessionState::Completed
                    )))
                );
                assert_eq!(
                    observer.registration().snapshot().unwrap().pairings[0].pairing_id,
                    id
                );
                done.send(id.to_owned()).unwrap();
            });
            let result = tokio::spawn(completion).await.unwrap();
            assert!(matches!(result, Ok(None)));
        });
    });
    sender::sender_handshake(&mut events, &qr);
    let mut request = accept_report(&peer);
    session["receiverConfirmed"] = json!(true);
    session["senderConfirmed"] = json!(true);
    session["state"] = json!("completed");
    write_snapshot(&mut request, &session).unwrap();
    assert_eq!(
        finished
            .recv_timeout(Duration::from_secs(5))
            .expect("completion callback returned"),
        "pairing-1"
    );
    worker.join().unwrap();
}

#[test]
fn add_sender_uses_the_saved_credential_and_preserves_http_supersession_on_a_quiet_channel() {
    let directory = tempfile::tempdir().unwrap();
    let core = registered_core(&directory);
    let peer = Peer::new();
    let credential = core.registration().receiver_credential().unwrap();
    let target = PairingTarget::AddSender(&credential);
    let actual = report(
        &core,
        &peer,
        peer.claim_for(&core, EXPIRY, target),
        PairingOutcome::Superseded,
        |connection, _, _| {
            write_rejection(connection, "409 Conflict", "operation_superseded", false);
        },
    );
    assert_eq!(actual, PairingOutcome::Superseded);
}

fn write_rejection(mut connection: Connection, status: &str, code: &str, truncated: bool) {
    let body = json!({
        "type":format!("/problems/{code}"),
        "status":status[..3].parse::<u16>().unwrap(),
        "code":code,
        "title":"Rejected",
        "detail":"Fixture rejection",
        "requestId":"fixture"
    })
    .to_string();
    write!(connection,"HTTP/1.1 {status}\r\nContent-Type: application/problem+json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",body.len()).unwrap();
    let content = if truncated {
        &body.as_bytes()[..body.len() - 4]
    } else {
        body.as_bytes()
    };
    connection.write_all(content).unwrap();
    connection.flush().unwrap();
}

#[derive(Clone, Copy)]
enum ConfirmationFailure {
    Peer,
    Protection,
    #[cfg(windows)]
    Write,
}

#[test]
fn peer_mismatch_and_failed_provisional_storage_never_report_confirmation() {
    for failure in [
        ConfirmationFailure::Peer,
        ConfirmationFailure::Protection,
        #[cfg(windows)]
        ConfirmationFailure::Write,
    ] {
        let directory = tempfile::tempdir().unwrap();
        let mut storage = platform::storage(&directory);
        let path = directory.path().join("registration.json");
        let previous = json!({
            "version":4, "receiver_id":"previous-receiver",
            "protected_receiver_token":[1,2,3], "active_pairings":{}
        })
        .to_string();
        std::fs::write(&path, &previous).unwrap();
        let pending = path.with_extension("pending.json");
        let _blocked: Option<std::fs::File> = match failure {
            ConfirmationFailure::Peer => None,
            ConfirmationFailure::Protection => {
                storage.protect = |_| Err(std::io::ErrorKind::PermissionDenied.into());
                None
            }
            #[cfg(windows)]
            ConfirmationFailure::Write => {
                use std::os::windows::fs::OpenOptionsExt;
                std::fs::write(&pending, r#"{"version":4,"active_pairings":{}}"#).unwrap();
                Some(
                    std::fs::OpenOptions::new()
                        .read(true)
                        .share_mode(1)
                        .open(&pending)
                        .unwrap(),
                )
            }
        };
        let before = std::fs::read(&pending).ok();
        let core = Core::start(storage, true, || {}).unwrap();
        assert!(core.registration().enrollment().unwrap().is_none());
        let peer = Peer::new();
        let ClaimFixture {
            claim,
            mut events,
            qr,
            ..
        } = peer.claim(&core, EXPIRY);
        thread::scope(|scope| {
            let result = scope.spawn(|| {
                runtime::run(async {
                    assert_eq!(
                        confirmation_failure(claim).await,
                        Some(PairingOutcome::Failed)
                    );
                });
            });
            sender::sender_handshake_with_challenge(
                &mut events,
                &qr,
                !matches!(failure, ConfirmationFailure::Peer),
            );
            peer.delete("old", "restricted-old")
                .write_all(NO_CONTENT)
                .unwrap();
            result.join().unwrap();
        });
        assert_eq!(
            core.snapshot().pairing,
            Some(PairingStatus::Finished(PairingOutcome::Failed))
        );
        assert_eq!(std::fs::read_to_string(&path).unwrap(), previous);
        assert_eq!(std::fs::read(&pending).ok(), before);
    }
}

#[test]
fn confirmation_rejects_mismatched_or_incomplete_report_snapshots() {
    for (field, value, over_wss) in [
        ("senderId", json!("other-sender"), false),
        ("pairingId", json!("other-pairing"), true),
        ("sessionId", json!("other-session"), false),
        ("receiverId", json!("other-receiver"), true),
        ("mode", json!("add_sender"), false),
        ("senderConfirmed", json!(false), false),
        ("senderConfirmed", json!(false), true),
        ("receiverConfirmed", json!(false), true),
        ("state", json!("completed"), true),
    ] {
        let directory = tempfile::tempdir().unwrap();
        let core = Core::start(platform::storage(&directory), true, || {}).unwrap();
        let peer = Peer::new();
        let expected = PairingOutcome::Failed;
        let actual = report(
            &core,
            &peer,
            peer.claim(&core, EXPIRY),
            expected,
            |mut connection, events, mut session| {
                session["receiverConfirmed"] = json!(true);
                if over_wss {
                    write_snapshot(&mut connection, &session).unwrap();
                }
                session["state"] = json!("credential_ready");
                session["senderConfirmed"] = json!(true);
                session[field] = value;
                if over_wss {
                    send_state(events, &session);
                } else {
                    write_snapshot(&mut connection, &session).unwrap();
                }
            },
        );
        assert_eq!(actual, expected, "{field} via WSS={over_wss}");
        assert!(
            !core
                .registration()
                .path()
                .with_extension("pending.json")
                .exists()
        );
    }
}

#[test]
fn confirmation_preserves_terminal_state_before_policy_close() {
    for (state, expected) in [
        ("canceled", PairingOutcome::Canceled),
        ("expired", PairingOutcome::Expired),
        ("superseded", PairingOutcome::Superseded),
    ] {
        let directory = tempfile::tempdir().unwrap();
        let core = Core::start(platform::storage(&directory), true, || {}).unwrap();
        let peer = Peer::new();
        let actual = report(
            &core,
            &peer,
            peer.claim(&core, EXPIRY),
            expected,
            |mut connection, events, mut session| {
                session["receiverConfirmed"] = json!(true);
                write_snapshot(&mut connection, &session).unwrap();
                session["state"] = json!(state);
                send_state(events, &session);
                let _ = events.close(Some(CloseFrame {
                    code: CloseCode::Policy,
                    reason: "fixture terminal".into(),
                }));
            },
        );
        assert_eq!(actual, expected);
        assert!(
            !core
                .registration()
                .path()
                .with_extension("pending.json")
                .exists()
        );
    }
}

#[test]
fn local_cancellation_during_the_receiver_report_discards_the_staged_key() {
    let directory = tempfile::tempdir().unwrap();
    let core = Core::start(platform::storage(&directory), true, || {}).unwrap();
    let peer = Peer::new();
    let actual = report(
        &core,
        &peer,
        peer.claim(&core, EXPIRY),
        PairingOutcome::Canceled,
        |_connection, _, _| {
            core.commands.submit(Command::CancelPairing).unwrap();
            peer.delete("old", "restricted-old")
                .write_all(NO_CONTENT)
                .unwrap();
        },
    );
    assert_eq!(actual, PairingOutcome::Canceled);
    assert!(
        !core
            .registration()
            .path()
            .with_extension("pending.json")
            .exists()
    );
}

pub(super) fn write_snapshot(connection: &mut Connection, snapshot: &Value) -> std::io::Result<()> {
    let body = snapshot.to_string();
    write!(
        connection,
        "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    )?;
    connection.flush()
}

#[test]
fn early_credential_ready_still_requires_a_valid_receiver_report() {
    let directory = tempfile::tempdir().unwrap();
    let core = Core::start(platform::storage(&directory), true, || {}).unwrap();
    let peer = Peer::new();
    let ClaimFixture {
        claim,
        mut events,
        mut session,
        qr,
    } = peer.claim(&core, EXPIRY);
    thread::scope(|scope| {
        let worker = scope.spawn(|| {
            runtime::run(async {
                assert_eq!(
                    confirmation_failure(claim).await,
                    Some(PairingOutcome::Failed)
                );
            });
        });
        sender::sender_handshake(&mut events, &qr);
        session["state"] = json!("credential_ready");
        session["receiverConfirmed"] = json!(true);
        session["senderConfirmed"] = json!(true);
        send_state(&mut events, &session);
        let mut connection = accept_report(&peer);
        session["senderId"] = json!("other-sender");
        write_snapshot(&mut connection, &session).unwrap();
        peer.delete("old", "restricted-old")
            .write_all(NO_CONTENT)
            .unwrap();
        worker.join().unwrap();
    });
    assert!(
        !core
            .registration()
            .path()
            .with_extension("pending.json")
            .exists()
    );
}

#[path = "confirmation/reports.rs"]
mod reports;
