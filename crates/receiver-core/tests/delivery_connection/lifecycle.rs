use super::*;

#[path = "../support/retry.rs"]
mod retry;
use retry::fail_then_deny;

#[test]
fn cross_account_add_sender_denial_preserves_registration() {
    use receiver_core::{PairingStatus, pairing::PairingOutcome, service::PairingTarget};

    let (directory, core) = registered_core();
    let path = directory.path().join("registration.json");
    let saved = fs::read(&path).unwrap();
    let (listener, origin) = tls::listen("localhost");
    let service = Service::with_trusted_root(&origin, tls::TEST_CA).unwrap();
    let server = thread::spawn(move || {
        let stream = tls::acceptor()
            .accept(tls::accept_loopback(&listener))
            .unwrap();
        let mut stream = BufReader::new(stream);
        let (request, headers, body) = socket::read_request_parts(&mut stream);
        assert_eq!(request, "POST /v2/pairing-sessions HTTP/1.1\r\n");
        assert!(headers.iter().any(|header| {
            header.eq_ignore_ascii_case("Authorization: Bearer other-account-r\r\n")
        }));
        assert_eq!(
            serde_json::from_slice::<serde_json::Value>(&body).unwrap(),
            json!({"mode":"add_sender","receiverId":"fixture-receiver"})
        );
        let problem = json!({
            "type":"/problems/resource_not_found", "code":"resource_not_found",
            "title":"Resource not found", "detail":"The Receiver is unavailable.",
            "status":404, "requestId":"cross-account-fixture",
        })
        .to_string();
        write!(stream.get_mut(), "HTTP/1.1 404 Not Found\r\nContent-Type: application/problem+json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{problem}", problem.len()).unwrap();
    });
    let wrong =
        receiver_core::registration::ReceiverCredential::new("fixture-receiver", "other-account-r")
            .unwrap();
    runtime::run(async {
        let result = timeout(
            Duration::from_secs(5),
            core.pair(
                &service,
                PairingTarget::AddSender(&wrong),
                std::future::pending::<()>(),
                |_| {},
            ),
        )
        .await
        .unwrap();
        assert!(matches!(result, Err(PairingOutcome::CreateFailed)));
    });
    server.join().unwrap();
    assert_eq!(
        core.snapshot().pairing,
        Some(PairingStatus::Finished(PairingOutcome::CreateFailed))
    );
    assert!(core.observe_pairing().unwrap().qr().is_none());
    assert_eq!(fs::read(path).unwrap(), saved);
}

#[test]
fn truncated_add_sender_denial_blocks_r_while_delivery_still_answers() {
    use receiver_core::{pairing::PairingOutcome, service::PairingTarget};

    let (directory, core) = registered_core();
    let saved = fs::read(core.registration().path()).unwrap();
    let (listener, origin) = tls::listen("localhost");
    let service = Service::with_trusted_root(&origin, tls::TEST_CA).unwrap();
    let (ping, pinging) = mpsc::channel();
    let (pong, ponged) = tokio::sync::oneshot::channel();
    let (stop, stopped) = mpsc::channel();
    let server = thread::spawn(move || {
        let tls = tls::acceptor();
        let accept = || tls.accept(tls::accept_loopback(&listener)).unwrap();
        let mut delivery = socket::accept_socket(accept(), "/v2/receiver/events", FIXTURE_TOKEN);
        let mut request = BufReader::new(accept());
        let (line, headers, _) = socket::read_request_parts(&mut request);
        assert_eq!(line, "POST /v2/pairing-sessions HTTP/1.1\r\n");
        assert!(headers.iter().any(|line| {
            line.eq_ignore_ascii_case(&format!("Authorization: Bearer {FIXTURE_TOKEN}\r\n"))
        }));
        let problem = r#"{"code":"credential_invalid"}"#;
        write!(
            request.get_mut(),
            "HTTP/1.1 401 Unauthorized\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{problem}",
            problem.len() + 32
        )
        .unwrap();
        request.get_mut().flush().unwrap();
        drop(request);
        pinging.recv_timeout(Duration::from_secs(5)).unwrap();
        delivery.send(Message::Ping(vec![33].into())).unwrap();
        assert_eq!(delivery.read().unwrap(), Message::Pong(vec![33].into()));
        pong.send(()).unwrap();
        assert_eq!(
            listener.accept().unwrap_err().kind(),
            std::io::ErrorKind::WouldBlock
        );
        stopped.recv_timeout(Duration::from_secs(5)).unwrap();
    });
    let credential = core.registration().receiver_credential().unwrap();
    runtime::run(async {
        let power = ConnectivitySource::default();
        let mut state = power.subscribe();
        let (queue, _deliveries) = DeliveryQueue::channel();
        let delivery = credential.connect(&service).await.unwrap();
        let host = SyntheticDisplay(&core);
        timeout(Duration::from_secs(5), async {
            tokio::select! {
                loss = delivery.run(&host, &mut state, &queue) => panic!("live socket ended: {loss:?}"),
                () = async {
                    for _ in 0..2 {
                        let result = core.pair(&service, PairingTarget::AddSender(&credential), std::future::pending::<()>(), |_| {}).await;
                        assert!(matches!(result, Err(PairingOutcome::CreateFailed)));
                    }
                    assert!(core.registration().receiver_credential().is_err());
                    assert!(matches!(credential.connect(&service).await, Err(SubscriptionError::CredentialUnavailable)));
                    ping.send(()).unwrap();
                    ponged.await.unwrap();
                } => {}
            }
        }).await.unwrap();
    });
    stop.send(()).unwrap();
    server.join().unwrap();
    assert_rejected_after_restart(&directory, core, &saved, &credential, &service);
}

