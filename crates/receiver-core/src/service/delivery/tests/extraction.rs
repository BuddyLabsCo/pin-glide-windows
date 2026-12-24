use super::*;
use crate::{
    Command, Core, Event, ModelSource,
    delivery::{ExtractionState, Inbox, PopupClose, PopupSource},
    registration::DeliveryRejection,
};

#[path = "../../../../tests/support/extraction_delivery.rs"]
mod delivery_fixture;
#[path = "../../../../tests/support/extraction.rs"]
mod provider;
#[path = "../../../../tests/support/model_replies.rs"]
mod reply_cases;
use provider::Call;
use tokio::sync::{mpsc, oneshot};

mod built_in;
mod custom_http;
mod ordering;
mod races;

type Peer = WebSocketStream<DuplexStream>;
async fn with_delivery(
    core: &Core,
    inbox: &Arc<Mutex<Inbox>>,
    verify: impl AsyncFnOnce(&mut Peer, &DeliveryWorker),
) {
    with_model_service(core, inbox, None, verify).await;
}

use built_in::with_model_service;

async fn model_delivery_worker(
    core: &Core,
    inbox: &Arc<Mutex<Inbox>>,
    service: Option<&crate::service::Service>,
    verify: impl AsyncFnOnce(&mut Peer, &DeliveryWorker),
) -> DeliveryWorker {
    let worker = DeliveryWorker::default();
    let credential = core.registration().receiver_credential().unwrap();
    let queue = worker.start_authenticated(
        core.registration(),
        "receiver",
        inbox.clone(),
        OriginalTarget::Events(core.commands.clone()),
        service.map(|service| (service, &credential)),
        || None,
    );
    let (client, peer) = tokio::io::duplex(4096);
    let socket = WebSocketStream::from_raw_socket(client, Role::Client, None).await;
    let mut peer = WebSocketStream::from_raw_socket(peer, Role::Server, None).await;
    let mut host = TestHost;
    let mut transport = Transport::new(socket, &TestHost, queue);
    timeout(WRITE_LIMIT * 10, async {
        let verify = verify(&mut peer, &worker);
        tokio::pin!(verify);
        tokio::select! {
            loss = transport.run(&mut host) => {
                assert_eq!(loss.status, DeliveryStatus::Disconnected);
                verify.await;
            }
            () = &mut verify => {}
        }
    })
    .await
    .unwrap();
    drop(transport);
    worker
}

async fn next_sms_event(core: &Core) -> Event {
    let deadline = std::time::Instant::now() + WRITE_LIMIT;
    loop {
        if let Some(event) = core.next_event() {
            built_in::assert_event_private(&event);
            if matches!(event, Event::Original(_) | Event::PopupUpdate(_)) {
                return event;
            }
        }
        assert!(
            std::time::Instant::now() < deadline,
            "expected a Core SMS event"
        );
        tokio::task::yield_now().await;
    }
}

async fn original(
    core: &Core,
    peer: &mut Peer,
    id: u8,
    body: &str,
    test: bool,
    other: bool,
) -> PopupSource {
    send_delivery(peer, id, body, test, other).await;
    read_original(core, body).await
}

async fn send_delivery(peer: &mut Peer, id: u8, body: &str, test: bool, other: bool) {
    peer.send(delivery_fixture::extraction_message(id, body, test, other))
        .await
        .unwrap();
    assert_receipt(peer.next().await.unwrap().unwrap(), &id.to_string());
}

async fn read_original(core: &Core, body: &str) -> PopupSource {
    let Event::Original(sms) = next_sms_event(core).await else {
        panic!("expected original for {body}")
    };
    assert_eq!(sms.original.body, body);
    sms.source
}

async fn update(core: &Core, source: &PopupSource, expected: ExtractionState) {
    let Event::PopupUpdate(update) = next_sms_event(core).await else {
        panic!("expected a popup update")
    };
    assert_eq!(update.source.order(), source.order());
    assert!(update.state == expected);
}

async fn call(calls: &mut mpsc::UnboundedReceiver<Call>) -> Call {
    timeout(WRITE_LIMIT, calls.recv()).await.unwrap().unwrap()
}

async fn acquire(calls: &mut mpsc::UnboundedReceiver<Call>) -> oneshot::Sender<Result<(), ()>> {
    let Call::Acquire(reply) = call(calls).await else {
        panic!("expected acquisition")
    };
    reply
}

async fn inference(
    calls: &mut mpsc::UnboundedReceiver<Call>,
    body: &str,
) -> oneshot::Sender<Result<Option<String>, ()>> {
    let Call::Infer(original, reply) = call(calls).await else {
        panic!("expected inference")
    };
    assert_eq!(original, body);
    reply
}

