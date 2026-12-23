use std::{
    io::{BufReader, Write},
    net::{TcpListener, TcpStream},
    sync::{Arc, mpsc},
    thread,
    time::{Duration, Instant},
};

use native_tls::{TlsAcceptor, TlsStream};
use receiver_core::{
    Command, Core, Event, PairingStatus, Storage,
    pairing::{PairingOutcome, SessionState},
    service::{PairingTarget, Service},
};
use serde_json::{Value, json};
use tokio_tungstenite::tungstenite::{
    Message, WebSocket,
    protocol::{CloseFrame, frame::coding::CloseCode},
};

#[path = "support/socket.rs"]
mod socket;
#[path = "support/tls.rs"]
mod tls;

fn wait_for(core: &Core, expected: PairingStatus) {
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        if let Some(Event::State(snapshot)) = core.next_event()
            && snapshot.pairing == Some(expected)
        {
            assert_eq!(core.snapshot().pairing, Some(expected));
            return;
        }
        assert!(
            Instant::now() < deadline,
            "expected {expected:?}, got {:?}",
            core.snapshot()
        );
        thread::sleep(Duration::from_millis(5));
    }
}

struct Peer {
    listener: TcpListener,
    tls: TlsAcceptor,
    service: Service,
}

type Connection = TlsStream<TcpStream>;

impl Peer {
    fn new() -> Self {
        let (listener, origin) = tls::listen("localhost");
        Self {
            listener,
            tls: tls::acceptor(),
            service: Service::with_trusted_root(&origin, tls::TEST_CA).unwrap(),
        }
    }

    fn accept(&self) -> Connection {
        self.tls
            .accept(tls::accept_loopback(&self.listener))
            .unwrap()
    }

    fn create(&self, id: &str, token: &str, expiry: &str) -> Value {
        let mut request = BufReader::new(self.accept());
        let (line, headers, body) = socket::read_request_parts(&mut request);
        assert_eq!(line, "POST /v2/pairing-sessions HTTP/1.1\r\n");
        assert!(
            !headers
                .iter()
                .any(|h| h.to_lowercase().starts_with("authorization:"))
        );
        assert_eq!(
            serde_json::from_slice::<Value>(&body).unwrap(),
            json!({"mode":"new_receiver"})
        );
        let session = json!({
            "sessionId":id, "receiverId":"receiver-1", "mode":"new_receiver",
            "state":"awaiting_authorization","expiresAt":expiry,
            "senderConfirmed":false,"receiverConfirmed":false
        });
        let body = json!({"session":session,"pairingToken":token,"pairingTokenExpiresAt":session["expiresAt"]}).to_string();
        write!(request.get_mut(), "HTTP/1.1 201 Created\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",body.len()).unwrap();
        drop(request);
        session
    }

    fn open(&self, id: &str, token: &str, session: &Value) -> WebSocket<Connection> {
        let mut events = socket::accept_socket(
            self.accept(),
            &format!("/v2/pairing-sessions/{id}/events"),
            token,
        );
        send_state(&mut events, session);
        events
    }

    fn delete(&self, id: &str, token: &str) -> Connection {
        let mut request = BufReader::new(self.accept());
        let (line, headers, _) = socket::read_request_parts(&mut request);
        assert_eq!(
            line,
            format!("DELETE /v2/pairing-sessions/{id} HTTP/1.1\r\n")
        );
        assert!(
            headers
                .iter()
                .any(|h| h.eq_ignore_ascii_case(&format!("Authorization: Bearer {token}\r\n")))
        );
        request.into_inner()
    }

    fn run(&self, core: &Core) -> PairingOutcome {
        let mut outcome = None;
        core.run(async {
            outcome = core
                .pair(
                    &self.service,
                    PairingTarget::NewReceiver,
                    std::future::pending::<()>(),
                    |_| {},
                )
                .await
                .err();
        });
        outcome.expect("expected a terminal outcome")
    }
}

fn send_state(events: &mut WebSocket<Connection>, session: &Value) {
    events
        .send(Message::text(
            json!({"version":2,"type":"pairing_state","session":session}).to_string(),
        ))
        .unwrap();
}