#[test]
fn delivery_policy_close_stops_using_r_and_preserves_registration() {
    let (directory, core) = registered_core();
    let path = directory.path().join("registration.json");
    let saved = fs::read(&path).unwrap();
    let (listener, origin) = tls::listen("localhost");
    let service = Service::with_trusted_root(&origin, tls::TEST_CA).unwrap();
    let server = thread::spawn(move || {
        use tokio_tungstenite::tungstenite::protocol::CloseFrame;

        let stream = tls::acceptor()
            .accept(tls::accept_loopback(&listener))
            .unwrap();
        let mut socket = socket::accept_socket(stream, "/v2/receiver/events", FIXTURE_TOKEN);
        socket
            .close(Some(CloseFrame {
                code: CloseCode::Policy,
                reason: "policy_violation".into(),
            }))
            .unwrap();
        assert!(matches!(socket.read().unwrap(), Message::Close(_)));
    });
    let credential = core.registration().receiver_credential().unwrap();
    runtime::run(async {
        let power = ConnectivitySource::default();
        let mut connection = ConnectionLoop::new(power.subscribe());
        let (queue, _deliveries) = DeliveryQueue::channel();
        let socket = credential.connect(&service).await.unwrap();
        timeout(
            Duration::from_secs(5),
            connection.receive(socket, &SyntheticDisplay(&core), &queue, || async {
                panic!("policy close reused the rejected Receiver credential")
            }),
        )
        .await
        .unwrap();
    });
    server.join().unwrap();
    assert_eq!(core.snapshot().delivery, DeliveryStatus::Credential);
    assert_rejected_after_restart(&directory, core, &saved, &credential, &service);
}

#[tokio::test(start_paused = true)]
async fn network_improvement_interrupts_a_wait_for_retry() {
    let source = ConnectivitySource::default();
    let mut connection = ConnectionLoop::new(source.subscribe());
    let attempts = std::cell::Cell::new(0);
    let pending = connection.open(
        false,
        || std::future::ready(Err(fail_then_deny(&attempts))),
        |_| {},
    );
    tokio::pin!(pending);

    assert!(
        timeout(Duration::from_millis(100), &mut pending)
            .await
            .is_err()
    );
    assert_eq!(attempts.get(), 1);
    source.improved();
    let result = timeout(Duration::from_millis(100), &mut pending)
        .await
        .unwrap();
    assert!(matches!(
        result,
        Err(SubscriptionError::Rejected { status: 403, .. })
    ));
    assert_eq!(attempts.get(), 2);
}

#[tokio::test(start_paused = true)]
async fn resumed_connection_still_honors_upgrade_denial() {
    let source = ConnectivitySource::new(Connectivity {
        suspended: true,
        ..Connectivity::default()
    });
    let mut connection = ConnectionLoop::new(source.subscribe());
    let attempts = std::cell::Cell::new(0);
    let observed = std::cell::Cell::new(None);
    let pending = connection.open(
        false,
        || {
            attempts.set(attempts.get() + 1);
            async {
                Err(SubscriptionError::Rejected {
                    status: 403,
                    code: None,
                })
            }
        },
        |status| observed.set(Some(status)),
    );
    tokio::pin!(pending);

    assert!(
        timeout(Duration::from_secs(60), &mut pending)
            .await
            .is_err()
    );
    assert_eq!(attempts.get(), 0);
    assert_eq!(observed.get(), Some(DeliveryStatus::Suspended));
    source.set_suspended(false);
    let result = timeout(Duration::from_secs(1), &mut pending).await.unwrap();
    assert!(matches!(
        result,
        Err(SubscriptionError::Rejected { status: 403, .. })
    ));
    assert_eq!(attempts.get(), 1);
    assert_eq!(observed.get(), Some(DeliveryStatus::Credential));
}