#[test]
fn eligible_authenticated_delivery_publishes_one_pending_event_for_the_original() {
    let (_directory, core) = delivery_fixture::extraction_core();
    let mut calls = provider::control(&core);
    core.run(with_delivery(
        &core,
        &Default::default(),
        async |peer, _| {
            original(&core, peer, 1, "Disabled 2026", false, false).await;
            core.set_model_source(ModelSource::Custom).unwrap();
            core.set_extraction_enabled(true).unwrap();
            original(&core, peer, 2, "Unconfigured AB07", true, false).await;
            assert!(calls.try_recv().is_err());
            core.set_model_source(ModelSource::BuiltIn).unwrap();
            for (index, body) in [
                "123",
                "ABCD",
                "123456789",
                "ABCDEFGHI9",
                "12-34",
                "code123456",
                "１２３４",
            ]
            .into_iter()
            .enumerate()
            {
                original(&core, peer, 3 + index as u8, body, false, false).await;
            }
            assert!(calls.try_recv().is_err());
            for (index, body) in [
                "G-038271",
                "Notice AB07",
                "Year 2026",
                "Order 12345678",
                "ref_0192_",
                "验证码123456",
                "Order 123456789, ref 0809",
                "AB07 and 0192",
            ]
            .into_iter()
            .enumerate()
            {
                let source =
                    original(&core, peer, 20 + index as u8, body, index % 2 == 0, false).await;
                update(&core, &source, ExtractionState::Pending).await;
                acquire(&mut calls).await.send(Ok(())).unwrap();
                inference(&mut calls, body).await.send(Ok(None)).unwrap();
                update(&core, &source, ExtractionState::Finished(None)).await;
            }
            assert!(calls.try_recv().is_err());
            assert!(core.next_event().is_none());
        },
    ));
}

#[test]
fn concurrent_extractions_keep_separate_acquisition_and_inference_deadlines() {
    let (directory, core) = delivery_fixture::extraction_core();
    let mut calls = provider::control(&core);
    core.set_extraction_enabled(true).unwrap();
    let clock = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .start_paused(true)
        .build()
        .unwrap();
    clock.block_on(with_delivery(
        &core,
        &Default::default(),
        async |peer, _| {
            let first = original(&core, peer, 1, "First AB07", false, false).await;
            update(&core, &first, ExtractionState::Pending).await;
            let first_key = acquire(&mut calls).await;
            tokio::time::advance(Duration::from_secs(2)).await;
            let second = original(&core, peer, 2, "Second 0192", true, false).await;
            update(&core, &second, ExtractionState::Pending).await;
            let second_key = acquire(&mut calls).await;
            tokio::time::advance(Duration::from_secs(1)).await;
            update(&core, &first, ExtractionState::Finished(None)).await;
            assert!(first_key.is_closed());
            assert!(!second_key.is_closed());
            tokio::time::advance(Duration::from_secs(1)).await;
            second_key.send(Ok(())).unwrap();
            let second_inference = inference(&mut calls, "Second 0192").await;
            tokio::time::advance(Duration::from_secs(2)).await;
            assert!(core.next_event().is_none());
            assert!(!second_inference.is_closed());
            tokio::time::advance(Duration::from_secs(1)).await;
            update(&core, &second, ExtractionState::Finished(None)).await;
            assert!(second_inference.is_closed());
            assert!(calls.try_recv().is_err());
        },
    ));
    let log = std::fs::read_to_string(directory.path().join("diagnostics.log")).unwrap();
    assert!(
        log.contains(" ModelAcquisitionTimedOut\n") && log.contains(" ModelInferenceTimedOut\n")
    );
}