fn start(directory: &tempfile::TempDir) -> Core {
    let storage = Storage {
        directory: directory.path().to_owned(),
        protect: |_| panic!("unclaimed session must stay in memory"),
        unprotect: |_| panic!("anonymous pairing does not need R"),
    };
    Core::start(storage, true, || {}).unwrap()
}

const EXPIRY: &str = "2099-01-01T00:05:00Z";
const NO_CONTENT: &[u8] = b"HTTP/1.1 204 No Content\r\nConnection: close\r\n\r\n";

#[test]
fn reopening_keeps_the_qr_and_refresh_retires_the_previous_session() {
    let directory = tempfile::tempdir().unwrap();
    let core = start(&directory);
    let peer = Peer::new();
    let open = |id: &str, token: &str| {
        let state = peer.create(id, token, EXPIRY);
        let events = peer.open(id, token, &state);
        wait_for(&core, PairingStatus::Waiting { seconds: 300 });
        events
    };
    let (done, finished) = mpsc::channel();
    thread::scope(|scope| {
        let start = || {
            let done = done.clone();
            let core = &core;
            let peer = &peer;
            scope.spawn(move || done.send(peer.run(core)).unwrap());
        };
        start();
        let mut first = open("first", "restricted-first");
        let code = core.pairing_qr().unwrap();
        core.commands.submit(Command::Refresh).unwrap();
        assert!(Arc::ptr_eq(&code, &core.pairing_qr().unwrap()));
        first.close(None).unwrap();
        let mut delayed = peer.delete("first", "restricted-first");
        assert_eq!(
            core.snapshot().pairing,
            Some(PairingStatus::Finished(PairingOutcome::Failed))
        );
        assert!(core.pairing_qr().is_none());

        start();
        let _second = open("second", "restricted-second");
        let fresh = core.pairing_qr().unwrap();
        assert!(
            code.width() != fresh.width()
                || (0..code.width())
                    .any(|row| (0..code.width()).any(|col| code[(col, row)] != fresh[(col, row)]))
        );
        delayed.write_all(NO_CONTENT).unwrap();
        assert_eq!(
            finished.recv_timeout(Duration::from_secs(3)).unwrap(),
            PairingOutcome::Failed
        );
        assert!(Arc::ptr_eq(&fresh, &core.pairing_qr().unwrap()));

        core.commands.submit(Command::CancelPairing).unwrap();
        peer.delete("second", "restricted-second")
            .write_all(NO_CONTENT)
            .unwrap();
        assert_eq!(
            finished.recv_timeout(Duration::from_secs(3)).unwrap(),
            PairingOutcome::Canceled
        );
        wait_for(&core, PairingStatus::Finished(PairingOutcome::Canceled));
        assert!(core.pairing_qr().is_none());
    });
    assert!(directory.path().read_dir().unwrap().next().is_none());
}

#[test]
fn preserves_terminal_state_before_policy_close_and_reports_unexpected_close() {
    for (state, expected) in [
        ("canceled", PairingOutcome::Canceled),
        ("expired", PairingOutcome::Expired),
        ("superseded", PairingOutcome::Superseded),
        ("awaiting_authorization", PairingOutcome::Failed),
    ] {
        let directory = tempfile::tempdir().unwrap();
        let core = start(&directory);
        let peer = Peer::new();
        thread::scope(|scope| {
            let result = scope.spawn(|| peer.run(&core));
            let mut session = peer.create("test", "restricted", EXPIRY);
            let mut events = peer.open("test", "restricted", &session);
            wait_for(&core, PairingStatus::Waiting { seconds: 300 });
            session["state"] = json!(state);
            send_state(&mut events, &session);
            let _ = events.close(Some(CloseFrame {
                code: CloseCode::Policy,
                reason: "fixture close".into(),
            }));
            if expected == PairingOutcome::Failed {
                peer.delete("test", "restricted")
                    .write_all(NO_CONTENT)
                    .unwrap();
            }
            assert_eq!(result.join().unwrap(), expected);
            assert!(core.pairing_qr().is_none());
            wait_for(&core, PairingStatus::Finished(expected));
        });
    }
}

