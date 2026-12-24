use super::*;

pub(super) fn pause_once(
    entered: oneshot::Sender<()>,
    release: std::sync::mpsc::Receiver<()>,
) -> Arc<dyn Fn() + Send + Sync> {
    let pause = Mutex::new(Some((entered, release)));
    Arc::new(move || {
        if let Some((entered, release)) = pause.lock().unwrap().take() {
            entered.send(()).unwrap();
            release.recv_timeout(WRITE_LIMIT * 2).unwrap();
        }
    })
}

#[test]
fn queued_delivery_retains_consent_and_custom_origin_across_authentication() {
    for enabled in [false, true] {
        let (_directory, mut store) = delivery_fixture::extraction_store();
        let (enter, entered) = oneshot::channel();
        let (release, wait) = std::sync::mpsc::channel();
        store.before_parse = Some(pause_once(enter, wait));
        let core = Core::start_with_registration(store, true, || {}).unwrap();
        let mut calls = provider::control(&core);
        core.set_model_source(ModelSource::Custom).unwrap();
        if enabled {
            core.set_extraction_enabled(true).unwrap();
            core.save_custom_model(
                "https://previous.example/v1",
                "previous",
                "",
                Some("previous-key"),
            )
            .unwrap();
        }
        core.run(with_delivery(
            &core,
            &Default::default(),
            async |peer, _| {
                send_delivery(peer, 1, "Queued AB07", false, false).await;
                entered.await.unwrap();
                core.set_extraction_enabled(true).unwrap();
                core.save_custom_model("https://next.example/v1", "next", "", Some("next-key"))
                    .unwrap();
                release.send(()).unwrap();
                let queued = read_original(&core, "Queued AB07").await;
                if enabled {
                    update(&core, &queued, ExtractionState::Pending).await;
                    let Call::Custom(body, model, key, reply) = call(&mut calls).await else {
                        panic!("expected the captured Custom provider")
                    };
                    assert_eq!(
                        (body.as_str(), model.base_url.as_str(), key.as_str()),
                        ("Queued AB07", "https://previous.example/v1", "previous-key")
                    );
                    reply.send(Ok(None)).unwrap();
                    update(&core, &queued, ExtractionState::Finished(None)).await;
                }
                let next = original(&core, peer, 2, "Later 0192", false, false).await;
                update(&core, &next, ExtractionState::Pending).await;
                let Call::Custom(body, model, key, reply) = call(&mut calls).await else {
                    panic!("expected the new Custom provider")
                };
                assert_eq!(
                    (body.as_str(), model.base_url.as_str(), key.as_str()),
                    ("Later 0192", "https://next.example/v1", "next-key")
                );
                reply.send(Ok(None)).unwrap();
                update(&core, &next, ExtractionState::Finished(None)).await;
                assert!(calls.try_recv().is_err());
            },
        ));
    }
}

#[test]
fn disabling_while_authority_is_paused_keeps_the_original_without_progress() {
    let (_directory, mut store) = delivery_fixture::extraction_store();
    let (enter, entered) = oneshot::channel();
    let (release, wait) = std::sync::mpsc::channel();
    store.before_model_authority = Some(pause_once(enter, wait));
    let core = Core::start_with_registration(store, true, || {}).unwrap();
    let mut calls = provider::control(&core);
    core.set_extraction_enabled(true).unwrap();
    core.run(with_delivery(
        &core,
        &Default::default(),
        async |peer, _| {
            send_delivery(peer, 1, "Checking AB07", false, false).await;
            entered.await.unwrap();
            core.set_extraction_enabled(false).unwrap();
            release.send(()).unwrap();
            read_original(&core, "Checking AB07").await;
            original(&core, peer, 2, "Disabled 0192", false, false).await;
            assert!(core.next_event().is_none());
            assert!(calls.try_recv().is_err());
        },
    ));
}

#[test]
fn rejecting_the_receiver_credential_cancels_extraction_and_preserves_originals() {
    let (_directory, core) = delivery_fixture::extraction_core();
    let credential = core.registration().receiver_credential().unwrap();
    let mut calls = provider::control(&core);
    core.set_extraction_enabled(true).unwrap();
    let inbox = Arc::new(Mutex::new(Inbox::default()));
    core.run(with_delivery(&core, &inbox, async |peer, _| {
        let source = original(&core, peer, 1, "Extracting AB07", false, false).await;
        update(&core, &source, ExtractionState::Pending).await;
        acquire(&mut calls).await.send(Ok(())).unwrap();
        let request = inference(&mut calls, "Extracting AB07").await;

        credential.reject();

        update(&core, &source, ExtractionState::Finished(None)).await;
        assert!(request.is_closed());
        assert!(source.is_active());
        original(&core, peer, 2, "Still delivered 0192", false, false).await;
        assert!(core.next_event().is_none());
        assert!(calls.try_recv().is_err());
        assert!(inbox.lock().unwrap().latest().is_none());
    }));
}

#[test]
fn disabling_discards_queued_loading_and_preserves_originals_and_completed_results() {
    let (_directory, core) = delivery_fixture::extraction_core();
    let mut calls = provider::control(&core);
    core.set_extraction_enabled(true).unwrap();
    let inbox = Arc::new(Mutex::new(Inbox::default()));
    core.run(with_delivery(&core, &inbox, async |peer, _| {
        send_delivery(peer, 1, "Completed AB07", false, false).await;
        acquire(&mut calls).await.send(Ok(())).unwrap();
        inference(&mut calls, "Completed AB07")
            .await
            .send(Ok(Some("AB07".into())))
            .unwrap();
        timeout(WRITE_LIMIT, async {
            while inbox.lock().unwrap().latest() != Some("AB07") {
                tokio::task::yield_now().await;
            }
        })
        .await
        .unwrap();
        send_delivery(peer, 2, "Canceled 0192", false, false).await;
        acquire(&mut calls).await.send(Ok(())).unwrap();
        let request = inference(&mut calls, "Canceled 0192").await;
        core.set_extraction_enabled(false).unwrap();
        core.commands.submit(Command::Refresh).unwrap();
        let completed = read_original(&core, "Completed AB07").await;
        update(
            &core,
            &completed,
            ExtractionState::Finished(Some("AB07".into())),
        )
        .await;
        let canceled = read_original(&core, "Canceled 0192").await;
        update(&core, &canceled, ExtractionState::Finished(None)).await;
        assert!(request.is_closed());
        assert_eq!(inbox.lock().unwrap().latest(), Some("AB07"));
    }));
}
