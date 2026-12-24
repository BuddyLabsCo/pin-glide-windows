use std::sync::mpsc as blocking;

use super::*;

#[tokio::test]
async fn a_failed_request_is_retired_while_a_waiter_still_holds_it() {
    use crate::service::built_in::{Access, BuiltInAccess};

    let (_directory, store) = delivery_fixture::extraction_store();
    let receiver = store.receiver_credential().unwrap();
    let (listener, origin) = tls::listen("localhost");
    let service = Service::with_trusted_root(&origin, tls::TEST_CA).unwrap();
    let server = thread::spawn(move || {
        let stream = tls::acceptor()
            .accept(tls::accept_loopback(&listener))
            .unwrap();
        let mut stream = BufReader::new(stream);
        model_credentials::assert_request(&mut stream, RECEIVER_TOKEN);
        respond(stream.get_mut(), "500 Internal Server Error", &json!({}));
        listener
    });
    let access = Arc::new(BuiltInAccess::new(&service, &receiver));
    let protect = store.storage().protect;
    let (first_revision, Access::Acquiring(_, start, first)) = access.access(0, protect) else {
        panic!("expected the initial acquisition");
    };
    let (joined_revision, Access::Acquiring(_, _, retained)) = access.access(0, protect) else {
        panic!("expected to join the initial acquisition");
    };
    assert_eq!(joined_revision, first_revision);
    start.send_replace(true);
    assert!(matches!(
        first.await,
        Err(crate::registration::ExtractionFailure::AcquisitionFailed)
    ));

    let (next_revision, Access::Acquiring(_, _, next)) = access.access(0, protect) else {
        panic!("expected a pending acquisition after the failure");
    };
    assert_ne!(next_revision, first_revision);
    assert!(next.peek().is_none());
    assert!(matches!(
        retained.peek(),
        Some(Err(
            crate::registration::ExtractionFailure::AcquisitionFailed
        ))
    ));
    assert_idle(&server.join().unwrap());
}

#[test]
fn late_waiters_inherit_the_first_deadline_and_inference_gets_a_full_budget() {
    for succeeds in [false, true] {
        let (_directory, core) = delivery_fixture::extraction_core();
        let mut calls = provider::control(&core);
        core.set_extraction_enabled(true).unwrap();
        let (listener, origin) = tls::listen("localhost");
        let service = Service::with_trusted_root(&origin, tls::TEST_CA).unwrap();
        let (requested, seen) = oneshot::channel();
        let (release, released) = blocking::channel();
        let server = thread::spawn(move || {
            let stream = tls::acceptor()
                .accept(tls::accept_loopback(&listener))
                .unwrap();
            let mut stream = BufReader::new(stream);
            model_credentials::assert_request(&mut stream, RECEIVER_TOKEN);
            requested.send(()).unwrap();
            if succeeds {
                released.recv_timeout(WRITE_LIMIT).unwrap();
                respond(stream.get_mut(), "200 OK", &bundle("2099-01-01T00:00:00Z"));
            } else {
                model_credentials::assert_disconnected(&mut stream);
            }
            listener
        });
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        runtime.block_on(with_model_service(
            &core,
            &Default::default(),
            Some(&service),
            async |peer, _| {
                // Keep paused time from auto-advancing while the external HTTPS peer is held.
                tokio::time::pause();
                let clock_guard = tokio::spawn(async {
                    loop {
                        tokio::task::yield_now().await;
                    }
                });
                let start = Instant::now();
                let first = original(&core, peer, 1, "First AB07", false, false).await;
                update(&core, &first, ExtractionState::Pending).await;
                let second = original(&core, peer, 2, "Second 0192", false, true).await;
                update(&core, &second, ExtractionState::Pending).await;
                seen.await.unwrap();
                tokio::time::advance(Duration::from_millis(2800)).await;
                let late = original(&core, peer, 3, "Late 0421", false, false).await;
                update(&core, &late, ExtractionState::Pending).await;
                if succeeds {
                    release.send(()).unwrap();
                    let mut replies =
                        collect_replies(&mut calls, ["First AB07", "Second 0192", "Late 0421"])
                            .await;
                    tokio::time::advance(Duration::from_millis(2900)).await;
                    assert_eq!(start.elapsed(), Duration::from_millis(5700));
                    for (source, body, otp) in [
                        (&late, "Late 0421", "0421"),
                        (&second, "Second 0192", "0192"),
                        (&first, "First AB07", "AB07"),
                    ] {
                        replies
                            .remove(body)
                            .unwrap()
                            .send(Ok(Some(otp.into())))
                            .unwrap();
                        update(&core, source, ExtractionState::Finished(Some(otp.into()))).await;
                    }
                } else {
                    tokio::time::advance(Duration::from_millis(201)).await;
                    let mut pending = std::collections::BTreeSet::from([
                        first.order(),
                        second.order(),
                        late.order(),
                    ]);
                    for _ in 0..3 {
                        let Event::PopupUpdate(update) = next_sms_event(&core).await else {
                            panic!("expected acquisition timeout");
                        };
                        assert!(pending.remove(&update.source.order()));
                        assert!(update.state == ExtractionState::Finished(None));
                    }
                    assert_eq!(start.elapsed(), Duration::from_millis(3001));
                }
                assert!(calls.try_recv().is_err());
                clock_guard.abort();
                tokio::time::resume();
            },
        ));
        assert_idle(&server.join().unwrap());
    }
}

