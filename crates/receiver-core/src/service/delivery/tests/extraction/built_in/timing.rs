use std::sync::mpsc as blocking;

use super::*;

#[test]
fn stalled_protection_expires_before_publication_and_the_next_message_fetches_again() {
    type Gate = (oneshot::Sender<()>, blocking::Receiver<()>);
    static PROTECTION: Mutex<Option<Gate>> = Mutex::new(None);
    let (directory, store) = delivery_fixture::extraction_store();
    let mut storage = store.storage().clone();
    let (started, adapter_started) = oneshot::channel();
    let (release, unblocked) = blocking::channel();
    *PROTECTION.lock().unwrap() = Some((started, unblocked));
    storage.protect = |bytes| {
        let gate = PROTECTION.lock().unwrap().take();
        if let Some((started, unblocked)) = gate {
            started.send(()).unwrap();
            unblocked.recv_timeout(WRITE_LIMIT).unwrap();
        }
        assert_eq!(bytes, KEY.as_bytes());
        Ok(bytes.iter().map(|byte| !byte).collect())
    };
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
    core.run(with_model_service(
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
            assert!(calls.try_recv().is_err());
        },
    ));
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
            assert_idle(&probe).await;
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
            assert_idle(&probe).await;
            original(&core, peer, 3, "Still no code", false, false).await;
            assert_idle(&probe).await;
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

async fn assert_idle(listener: &std::net::TcpListener) {
    tokio::time::sleep(Duration::from_millis(50)).await;
    assert!(matches!(listener.accept(), Err(error) if error.kind() == io::ErrorKind::WouldBlock));
}
