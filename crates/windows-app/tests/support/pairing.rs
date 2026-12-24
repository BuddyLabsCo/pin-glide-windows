#![allow(dead_code)]

pub fn has_single_invalid_plaintext(log: &std::path::Path) -> bool {
    std::fs::read_to_string(log)
        .is_ok_and(|log| log.lines().count() == 1 && log.ends_with(" InvalidPlaintext\n"))
}

use std::{
    io::{BufReader, Write},
    net::{TcpListener, TcpStream},
    time::{Duration, Instant},
};

use aes_gcm::{Aes256Gcm, KeyInit, Nonce, aead::Aead};
use base64::{Engine, engine::general_purpose::STANDARD};
use native_tls::{TlsAcceptor, TlsStream};
use serde_json::{Value, json};
use time::{OffsetDateTime, format_description::well_known::Rfc3339};
use tokio_tungstenite::tungstenite::{
    Message, WebSocket,
    protocol::{CloseFrame, frame::coding::CloseCode},
};
use windows_app::service::Service;

#[path = "../../../receiver-core/tests/support/request_stream.rs"]
mod request_stream;
use request_stream::RequestStream;
#[path = "../../../receiver-core/tests/support/socket.rs"]
pub(crate) mod socket;
use socket::accept_socket;
pub use socket::read_request_parts;

#[path = "../../../receiver-core/tests/support/sender.rs"]
mod sender;
#[allow(unused_imports)]
pub use sender::{decode_pixels, decode_qr, sender_handshake};
#[path = "../../../receiver-core/tests/support/tls.rs"]
pub(crate) mod tls;
pub use tls::acceptor;

pub type Connection = RequestStream<TlsStream<TcpStream>>;
pub type Socket = WebSocket<Connection>;

#[cfg(debug_assertions)]
pub fn in_test_process(run: impl FnOnce(&std::path::Path)) {
    run_isolated(|command| command.status().unwrap(), run);
}

#[cfg(debug_assertions)]
pub fn run_isolated(
    launch: impl FnOnce(&mut std::process::Command) -> std::process::ExitStatus,
    run: impl FnOnce(&std::path::Path),
) {
    let thread = std::thread::current();
    let name = thread.name().unwrap();
    if std::env::var("PINGLIDE_ISOLATED_TEST").as_deref() == Ok(name) {
        let directory = std::env::var_os("PINGLIDE_TEST_DIRECTORY").unwrap();
        return run(std::path::Path::new(&directory));
    }
    let directory = tempfile::Builder::new()
        .prefix("PinGlideTest-")
        .tempdir()
        .unwrap();
    let status = launch(
        std::process::Command::new(std::env::current_exe().unwrap())
            .args(["--exact", name])
            .env("PINGLIDE_ISOLATED_TEST", name)
            .env("PINGLIDE_TEST_DIRECTORY", directory.path()),
    );
    assert!(status.success(), "{name}");
}

pub fn assert_receipt(socket: &mut Socket, sender_id: &str, message_id: &str) {
    let receipt: Value = loop {
        match socket.read().unwrap() {
            Message::Text(text) => break serde_json::from_str(&text).unwrap(),
            Message::Ping(_) => socket.flush().unwrap(),
            frame => panic!("unexpected fixture frame: {frame:?}"),
        }
    };
    assert_eq!(
        receipt,
        json!({
            "type": "receipt", "version": 2, "senderId": sender_id, "messageId": message_id,
        })
    );
}

pub fn send_authenticated_delivery(
    socket: &mut Socket,
    pairing_id: &str,
    sender_id: &str,
    key: &[u8; 32],
    message: (&str, u8),
    plaintext: Value,
) {
    let (message_id, sequence) = message;
    let nonce = [sequence; 12];
    let ciphertext = Aes256Gcm::new(key.into())
        .encrypt(&Nonce::from(nonce), plaintext.to_string().as_bytes())
        .unwrap();
    send_event(
        socket,
        json!({
            "type":"delivery", "version":2, "receiverId":"receiver-1",
            "senderId":sender_id, "pairingId":pairing_id,
            "messageId":message_id, "cryptoVersion":1,
            "nonce":STANDARD.encode(nonce), "ciphertext":STANDARD.encode(ciphertext),
        }),
    );
}

pub const TOKEN: &str = "fixture-pairing-b";
pub const RECEIVER_TOKEN: &str = "fixture-receiver-r";