#[test]
fn saved_custom_configuration_survives_edits_and_disable_preserves_completed_results() {
    let (directory, core) = delivery_fixture::extraction_core();
    core.set_extraction_enabled(true).unwrap();
    core.set_model_source(ModelSource::Custom).unwrap();
    core.save_custom_model(
        "https://first.example/v1",
        "first-model",
        "",
        Some("fixture-first-key"),
    )
    .unwrap();
    let storage = core.storage().clone();
    drop(core);
    let core = Core::start(storage, true, || {}).unwrap();
    let mut calls = provider::control(&core);
    let inbox = Arc::new(Mutex::new(Inbox::default()));
    core.run(with_delivery(&core, &inbox, async |peer, _| {
        let first = original(&core, peer, 1, "First AB07", false, false).await;
        update(&core, &first, ExtractionState::Pending).await;
        core.save_custom_model(
            "https://second.example/v1",
            "second-model",
            "low",
            Some("fixture-second-key"),
        )
        .unwrap();
        let Call::Custom(body, config, key, first_result) = call(&mut calls).await else {
            panic!("expected Custom")
        };
        assert_eq!(
            (
                body.as_str(),
                config.base_url.as_str(),
                config.model_name.as_str(),
                config.reasoning_effort,
                key.as_str()
            ),
            (
                "First AB07",
                "https://first.example/v1",
                "first-model",
                None,
                "fixture-first-key"
            )
        );
        let second = original(&core, peer, 2, "Second 0192", true, true).await;
        update(&core, &second, ExtractionState::Pending).await;
        let Call::Custom(body, config, key, mut second_result) = call(&mut calls).await else {
            panic!("expected Custom")
        };
        assert_eq!(
            (
                body.as_str(),
                config.model_name.as_str(),
                config.reasoning_effort.as_deref(),
                key.as_str()
            ),
            (
                "Second 0192",
                "second-model",
                Some("low"),
                "fixture-second-key"
            )
        );
        core.set_model_source(ModelSource::BuiltIn).unwrap();
        first_result.send(Ok(Some("AB07".into()))).unwrap();
        update(
            &core,
            &first,
            ExtractionState::Finished(Some("AB07".into())),
        )
        .await;
        core.set_extraction_enabled(false).unwrap();
        update(&core, &second, ExtractionState::Finished(None)).await;
        timeout(WRITE_LIMIT, second_result.closed()).await.unwrap();
        assert!(second_result.send(Ok(Some("0192".into()))).is_err());
        assert_eq!(inbox.lock().unwrap().latest(), Some("AB07"));

        core.set_extraction_enabled(true).unwrap();
        let before_lock = original(&core, peer, 3, "Before lock 038271", true, false).await;
        update(&core, &before_lock, ExtractionState::Pending).await;
        let key = acquire(&mut calls).await;
        core.commands.submit(Command::SessionLocked).unwrap();
        assert_eq!(before_lock.closed(), Some(PopupClose::Locked));
        key.send(Ok(())).unwrap();
        inference(&mut calls, "Before lock 038271")
            .await
            .send(Ok(Some("038271".into())))
            .unwrap();
        timeout(WRITE_LIMIT, async {
            while inbox.lock().unwrap().latest() != Some("038271") {
                tokio::task::yield_now().await;
            }
        })
        .await
        .unwrap();
        assert!(core.next_event().is_none());
    }));
    let saved = std::fs::read_to_string(directory.path().join("core-settings.json")).unwrap();
    for marker in [
        "First AB07",
        "fixture-first-key",
        "fixture-second-key",
        "038271",
    ] {
        assert!(!saved.contains(marker));
    }
}

#[test]
fn authority_popup_ownership_and_shutdown_drop_only_the_right_work() {
    for shutdown in [false, true] {
        let (_directory, core) = delivery_fixture::extraction_core();
        let inbox = Arc::new(Mutex::new(Inbox::default()));
        let mut calls = provider::control(&core);
        core.set_extraction_enabled(true).unwrap();
        let mut shutdown_request = None;
        core.run(with_delivery(&core, &inbox, async |peer, worker| {
            let survivor = original(&core, peer, 1, "Tablet 0192", true, true).await;
            update(&core, &survivor, ExtractionState::Pending).await;
            acquire(&mut calls).await.send(Ok(())).unwrap();
            let mut tablet = inference(&mut calls, "Tablet 0192").await;
            for (index, reason) in [
                PopupClose::Dismissed,
                PopupClose::Expired,
                PopupClose::Evicted,
            ]
            .into_iter()
            .enumerate()
            {
                let source =
                    original(&core, peer, 2 + index as u8, "Phone AB07", false, false).await;
                update(&core, &source, ExtractionState::Pending).await;
                let mut key = acquire(&mut calls).await;
                core.commands
                    .submit(Command::PopupClosed {
                        order: source.order(),
                        reason,
                    })
                    .unwrap();
                timeout(WRITE_LIMIT, key.closed()).await.unwrap();
                assert!(key.send(Ok(())).is_err());
                assert!(!tablet.is_closed());
            }
            let removed = original(&core, peer, 5, "Removed AB07", false, false).await;
            update(&core, &removed, ExtractionState::Pending).await;
            let mut key = acquire(&mut calls).await;
            let senders = core
                .registration()
                .watch_pairing_senders("receiver", &inbox)
                .unwrap();
            assert_eq!(worker.apply_control(
                core.registration(), "receiver", Some(&senders), &inbox, "pairing_removed",
                r#"{"type":"pairing_removed","version":2,"pairingId":"pair","senderId":"sender"}"#,
            ), Ok(true));
            timeout(WRITE_LIMIT, key.closed()).await.unwrap();
            assert!(key.send(Ok(())).is_err() && !removed.is_active());
            assert!(survivor.is_active() && !tablet.is_closed());
            if shutdown {
                core.stop();
                shutdown_request = Some(tablet);
                return;
            } else {
                assert_eq!(
                    worker.apply_control(
                        core.registration(),
                        "receiver",
                        Some(&senders),
                        &inbox,
                        "device_revoked",
                        r#"{"type":"device_revoked","version":2,"receiverId":"receiver"}"#,
                    ),
                    Err(DeliveryStatus::Revoked)
                );
            }
            timeout(WRITE_LIMIT, tablet.closed()).await.unwrap();
            assert!(tablet.send(Ok(Some("0192".into()))).is_err());
            assert!(inbox.lock().unwrap().latest().is_none());
            assert!(core.next_event().is_none());
        }));
        if let Some(request) = shutdown_request {
            assert!(
                request.is_closed(),
                "the delivery worker returned before releasing inference"
            );
            assert!(request.send(Ok(Some("0192".into()))).is_err());
            assert!(inbox.lock().unwrap().latest().is_none());
            assert!(core.next_event().is_none());
        }
    }
}

