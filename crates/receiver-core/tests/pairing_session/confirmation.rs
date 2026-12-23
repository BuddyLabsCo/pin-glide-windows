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
fn http_supersession_is_preserved_unless_a_terminal_pairing_state_arrives() {
    for terminal in [false, true] {
        let directory = tempfile::tempdir().unwrap();
        let core = start(&directory);
        let peer = Peer::new();
        let target = PairingTarget::AddSender {
            receiver_id: "receiver-1".into(),
            token: "receiver-r",
        };
        let (claim, mut events, mut session) = peer.claim_for(&core, EXPIRY, target);
        let actual = report(&core, &peer, claim, |mut connection| {
            let body = json!({
                "type":"/problems/operation_superseded","status":409,"code":"operation_superseded",
                "title":"Superseded","detail":"Association changed","requestId":"fixture"
            })
            .to_string();
            write!(connection,"HTTP/1.1 409 Conflict\r\nContent-Type: application/problem+json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",body.len()).unwrap();
            if terminal {
                session["state"] = json!("canceled");
                send_state(&mut events, &session);
            }
        });
        assert_eq!(
            actual,
            if terminal {
                PairingOutcome::Canceled
            } else {
                PairingOutcome::Superseded
            }
        );
    }
}