#[test]
fn upgrade_rejection_distinguishes_expiry_from_other_failures() {
    for (status, code, expected) in [
        (
            "410 Gone",
            "pairing_session_expired",
            PairingOutcome::Expired,
        ),
        (
            "401 Unauthorized",
            "credential_expired",
            PairingOutcome::Expired,
        ),
        (
            "410 Gone",
            "pairing_session_closed",
            PairingOutcome::CreateFailed,
        ),
        (
            "401 Unauthorized",
            "credential_invalid",
            PairingOutcome::CreateFailed,
        ),
    ] {
        let directory = tempfile::tempdir().unwrap();
        let core = start(&directory);
        let peer = Peer::new();
        thread::scope(|scope| {
            let result = scope.spawn(|| peer.run(&core));
            peer.create("test", "restricted", EXPIRY);
            let mut events = BufReader::new(peer.accept());
            let (line, _, _) = socket::read_request_parts(&mut events);
            assert_eq!(line, "GET /v2/pairing-sessions/test/events HTTP/1.1\r\n");
            let body = json!({"code":code}).to_string();
            write!(events.get_mut(),"HTTP/1.1 {status}\r\nContent-Type: application/problem+json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",body.len()).unwrap();
            if expected == PairingOutcome::CreateFailed {
                peer.delete("test", "restricted")
                    .write_all(NO_CONTENT)
                    .unwrap();
            }
            assert_eq!(result.join().unwrap(), expected);
            assert!(core.pairing_qr().is_none());
            wait_for(&core, PairingStatus::Finished(expected));
        });
    }
}

#[test]
fn the_countdown_expires_at_the_original_session_deadline() {
    use time::{OffsetDateTime, format_description::well_known::Rfc3339};

    let directory = tempfile::tempdir().unwrap();
    let core = start(&directory);
    let peer = Peer::new();
    thread::scope(|scope| {
        let result = scope.spawn(|| peer.run(&core));
        let deadline = OffsetDateTime::now_utc() + Duration::from_secs(3);
        let session = peer.create("test", "restricted", &deadline.format(&Rfc3339).unwrap());
        let _events = peer.open("test", "restricted", &session);
        wait_for(&core, PairingStatus::Waiting { seconds: 1 });
        assert!(core.pairing_qr().is_some());
        assert_eq!(result.join().unwrap(), PairingOutcome::Expired);
        wait_for(&core, PairingStatus::Finished(PairingOutcome::Expired));
        assert!(core.pairing_qr().is_none());
    });
}

#[test]
fn a_late_claim_completion_cannot_replace_the_refreshed_qr() {
    let directory = tempfile::tempdir().unwrap();
    let core = start(&directory);
    let peer = Peer::new();
    thread::scope(|scope| {
        let first = scope.spawn(|| {
            let mut claim = None;
            core.run(async {
                claim = Some(
                    core.pair(
                        &peer.service,
                        PairingTarget::NewReceiver,
                        std::future::pending::<()>(),
                        |_| {},
                    )
                    .await
                    .unwrap(),
                );
            });
            claim.unwrap()
        });
        let mut session = peer.create("old", "restricted-old", EXPIRY);
        let mut events = peer.open("old", "restricted-old", &session);
        wait_for(&core, PairingStatus::Waiting { seconds: 300 });
        session["state"] = json!("awaiting_confirmation");
        session["senderId"] = json!("sender-1");
        session["pairingId"] = json!("pairing-1");
        send_state(&mut events, &session);
        let claim = first.join().unwrap();
        wait_for(&core, PairingStatus::Confirming);
        assert!(core.pairing_qr().is_none());

        let second = scope.spawn(|| peer.run(&core));
        let mut fresh = peer.create("fresh", "restricted-fresh", EXPIRY);
        let mut current = peer.open("fresh", "restricted-fresh", &fresh);
        wait_for(&core, PairingStatus::Waiting { seconds: 300 });
        let code = core.pairing_qr().unwrap();
        core.run(async {
            assert_eq!(claim.interrupted().await, PairingOutcome::Canceled);
        });
        let (_, outcome) =
            claim.finish(PairingOutcome::KeyConfirmed(SessionState::CredentialReady));
        assert_eq!(outcome, PairingOutcome::Canceled);
        assert!(Arc::ptr_eq(&code, &core.pairing_qr().unwrap()));
        fresh["state"] = json!("expired");
        send_state(&mut current, &fresh);
        assert_eq!(second.join().unwrap(), PairingOutcome::Expired);
    });
}