#[test]
fn locked_messages_share_acquisition_and_show_only_the_newest_code_on_unlock() {
    let (_directory, core) = delivery_fixture::extraction_core();
    let (inbox, mut calls) = setup_extraction(&core);
    assert!(matches!(core.next_event(), Some(Event::State(_))));
    let (listener, origin) = tls::listen("localhost");
    let mut service = Service::with_trusted_root(&origin, tls::TEST_CA).unwrap();
    let (joined, second_waiting) = oneshot::channel();
    let joined = Mutex::new(Some(joined));
    service.model_acquisition_joined = Some(Arc::new(move || {
        joined.lock().unwrap().take().unwrap().send(()).unwrap();
    }));
    let (release, released) = blocking::channel();
    let server = thread::spawn(move || {
        let stream = tls::acceptor()
            .accept(tls::accept_loopback(&listener))
            .unwrap();
        let mut stream = BufReader::new(stream);
        model_credentials::assert_request(&mut stream, RECEIVER_TOKEN);
        released.recv_timeout(WRITE_LIMIT).unwrap();
        respond(stream.get_mut(), "200 OK", &bundle("2099-01-01T00:00:00Z"));
        listener
    });
    core.run(with_model_service(
        &core,
        &inbox,
        Some(&service),
        async |peer, _| {
            core.commands.submit(Command::SessionLocked).unwrap();
            let (first, second) = ("First AB07", "Second 0192");
            send_delivery(peer, 1, first, false, false).await;
            send_delivery(peer, 2, second, false, true).await;
            timeout(WRITE_LIMIT, second_waiting).await.unwrap().unwrap();
            release.send(()).unwrap();
            let mut replies = collect_replies(&mut calls, [first, second]).await;

            core.commands
                .submit(Command::SessionUnlocked { epoch: 2 })
                .unwrap();
            replies
                .remove(second)
                .unwrap()
                .send(Ok(Some("0192".into())))
                .unwrap();
            timeout(WRITE_LIMIT, async {
                while core.latest_otp().as_ref().map(crate::LatestOtp::code) != Some("0192") {
                    tokio::task::yield_now().await;
                }
            })
            .await
            .unwrap();
            assert!(core.next_event().is_none());

            replies
                .remove(first)
                .unwrap()
                .send(Ok(Some("AB07".into())))
                .unwrap();
            let Event::Original(message) = next_sms_event(&core).await else {
                panic!("expected the qualifying locked original");
            };
            assert_eq!(message.original.body, second);
            assert_eq!(message.display_epoch, Some(2));
            assert_eq!(message.otp, "0192");
            assert!(core.next_event().is_none());
            assert!(calls.try_recv().is_err());
        },
    ));
    assert_idle(&server.join().unwrap());
}

