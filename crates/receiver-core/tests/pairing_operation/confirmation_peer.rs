use super::*;

pub(super) fn confirmation_service(
    qr: mpsc::Receiver<Value>,
    path: PathBuf,
    scenario: Scenario,
    attempt_sent: mpsc::Sender<()>,
    terminal: mpsc::Receiver<()>,
) -> (Service, std::thread::JoinHandle<()>) {
    let (listener, service) = listen();
    let server = std::thread::spawn(move || {
        let acceptor = acceptor();
        let lifetime = if matches!(scenario, Scenario::ClosedWithoutTerminalState) {
            4
        } else {
            30
        };
        let waiting = snapshot("session-1", "awaiting_authorization", lifetime);
        accept_creation(accept(&acceptor, &listener), &waiting);
        let mut socket = accept_events(accept(&acceptor, &listener), "session-1");
        send_state(&mut socket, &waiting);
        let qr = qr.recv_timeout(Duration::from_secs(5)).unwrap();
        let claimed = claim(waiting);
        if matches!(scenario, Scenario::WriteRejected) {
            fs::write(&path, br#"{"version":99}"#).unwrap();
        }
        send_state(&mut socket, claimed.clone());
        let key = sender_handshake(&mut socket, &qr);
        let connection = accept(&acceptor, &listener);
        if matches!(scenario, Scenario::WriteRejected) {
            assert_delete(connection, "session-1");
            return;
        }
        let complete = accept_completion(connection, "session-1").into_inner();
        assert_provisional_pairing(&path, &key);
        finish_scenario(scenario, &acceptor, &listener, complete, socket, claimed);
        if matches!(
            scenario,
            Scenario::Ready
                | Scenario::MalformedRegistration
                | Scenario::Occupied
                | Scenario::TransientUpgrade
                | Scenario::ResumeUncertain
                | Scenario::RejectRedemption
                | Scenario::RejectUpgrade
        ) {
            exercise_enrollment(&acceptor, &listener, &path, scenario, attempt_sent, &key);
            if scenario.definitive_rejection() {
                assert_no_further_requests(&listener, terminal);
            }
        }
    });
    (service, server)
}

fn assert_no_further_requests(listener: &std::net::TcpListener, terminal: mpsc::Receiver<()>) {
    let deadline = std::time::Instant::now() + Duration::from_secs(5);
    loop {
        let finished = terminal.try_recv().is_ok();
        match listener.accept() {
            Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {}
            _ => panic!("unexpected request after a definitive enrollment rejection"),
        }
        if finished {
            return;
        }
        assert!(
            std::time::Instant::now() < deadline,
            "client did not finish enrollment"
        );
        std::thread::sleep(Duration::from_millis(10));
    }
}

fn assert_provisional_pairing(path: &std::path::Path, key: &[u8; 32]) {
    let stored = read_registration(&path.with_extension("pending.json"));
    let pending = &stored["provisional_pairing"];
    assert_eq!(pending["session_id"], "session-1");
    assert_eq!(pending["pairing_id"], "pairing-1");
    assert_eq!(pending["sender_id"], "sender-1");
    assert_eq!(pending["receiver_id"], "receiver-1");
    assert!(unprotect(&pending["protected_key"]) == key);
}

fn finish_scenario(
    scenario: Scenario,
    acceptor: &native_tls::TlsAcceptor,
    listener: &std::net::TcpListener,
    mut complete: Connection,
    mut socket: Socket,
    mut claimed: Value,
) {
    claimed["receiverConfirmed"] = json!(true);
    match scenario {
        Scenario::Ready
        | Scenario::MalformedRegistration
        | Scenario::Occupied
        | Scenario::TransientUpgrade
        | Scenario::ResumeUncertain
        | Scenario::RejectRedemption
        | Scenario::RejectUpgrade => {
            credential_ready(&mut socket, &mut complete, claimed);
        }
        Scenario::ClosedBeforeCancellation | Scenario::ClosedWithoutTerminalState => {
            write_response(
                &mut complete,
                "410 Gone",
                &json!({
                    "type":"/problems/pairing_session_closed", "title":"Session closed",
                    "status":410, "detail":"The session is closed.",
                    "code":"pairing_session_closed", "requestId":"fixture-close"
                }),
            );
            drop(complete);
            if matches!(scenario, Scenario::ClosedBeforeCancellation) {
                std::thread::sleep(Duration::from_millis(250));
                cancel(&mut socket, claimed);
            } else {
                assert_peer_left(&mut socket);
            }
        }
        Scenario::UnexpectedCloseDuringReport => {
            socket
                .close(Some(CloseFrame {
                    code: CloseCode::Policy,
                    reason: "pairing_session_closed".into(),
                }))
                .unwrap();
            assert_delete(accept(acceptor, listener), "session-1");
        }
        Scenario::MissingHttpSenderConfirmation => {
            claimed["state"] = json!("credential_ready");
            write_response(&mut complete, "200 OK", &claimed);
            assert_delete(accept(acceptor, listener), "session-1");
        }
        Scenario::MissingWssSenderConfirmation => {
            write_response(&mut complete, "200 OK", &claimed);
            claimed["state"] = json!("credential_ready");
            send_state(&mut socket, claimed);
            assert_delete(accept(acceptor, listener), "session-1");
        }
        _ => unreachable!(),
    }
}

fn accept_redemption(
    acceptor: &native_tls::TlsAcceptor,
    listener: &std::net::TcpListener,
    path: &std::path::Path,
    attempt: i32,
) -> (Connection, String) {
    let mut redemption = BufReader::new(accept(acceptor, listener));
    let operation = assert_redeem(&mut redemption, "session-1", attempt);
    assert!(!operation.is_empty());
    let stored = read_registration(&path.with_extension("pending.json"));
    let enrollment = &stored["enrollment"];
    assert_eq!(enrollment["operation_id"], operation);
    assert_eq!(
        unprotect(&enrollment["phase"][format!("Attempt{attempt}")]),
        TOKEN.as_bytes()
    );
    (redemption.into_inner(), operation)
}

fn exercise_enrollment(
    acceptor: &native_tls::TlsAcceptor,
    listener: &std::net::TcpListener,
    path: &std::path::Path,
    scenario: Scenario,
    attempt_sent: mpsc::Sender<()>,
    sender_key: &[u8; 32],
) {
    let (mut redemption, operation) = accept_redemption(acceptor, listener, path, 0);
    if matches!(scenario, Scenario::ResumeUncertain) {
        attempt_sent.send(()).unwrap();
        let (retry, same_operation) = accept_redemption(acceptor, listener, path, 1);
        assert_eq!(same_operation, operation);
        redemption = retry;
    }
    if matches!(scenario, Scenario::RejectRedemption) {
        use std::io::Write;
        redemption
            .write_all(b"HTTP/1.1 409 Conflict\r\nContent-Length: 50\r\nConnection: close\r\n\r\n")
            .unwrap();
        redemption.flush().unwrap();
        return;
    }
    write_response(
        &mut redemption,
        "200 OK",
        &json!({
            "receiverId":"receiver-1", "receiverToken": RECEIVER_TOKEN,
        }),
    );
    let mut connection = accept(acceptor, listener);
    match scenario {
        Scenario::RejectUpgrade => {
            assert_eq!(read_registration(path)["receiver_id"], "previous-receiver")
        }
        Scenario::MalformedRegistration => assert_eq!(fs::read(path).unwrap(), br#"{"version":"#),
        _ => assert!(!path.exists()),
    }
    let stored = read_registration(&path.with_extension("pending.json"));
    assert_eq!(
        unprotect(&stored["enrollment"]["phase"]["Issued"]),
        RECEIVER_TOKEN.as_bytes()
    );
    if matches!(scenario, Scenario::RejectUpgrade) {
        let mut connection = BufReader::new(connection);
        assert_eq!(
            read_request_parts(&mut connection).0,
            "GET /v2/receiver/events HTTP/1.1\r\n"
        );
        write_response(
            connection.get_mut(),
            "401 Unauthorized",
            &json!({"code":"credential_invalid"}),
        );
        return;
    }
    if matches!(scenario, Scenario::Occupied) {
        reject_occupied_slot(connection);
        connection = accept(acceptor, listener);
    } else if matches!(scenario, Scenario::TransientUpgrade) {
        connection = retry_transient_upgrades(connection, acceptor, listener, path);
    }
    let mut delivery = accept_delivery(connection);
    use tokio_tungstenite::tungstenite::Message;
    delivery.send(Message::Ping(vec![13].into())).unwrap();
    assert_eq!(delivery.read().unwrap(), Message::Pong(vec![13].into()));
    let stored = read_registration(path);
    assert_eq!(
        unprotect(&stored["active_pairings"]["pairing-1"]["protected_key"]),
        sender_key
    );
    delivery::assert_delivery_receipts(&mut delivery, sender_key);
    assert!(stored["enrollment"].is_null());
    assert!(stored["provisional_pairing"].is_null());
    assert_eq!(stored["receiver_id"], "receiver-1");
    assert_eq!(
        unprotect(&stored["protected_receiver_token"]),
        RECEIVER_TOKEN.as_bytes()
    );
    assert_eq!(
        stored["active_pairings"]["pairing-1"]["sender_id"],
        "sender-1"
    );
    assert_eq!(stored["active_pairings"]["pairing-1"]["name"], "未命名设备");
}
fn retry_transient_upgrades(
    mut connection: Connection,
    acceptor: &native_tls::TlsAcceptor,
    listener: &std::net::TcpListener,
    path: &std::path::Path,
) -> Connection {
    let pending = path.with_extension("pending.json");
    let saved = fs::read(&pending).unwrap();
    for response in ["408 Request Timeout", "429 Too Many Requests"] {
        let mut rejected = BufReader::new(connection);
        let (request, headers, _) = read_request_parts(&mut rejected);
        assert_eq!(request, "GET /v2/receiver/events HTTP/1.1\r\n");
        assert_bearer(&headers, RECEIVER_TOKEN);
        write_response(rejected.get_mut(), response, &json!({}));
        connection = accept(acceptor, listener);
        assert_eq!(fs::read(&pending).unwrap(), saved);
        assert!(!path.exists());
    }
    connection
}

fn reject_occupied_slot(connection: Connection) {
    let mut occupied = BufReader::new(connection);
    let (request, headers, _) = read_request_parts(&mut occupied);
    assert_eq!(request, "GET /v2/receiver/events HTTP/1.1\r\n");
    assert!(headers.iter().any(|header| {
        header
            .trim()
            .eq_ignore_ascii_case(&format!("Authorization: Bearer {RECEIVER_TOKEN}"))
    }));
    write_response(
        occupied.get_mut(),
        "409 Conflict",
        &json!({"code":"receiver_already_connected"}),
    );
}