pub fn listen() -> (TcpListener, Service) {
    let (listener, origin) = listen_origin();
    (listener, trusted_service(&origin))
}

pub fn listen_origin() -> (TcpListener, String) {
    tls::listen("localhost")
}

pub fn trusted_service(origin: &str) -> Service {
    Service::with_trusted_root(origin, tls::TEST_CA).unwrap()
}

pub fn accept(acceptor: &TlsAcceptor, listener: &TcpListener) -> Connection {
    accept_with_timeout(acceptor, listener, Duration::from_secs(5))
}

pub fn accept_with_timeout(
    acceptor: &TlsAcceptor,
    listener: &TcpListener,
    timeout: Duration,
) -> Connection {
    loop {
        let stream = accept_request(acceptor, listener, timeout);
        if !stream.is_pairing_snapshot() {
            return stream;
        }
        let mut stream = BufReader::new(stream);
        read_request_parts(&mut stream);
        write_response(stream.get_mut(), "503 Service Unavailable", &json!({}));
    }
}

fn accept_request(acceptor: &TlsAcceptor, listener: &TcpListener, timeout: Duration) -> Connection {
    let deadline = Instant::now() + timeout;
    loop {
        let remaining = deadline
            .checked_duration_since(Instant::now())
            .expect("no complete Service request");
        // A Delivery upgrade can supersede a snapshot while its TLS handshake is in flight.
        let Ok(stream) = acceptor.accept(tls::accept_loopback_with_timeout(listener, remaining))
        else {
            continue;
        };
        match RequestStream::new(stream) {
            Ok(request) => return request,
            Err(error)
                if matches!(
                    error.kind(),
                    std::io::ErrorKind::ConnectionAborted
                        | std::io::ErrorKind::ConnectionReset
                        | std::io::ErrorKind::BrokenPipe
                        | std::io::ErrorKind::UnexpectedEof
                ) => {}
            Err(error) => panic!("could not read the Service request: {error}"),
        }
    }
}

pub fn accept_pairing_snapshot(
    acceptor: &TlsAcceptor,
    listener: &TcpListener,
    credential: &str,
) -> impl Write + use<> {
    check_pairing_snapshot(
        accept_request(acceptor, listener, Duration::from_secs(5)),
        credential,
    )
}

fn check_pairing_snapshot(connection: Connection, credential: &str) -> Connection {
    let mut stream = BufReader::new(connection);
    let (request, headers, body) = read_request_parts(&mut stream);
    assert_eq!(request, "GET /v2/receiver/pairings HTTP/1.1\r\n");
    assert_bearer(&headers, credential);
    assert!(body.is_empty());
    stream.into_inner()
}

pub fn respond_before_delivery(
    tls: &TlsAcceptor,
    listener: &TcpListener,
    snapshot: &Value,
) -> Connection {
    let first = accept_request(tls, listener, Duration::from_secs(5));
    if first.is_pairing_snapshot() {
        let mut http = check_pairing_snapshot(first, RECEIVER_TOKEN);
        write_response(&mut http, "200 OK", snapshot);
        accept_request(tls, listener, Duration::from_secs(5))
    } else {
        let mut http = accept_pairing_snapshot(tls, listener, RECEIVER_TOKEN);
        write_response(&mut http, "200 OK", snapshot);
        first
    }
}

pub fn assert_bearer(headers: &[String], credential: &str) {
    let expected = format!("Bearer {credential}");
    assert!(headers.iter().any(|header| {
        header.split_once(':').is_some_and(|(name, value)| {
            name.eq_ignore_ascii_case("authorization") && value.trim() == expected
        })
    }));
}

pub fn accept_completion(connection: Connection, session_id: &str) -> BufReader<Connection> {
    let mut stream = BufReader::new(connection);
    let (request, headers, body) = read_request_parts(&mut stream);
    assert_eq!(
        request,
        format!("POST /v2/pairing-sessions/{session_id}/complete HTTP/1.1\r\n")
    );
    assert_bearer(&headers, TOKEN);
    assert_eq!(
        serde_json::from_slice::<Value>(&body).unwrap(),
        json!({"keyConfirmation":"confirmed"})
    );
    stream
}

