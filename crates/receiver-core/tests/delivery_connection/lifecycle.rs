use super::*;

#[tokio::test(start_paused = true)]
async fn network_improvement_interrupts_a_wait_for_retry() {
    let source = ConnectivitySource::default();
    let mut connection = ConnectionLoop::new(source.subscribe());
    let attempts = std::cell::Cell::new(0);
    let pending = connection.open(
        false,
        || {
            attempts.set(attempts.get() + 1);
            let failure = if attempts.get() == 1 {
                SubscriptionError::Transport
            } else {
                SubscriptionError::Rejected {
                    status: 403,
                    code: None,
                }
            };
            async move { Err(failure) }
        },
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
    assert!(
        timeout(Duration::from_secs(60), &mut pending)
            .await
            .is_err()
    );
    assert_eq!(observed.get(), Some(DeliveryStatus::Suspended));
    assert!(matches!(
        cancelled.try_recv(),
        Err(tokio::sync::oneshot::error::TryRecvError::Closed)
    ));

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
                || {
                    attempts.set(attempts.get() + 1);
                    let failure = if attempts.get() == 1 {
                        SubscriptionError::Transport
                    } else {
                        SubscriptionError::Rejected {
                            status: 403,
                            code: None,
                        }
                    };
                    std::future::ready(Err(failure))
                },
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
