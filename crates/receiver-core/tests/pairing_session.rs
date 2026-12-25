#![cfg(feature = "test-support")]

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
    service::{ClaimedPairing, PairingTarget, Service},
};
use serde_json::{Value, json};
use time::{OffsetDateTime, format_description::well_known::Rfc3339};
use tokio_tungstenite::tungstenite::{
    Message, WebSocket,
    protocol::{CloseFrame, frame::coding::CloseCode},
};

#[path = "support/runtime.rs"]
mod runtime;

#[path = "support/delivery_sender.rs"]
mod delivery_sender;
#[path = "support/storage.rs"]
mod platform;
#[path = "pairing_session/recovery.rs"]
mod recovery;
#[path = "support/sender.rs"]
mod sender;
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
type Socket = WebSocket<Connection>;

struct ClaimFixture {
    claim: ClaimedPairing,
    events: Socket,
    session: Value,
    qr: Value,
}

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
        self.create_session(id, token, expiry, expiry, false)
    }

    fn create_session(
        &self,
        id: &str,
        token: &str,
        expiry: &str,
        token_expiry: &str,
        adding: bool,
    ) -> Value {
        let mut request = BufReader::new(self.accept());
        let (line, headers, body) = socket::read_request_parts(&mut request);
        assert_eq!(line, "POST /v2/pairing-sessions HTTP/1.1\r\n");
        let body = serde_json::from_slice::<Value>(&body).unwrap();
        if adding {
            assert!(
                headers
                    .iter()
                    .any(|h| h.eq_ignore_ascii_case("Authorization: Bearer receiver-r\r\n"))
            );
            assert_eq!(body, json!({"mode":"add_sender","receiverId":"receiver-1"}));
        } else {
            assert!(
                !headers
                    .iter()
                    .any(|h| h.to_lowercase().starts_with("authorization:"))
            );
            assert_eq!(body, json!({"mode":"new_receiver"}));
        }
        let session = json!({
            "sessionId":id, "receiverId":"receiver-1", "mode":body["mode"],
            "state":"awaiting_authorization","expiresAt":expiry,
            "senderConfirmed":false,"receiverConfirmed":false
        });
        let body =
            json!({"session":session,"pairingToken":token,"pairingTokenExpiresAt":token_expiry})
                .to_string();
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

    fn claim(&self, core: &Core, expiry: &str) -> ClaimFixture {
        self.claim_for(core, expiry, PairingTarget::NewReceiver)
    }

    fn claim_for(&self, core: &Core, expiry: &str, target: PairingTarget<'_>) -> ClaimFixture {
        let adding = matches!(target, PairingTarget::AddSender(_));
        thread::scope(|scope| {
            let worker = scope.spawn(|| {
                let mut claim = None;
                runtime::run(async {
                    claim = Some(
                        core.pair(&self.service, target, std::future::pending::<()>(), |_| {})
                            .await
                            .unwrap(),
                    );
                });
                claim.unwrap()
            });
            let mut session = self.create_session("old", "restricted-old", expiry, expiry, adding);
            let mut events = self.open("old", "restricted-old", &session);
            let until = Instant::now() + Duration::from_secs(1);
            let qr = loop {
                if let Some((code, _)) = core.observe_pairing().and_then(|observer| observer.qr()) {
                    break sender::decode_qr(&code);
                }
                assert!(Instant::now() < until, "QR did not appear");
                thread::sleep(Duration::from_millis(5));
            };
            session["state"] = json!("awaiting_confirmation");
            session["senderId"] = json!("sender-1");
            session["pairingId"] = json!("pairing-1");
            send_state(&mut events, &session);
            let claim = worker.join().unwrap();
            wait_for(core, PairingStatus::Confirming);
            ClaimFixture {
                claim,
                events,
                session,
                qr,
            }
        })
    }

    fn run(&self, core: &Core) -> PairingOutcome {
        let mut outcome = None;
        runtime::run(async {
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

fn send_event(events: &mut Socket, event: Value) {
    events.send(Message::text(event.to_string())).unwrap();
}

fn send_state(events: &mut Socket, session: &Value) {
    send_event(
        events,
        json!({"version":2,"type":"pairing_state","session":session}),
    );
}

async fn confirmation_failure(claim: ClaimedPairing) -> Option<PairingOutcome> {
    claim
        .confirm(std::future::pending::<()>(), |_| {})
        .await
        .err()
}

fn start(directory: &tempfile::TempDir) -> Core {
    Core::start(unclaimed_storage(directory), true, || {}).unwrap()
}

fn unclaimed_storage(directory: &tempfile::TempDir) -> Storage {
    Storage {
        directory: directory.path().to_owned(),
        protect: |_| panic!("unclaimed session must stay in memory"),
        unprotect: |_| panic!("anonymous pairing does not need R"),
    }
}

const EXPIRY: &str = "2099-01-01T00:05:00Z";
const NO_CONTENT: &[u8] = b"HTTP/1.1 204 No Content\r\nConnection: close\r\n\r\n";

#[test]
fn refresh_retires_the_previous_session_while_its_delete_is_pending() {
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
        let code = core.observe_pairing().unwrap().qr().unwrap().0;
        first.close(None).unwrap();
        let mut delayed = peer.delete("first", "restricted-first");
        assert_eq!(
            core.snapshot().pairing,
            Some(PairingStatus::Finished(PairingOutcome::Failed))
        );
        assert!(core.observe_pairing().unwrap().qr().is_none());

        start();
        let _second = open("second", "restricted-second");
        let fresh = core.observe_pairing().unwrap().qr().unwrap().0;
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
        assert!(Arc::ptr_eq(
            &fresh,
            &core.observe_pairing().unwrap().qr().unwrap().0
        ));

        core.commands.submit(Command::CancelPairing).unwrap();
        peer.delete("second", "restricted-second")
            .write_all(NO_CONTENT)
            .unwrap();
        assert_eq!(
            finished.recv_timeout(Duration::from_secs(3)).unwrap(),
            PairingOutcome::Canceled
        );
        wait_for(&core, PairingStatus::Finished(PairingOutcome::Canceled));
        assert!(core.observe_pairing().unwrap().qr().is_none());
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
            assert!(core.observe_pairing().unwrap().qr().is_none());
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
            assert!(core.observe_pairing().unwrap().qr().is_none());
            wait_for(&core, PairingStatus::Finished(expected));
        });
    }
}

#[test]
fn the_countdown_expires_at_the_earlier_session_or_token_deadline() {
    for token_first in [false, true] {
        let directory = tempfile::tempdir().unwrap();
        let core = start(&directory);
        let peer = Peer::new();
        thread::scope(|scope| {
            let result = scope.spawn(|| peer.run(&core));
            let deadline = OffsetDateTime::now_utc() + Duration::from_secs(3);
            let early = deadline.format(&Rfc3339).unwrap();
            let (expiry, token_expiry) = if token_first {
                (EXPIRY, early.as_str())
            } else {
                (early.as_str(), EXPIRY)
            };
            let session = peer.create_session("test", "restricted", expiry, token_expiry, false);
            let _events = peer.open("test", "restricted", &session);
            wait_for(&core, PairingStatus::Waiting { seconds: 2 });
            let (original, _) = core.observe_pairing().unwrap().qr().unwrap();
            wait_for(&core, PairingStatus::Waiting { seconds: 1 });
            let (resumed, seconds) = core.observe_pairing().unwrap().qr().unwrap();
            assert!(Arc::ptr_eq(&original, &resumed));
            assert_eq!(seconds, 1);
            wait_for(&core, PairingStatus::Finished(PairingOutcome::Expired));
            assert_eq!(result.join().unwrap(), PairingOutcome::Expired);
            assert!(core.observe_pairing().unwrap().qr().is_none());
            assert_eq!(
                peer.listener.accept().unwrap_err().kind(),
                std::io::ErrorKind::WouldBlock
            );
        });
    }
}

#[path = "pairing_session/lifetime.rs"]
mod lifetime;

#[path = "pairing_session/confirmation.rs"]
mod confirmation;