pub fn write_response(stream: &mut impl Write, status: &str, body: &Value) {
    let media = if status.starts_with('4') {
        "application/problem+json"
    } else {
        "application/json"
    };
    let body = body.to_string();
    write!(
        stream,
        "HTTP/1.1 {status}\r\nContent-Type: {media}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    ).unwrap();
    stream.flush().unwrap();
}

pub fn no_content(stream: &mut impl Write) {
    stream
        .write_all(b"HTTP/1.1 204 No Content\r\nConnection: close\r\n\r\n")
        .unwrap();
}

pub fn assert_delete(stream: Connection, session: &str) {
    let mut stream = BufReader::new(stream);
    let (request, headers, _) = read_request_parts(&mut stream);
    assert_eq!(
        request,
        format!("DELETE /v2/pairing-sessions/{session} HTTP/1.1\r\n")
    );
    assert_bearer(&headers, TOKEN);
    no_content(stream.get_mut());
}

pub fn accept_creation(connection: Connection, snapshot: &Value) {
    let mut stream = BufReader::new(connection);
    let (request, _, _) = read_request_parts(&mut stream);
    assert_eq!(request, "POST /v2/pairing-sessions HTTP/1.1\r\n");
    write_response(
        stream.get_mut(),
        "201 Created",
        &json!({
            "session": snapshot,
            "pairingToken": TOKEN,
            "pairingTokenExpiresAt": snapshot["expiresAt"],
        }),
    );
}

pub fn accept_events(connection: Connection, session: &str) -> Socket {
    accept_socket(
        connection,
        &format!("/v2/pairing-sessions/{session}/events"),
        TOKEN,
    )
}

pub fn accept_delivery(connection: Connection) -> Socket {
    accept_socket(connection, "/v2/receiver/events", RECEIVER_TOKEN)
}

pub fn snapshot(session: &str, state: &str, lifetime: u64) -> Value {
    let expires = OffsetDateTime::now_utc() + Duration::from_secs(lifetime);
    json!({
        "sessionId": session,
        "receiverId": "receiver-1",
        "mode": "new_receiver",
        "state": state,
        "expiresAt": expires.format(&Rfc3339).unwrap(),
        "senderConfirmed": false,
        "receiverConfirmed": false,
    })
}

pub fn claim(mut snapshot: Value) -> Value {
    snapshot["state"] = json!("awaiting_confirmation");
    snapshot["pairingId"] = json!("pairing-1");
    snapshot["senderId"] = json!("sender-1");
    snapshot
}

pub fn send_state(socket: &mut Socket, snapshot: impl std::borrow::Borrow<Value>) {
    send_event(
        socket,
        json!({"type":"pairing_state","version":2,"session":snapshot.borrow()}),
    );
}

pub fn send_event(socket: &mut Socket, event: Value) {
    socket.send(Message::text(event.to_string())).unwrap();
}

pub fn cancel(socket: &mut Socket, mut claimed: Value) {
    claimed["state"] = json!("canceled");
    claimed.as_object_mut().unwrap().remove("pairingId");
    send_state(socket, claimed);
    socket
        .close(Some(CloseFrame {
            code: CloseCode::Policy,
            reason: "pairing_session_closed".into(),
        }))
        .unwrap();
}

pub fn credential_ready(socket: &mut Socket, stream: &mut Connection, mut claimed: Value) {
    claimed["receiverConfirmed"] = json!(true);
    write_response(stream, "200 OK", &claimed);
    claimed["senderConfirmed"] = json!(true);
    claimed["state"] = json!("credential_ready");
    send_state(socket, claimed);
    assert_peer_left(socket);
}

pub fn assert_peer_left(socket: &mut Socket) {
    use tokio_tungstenite::tungstenite::{Error, error::ProtocolError};
    assert!(matches!(
        socket.read(),
        Ok(Message::Close(_))
            | Err(Error::ConnectionClosed
                | Error::Protocol(ProtocolError::ResetWithoutClosingHandshake))
    ));
}

pub fn assert_redeem(
    connection: &mut BufReader<Connection>,
    session_id: &str,
    attempt: i32,
) -> String {
    let (request, headers, body) = read_request_parts(connection);
    assert_eq!(
        request,
        format!("POST /v2/pairing-sessions/{session_id}/receiver-token HTTP/1.1\r\n")
    );
    assert_bearer(&headers, TOKEN);
    let body: Value = serde_json::from_slice(&body).unwrap();
    assert_eq!(body["attempt"], attempt);
    body["operationId"].as_str().unwrap().to_owned()
}