#[tokio::test(start_paused = true)]
async fn suspending_cancels_an_in_flight_upgrade() {
    let source = ConnectivitySource::default();
    let mut connection = ConnectionLoop::new(source.subscribe());
    let (sender, mut cancelled) = tokio::sync::oneshot::channel::<()>();
    let sender = std::cell::RefCell::new(Some(sender));
    let observed = std::cell::Cell::new(None);
    let pending = connection.open(
        false,
        || {
            let sender = sender.borrow_mut().take().expect("unexpected new upgrade");
            async move {
                let _sender = sender;
                std::future::pending().await
            }
        },
        |status| observed.set(Some(status)),
    );
    tokio::pin!(pending);

    assert!(timeout(Duration::from_secs(1), &mut pending).await.is_err());
    assert_eq!(observed.get(), Some(DeliveryStatus::Connecting));
    assert!(matches!(
        cancelled.try_recv(),
        Err(tokio::sync::oneshot::error::TryRecvError::Empty)
    ));

    source.set_suspended(true);
    assert!(timeout(Duration::from_secs(1), &mut pending).await.is_err());
    assert_eq!(observed.get(), Some(DeliveryStatus::Suspended));
    assert!(matches!(
        cancelled.try_recv(),
        Err(tokio::sync::oneshot::error::TryRecvError::Closed)
    ));
    assert!(
        timeout(Duration::from_secs(60), &mut pending)
            .await
            .is_err()
    );

    drop(source);
    let result = timeout(Duration::from_secs(1), &mut pending).await.unwrap();
    assert!(matches!(result, Err(SubscriptionError::Transport)));
}

#[tokio::test(start_paused = true)]
async fn repeated_upgrade_failures_are_rate_limited_and_stop_on_denial() {
    for occupied in [false, true] {
        let source = ConnectivitySource::default();
        let mut connection = ConnectionLoop::new(source.subscribe());
        let attempts = std::cell::RefCell::new(Vec::new());
        let statuses = std::cell::RefCell::new(Vec::new());

        let result = timeout(
            Duration::from_secs(120),
            connection.open(
                false,
                || {
                    let mut attempts = attempts.borrow_mut();
                    attempts.push(tokio::time::Instant::now());
                    let failure = if attempts.len() == 8 {
                        SubscriptionError::Rejected {
                            status: 403,
                            code: None,
                        }
                    } else if occupied {
                        SubscriptionError::Rejected {
                            status: 409,
                            code: Some("receiver_already_connected".into()),
                        }
                    } else {
                        SubscriptionError::Transport
                    };
                    async move { Err(failure) }
                },
                |status| statuses.borrow_mut().push(status),
            ),
        )
        .await
        .unwrap();
        assert!(matches!(
            result,
            Err(SubscriptionError::Rejected { status: 403, .. })
        ));

        let attempts = attempts.into_inner();
        assert_eq!(attempts.len(), 8);
        for (pair, seconds) in attempts.windows(2).zip([1, 2, 4, 8, 16, 30, 30]) {
            let elapsed = pair[1] - pair[0];
            assert!(elapsed >= Duration::from_millis(seconds * 800));
            assert!(elapsed <= Duration::from_millis(seconds * 1200 + 1));
        }
        let failure = if occupied {
            DeliveryStatus::Occupied
        } else {
            DeliveryStatus::Disconnected
        };
        let statuses = statuses.into_inner();
        assert_eq!(statuses[0], DeliveryStatus::Connecting);
        assert_eq!(statuses[1..8], [failure; 7]);
        assert_eq!(statuses[8], DeliveryStatus::Credential);
        assert_eq!(statuses.len(), 9);
    }
}

#[test]
fn successful_upgrade_resets_retry_delay() {
    let (_directory, core) = registered_core();
    let credential = core.registration().receiver_credential().unwrap();
    let (listener, origin) = tls::listen("localhost");
    let service = Service::with_trusted_root(&origin, tls::TEST_CA).unwrap();
    let (stop, stopped) = mpsc::channel();
    let server = thread::spawn(move || {
        let stream = tls::acceptor()
            .accept(tls::accept_loopback(&listener))
            .unwrap();
        let _socket = socket::accept_socket(stream, "/v2/receiver/events", FIXTURE_TOKEN);
        stopped.recv_timeout(Duration::from_secs(10)).unwrap();
    });

    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    runtime.block_on(async {
        let fixture = timeout(Duration::from_secs(5), credential.connect(&service))
            .await
            .unwrap()
            .unwrap();
        tokio::time::pause();
        let fixture = std::cell::RefCell::new(Some(fixture));
        let source = ConnectivitySource::default();
        let mut connection = ConnectionLoop::new(source.subscribe());
        let attempts = std::cell::Cell::new(0);
        timeout(
            Duration::from_secs(10),
            connection.open(
                false,
                || {
                    attempts.set(attempts.get() + 1);
                    let result = if attempts.get() == 3 {
                        Ok(fixture.borrow_mut().take().unwrap())
                    } else {
                        Err(SubscriptionError::Transport)
                    };
                    std::future::ready(result)
                },
                |_| {},
            ),
        )
        .await
        .unwrap()
        .unwrap();
        assert_eq!(attempts.get(), 3);

        let start = tokio::time::Instant::now();
        let attempts = std::cell::Cell::new(0);
        let result = timeout(
            Duration::from_secs(10),
            connection.open(
                false,
                || std::future::ready(Err(fail_then_deny(&attempts))),
                |_| {},
            ),
        )
        .await
        .unwrap();
        assert!(matches!(
            result,
            Err(SubscriptionError::Rejected { status: 403, .. })
        ));
        assert_eq!(attempts.get(), 2);
        assert!(start.elapsed() >= Duration::from_millis(800));
        assert!(start.elapsed() <= Duration::from_millis(1201));
    });
    stop.send(()).unwrap();
    server.join().unwrap();
}
