use super::*;

fn report(
    core: &Core,
    peer: &Peer,
    mut claim: ClaimedPairing,
    respond: impl FnOnce(Connection),
) -> PairingOutcome {
    thread::scope(|scope| {
        let result = scope.spawn(|| {
            let mut outcome = None;
            core.run(async { outcome = Some(claim.report_confirmation().await) });
            outcome.unwrap()
        });
        let mut request = BufReader::new(peer.accept());
        let (line, headers, _) = socket::read_request_parts(&mut request);
        assert_eq!(line, "POST /v2/pairing-sessions/old/complete HTTP/1.1\r\n");
        assert!(
            headers
                .iter()
                .any(|h| h.eq_ignore_ascii_case("Authorization: Bearer restricted-old\r\n"))
        );
        respond(request.into_inner());
        result.join().unwrap()
    })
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
        let core = start(&directory);
        let peer = Peer::new();
        let (claim, mut events, mut session) = peer.claim(&core, EXPIRY);
        let actual = report(&core, &peer, claim, |connection| {
            let ready = json!({
                "type":"credential_ready","version":2,"expiresAt":expiry,
                "sessionId":"old","receiverId":"receiver-1"
            });
            events.send(Message::text(ready.to_string())).unwrap();
            session["state"] = json!("credential_ready");
            session["senderConfirmed"] = json!(true);
            session["receiverConfirmed"] = json!(true);
            let state = json!({"type":"pairing_state","version":2,"session":session});
            let _ = events.send(Message::text(state.to_string()));
            drop(connection);
        });
        assert_eq!(actual, expected);
    }
}

#[test]
fn add_sender_uses_the_saved_credential_and_preserves_http_supersession_on_a_quiet_channel() {
    let directory = tempfile::tempdir().unwrap();
    let storage = platform::storage(&directory);
    let saved = json!({
        "version": 4, "receiver_id": "receiver-1", "active_pairings": {},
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
    let target = PairingTarget::AddSender(&credential);
    let (claim, _events, _) = peer.claim_for(&core, EXPIRY, target);
    let actual = report(&core, &peer, claim, |mut connection| {
        let body = json!({
            "type":"/problems/operation_superseded","status":409,"code":"operation_superseded",
            "title":"Superseded","detail":"Association changed","requestId":"fixture"
        })
        .to_string();
        write!(connection,"HTTP/1.1 409 Conflict\r\nContent-Type: application/problem+json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",body.len()).unwrap();
    });
    assert_eq!(actual, PairingOutcome::Superseded);
}