#[test]
fn stalled_protection_expires_before_publication_and_the_next_message_fetches_again() {
    let (directory, store) = delivery_fixture::extraction_store();
    let mut storage = store.storage().clone();
    let (adapter_started, release) = model_credentials::core::gate_next();
    storage.protect = model_credentials::core::protect;
    let core = Core::start_with_registration(RegistrationStore::from_storage(storage), true, || {})
        .unwrap();
    let mut calls = provider::control(&core);
    core.set_extraction_enabled(true).unwrap();
    let (listener, origin) = tls::listen("localhost");
    let service = Service::with_trusted_root(&origin, tls::TEST_CA).unwrap();
    let server = thread::spawn(move || {
        let acceptor = tls::acceptor();
        for _ in 0..2 {
            let stream = acceptor.accept(tls::accept_loopback(&listener)).unwrap();
            let mut stream = BufReader::new(stream);
            model_credentials::assert_request(&mut stream, RECEIVER_TOKEN);
            respond(stream.get_mut(), "200 OK", &bundle("2099-01-01T00:00:00Z"));
        }
        listener
    });
    core.run(async {
        let mut worker = model_delivery_worker(
            &core,
            &Default::default(),
            Some(&service),
            async |peer, _| {
                let started = std::time::Instant::now();
                let first = original(&core, peer, 1, "Stalled AB07", false, false).await;
                update(&core, &first, ExtractionState::Pending).await;
                adapter_started.await.unwrap();
                timeout(
                    Duration::from_secs(4),
                    update(&core, &first, ExtractionState::Finished(None)),
                )
                .await
                .unwrap();
                assert!(started.elapsed() < Duration::from_secs(4));
                assert!(calls.try_recv().is_err());
                let second = original(&core, peer, 2, "Fresh AB07", false, false).await;
                update(&core, &second, ExtractionState::Pending).await;
                infer(&mut calls, "Fresh AB07", (BASE_URL, MODEL, KEY))
                    .await
                    .send(Ok(Some("AB07".into())))
                    .unwrap();
                update(
                    &core,
                    &second,
                    ExtractionState::Finished(Some("AB07".into())),
                )
                .await;
                assert!(calls.try_recv().is_err());
            },
        )
        .await;
        let finish = worker.finish(async {});
        tokio::pin!(finish);
        assert!(
            timeout(Duration::from_millis(100), &mut finish)
                .await
                .is_err(),
            "worker returned with an unfinished protection call"
        );
        release.send(()).unwrap();
        timeout(WRITE_LIMIT, finish).await.unwrap();
    });
    let listener = server.join().unwrap();
    assert!(matches!(listener.accept(), Err(error) if error.kind() == io::ErrorKind::WouldBlock));
    assert!(
        std::fs::read_to_string(directory.path().join("diagnostics.log"))
            .unwrap()
            .contains("ModelAcquisitionTimedOut")
    );
    assert_private(core, &directory);
}

#[test]
fn blocked_post_protection_authority_read_clears_progress_before_it_returns() {
    let (directory, mut store) = delivery_fixture::extraction_store();
    let mut storage = store.storage().clone();
    storage.protect = model_credentials::core::protect_then_gate_authority;
    store = RegistrationStore::from_storage(storage);
    let (entered, blocked) = oneshot::channel();
    let (release, resume) = blocking::channel();
    store.before_model_authority = Some(model_credentials::core::gate_post_protection_authority(
        entered, resume,
    ));
    let core = Core::start_with_registration(store, true, || {}).unwrap();
    core.set_extraction_enabled(true).unwrap();
    let mut calls = provider::control(&core);
    let (listener, origin) = tls::listen("localhost");
    let service = Service::with_trusted_root(&origin, tls::TEST_CA).unwrap();
    let server = thread::spawn(move || {
        let acceptor = tls::acceptor();
        for _ in 0..2 {
            let stream = acceptor.accept(tls::accept_loopback(&listener)).unwrap();
            let mut stream = BufReader::new(stream);
            model_credentials::assert_request(&mut stream, RECEIVER_TOKEN);
            respond(stream.get_mut(), "200 OK", &bundle("2099-01-01T00:00:00Z"));
        }
        listener
    });
    core.run(with_model_service(
        &core,
        &Default::default(),
        Some(&service),
        async |peer, _| {
            let started = std::time::Instant::now();
            let first = original(&core, peer, 1, "Checking AB07", false, false).await;
            update(&core, &first, ExtractionState::Pending).await;
            timeout(Duration::from_secs(2), blocked)
                .await
                .unwrap()
                .unwrap();
            update(&core, &first, ExtractionState::Finished(None)).await;
            assert!(started.elapsed() < Duration::from_secs(4));
            assert!(calls.try_recv().is_err());
            release.send(()).unwrap();

            let second = original(&core, peer, 2, "Fresh AB07", false, false).await;
            update(&core, &second, ExtractionState::Pending).await;
            infer(&mut calls, "Fresh AB07", (BASE_URL, MODEL, KEY))
                .await
                .send(Ok(Some("AB07".into())))
                .unwrap();
            update(
                &core,
                &second,
                ExtractionState::Finished(Some("AB07".into())),
            )
            .await;
        },
    ));
    let listener = server.join().unwrap();
    assert_idle(&listener);
    assert!(
        std::fs::read_to_string(directory.path().join("diagnostics.log"))
            .unwrap()
            .contains("ModelAcquisitionTimedOut")
    );
    assert_private(core, &directory);
}