#[test]
fn processing_diagnostics_share_the_delivery_limit_and_survive_write_failure() {
    let (directory, mut store) = delivery_fixture::extraction_store();
    let (attempts, mut attempted) = mpsc::unbounded_channel();
    store.extraction_diagnostic = Some(attempts);
    let core = Core::start_with_registration(store, true, || {}).unwrap();
    let markers = ["PRIVATE_SYNTHETIC_BODY", "AB07", "fixture-receiver-secret"];
    let log = directory.path().join("diagnostics.log");
    std::fs::write(&log, vec![b'x'; 16 * 1024 - 37]).unwrap();
    core.registration()
        .record_delivery_rejection(DeliveryRejection::InvalidEnvelope)
        .unwrap();
    assert_eq!(std::fs::metadata(&log).unwrap().len(), 16 * 1024);
    let mut calls = provider::control(&core);
    core.set_extraction_enabled(true).unwrap();
    let inbox = Arc::new(Mutex::new(Inbox::default()));
    core.run(with_delivery(&core, &inbox, async |peer, _| {
        for id in 1..=3 {
            let source =
                original(&core, peer, id, "PRIVATE_SYNTHETIC_BODY AB07", true, false).await;
            update(&core, &source, ExtractionState::Pending).await;
            acquire(&mut calls).await.send(Ok(())).unwrap();
            let result = inference(&mut calls, "PRIVATE_SYNTHETIC_BODY AB07").await;
            let code = (id == 3).then(|| "AB07".to_owned());
            result
                .send(if id == 3 { Ok(code.clone()) } else { Err(()) })
                .unwrap();
            update(&core, &source, ExtractionState::Finished(code)).await;
            if id < 3 {
                assert_eq!(
                    timeout(WRITE_LIMIT, attempted.recv()).await.unwrap(),
                    Some(id == 1)
                );
            }
            if id == 1 {
                let content = std::fs::read_to_string(&log).unwrap();
                let (timestamp, category) =
                    content.strip_suffix('\n').unwrap().split_once(' ').unwrap();
                let timestamp = time::OffsetDateTime::parse(
                    timestamp,
                    &time::format_description::well_known::Rfc3339,
                )
                .unwrap();
                assert_eq!(timestamp.offset(), time::UtcOffset::UTC);
                assert_eq!(category, "ModelInferenceFailed");
                assert!(markers.iter().all(|marker| !content.contains(marker)));
                std::fs::remove_file(&log).unwrap();
                std::fs::create_dir(&log).unwrap();
            }
        }
    }));
    assert_eq!(inbox.lock().unwrap().latest(), Some("AB07"));
    std::fs::remove_dir(&log).unwrap();
    core.registration()
        .record_delivery_rejection(DeliveryRejection::InvalidEnvelope)
        .unwrap();
    for entry in std::fs::read_dir(directory.path()).unwrap() {
        let content = std::fs::read_to_string(entry.unwrap().path()).unwrap();
        for marker in markers {
            assert!(!content.contains(marker));
        }
    }
}