#[test]
fn saved_consent_does_not_fetch_until_eligible_delivery_even_across_idle_expiry() {
    static SECOND: AtomicU8 = AtomicU8::new(0);
    let (directory, core) = delivery_fixture::extraction_core();
    core.set_extraction_enabled(true).unwrap();
    let store = core.registration().clone();
    drop(core);
    let core = Core::start_with_registration(store, true, || {}).unwrap();
    assert!(core.settings().enabled);
    let mut calls = provider::control(&core);
    let (listener, origin) = tls::listen("localhost");
    let mut service = Service::with_trusted_root(&origin, tls::TEST_CA).unwrap();
    service.model_clock = || clock(SECOND.load(Ordering::Relaxed));
    let probe = listener.try_clone().unwrap();
    let (expected, accept_next) = blocking::channel();
    let server = thread::spawn(move || {
        let acceptor = tls::acceptor();
        for expiry in ["2026-12-24T10:09:31Z", "2026-12-24T10:20:00Z"] {
            accept_next.recv_timeout(WRITE_LIMIT).unwrap();
            let stream = acceptor.accept(tls::accept_loopback(&listener)).unwrap();
            let mut stream = BufReader::new(stream);
            model_credentials::assert_request(&mut stream, RECEIVER_TOKEN);
            respond(stream.get_mut(), "200 OK", &bundle(expiry));
        }
        listener
    });
    probe.set_nonblocking(true).unwrap();
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    runtime.block_on(with_model_service(
        &core,
        &Default::default(),
        Some(&service),
        async |peer, _| {
            original(&core, peer, 1, "No code", false, false).await;
            assert_stays_idle(&probe).await;
            expected.send(()).unwrap();
            let source = original(&core, peer, 2, "First AB07", false, false).await;
            update(&core, &source, ExtractionState::Pending).await;
            infer(&mut calls, "First AB07", (BASE_URL, MODEL, KEY))
                .await
                .send(Ok(Some("AB07".into())))
                .unwrap();
            update(
                &core,
                &source,
                ExtractionState::Finished(Some("AB07".into())),
            )
            .await;

            tokio::time::pause();
            let mut second = 0;
            for step in [1, 10, 10, 11] {
                second += step;
                SECOND.store(second, Ordering::Relaxed);
                tokio::time::advance(Duration::from_secs(step.into())).await;
                peer.send(Message::Ping(vec![second].into())).await.unwrap();
                assert_eq!(
                    peer.next().await.unwrap().unwrap(),
                    Message::Pong(vec![second].into())
                );
            }
            tokio::time::resume();
            assert_stays_idle(&probe).await;
            original(&core, peer, 3, "Still no code", false, false).await;
            assert_stays_idle(&probe).await;
            assert!(calls.try_recv().is_err());
            expected.send(()).unwrap();
            let source = original(&core, peer, 4, "Later AB07", false, false).await;
            update(&core, &source, ExtractionState::Pending).await;
            infer(&mut calls, "Later AB07", (BASE_URL, MODEL, KEY))
                .await
                .send(Ok(Some("AB07".into())))
                .unwrap();
            update(
                &core,
                &source,
                ExtractionState::Finished(Some("AB07".into())),
            )
            .await;
        },
    ));
    server.join().unwrap();
    assert_private(core, &directory);
}

async fn assert_stays_idle(listener: &std::net::TcpListener) {
    tokio::time::sleep(Duration::from_millis(50)).await;
    assert_idle(listener);
}
