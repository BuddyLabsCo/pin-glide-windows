use std::{
    io::{self, BufReader},
    sync::atomic::{AtomicU8, AtomicUsize, Ordering},
    thread,
};

use serde_json::json;
use time::{OffsetDateTime, format_description::well_known::Rfc3339};

use super::*;
use crate::{
    registration::{Cleanup, RegistrationStatus, RegistrationStore},
    service::{
        Service,
        tests::{socket, tls},
    },
};
#[path = "../../../../../tests/support/model_credentials.rs"]
mod model_credentials;
use model_credentials::{
    BASE_URL, KEY, MODEL, bundle,
    core::{REGIONAL, regional_bundle},
    respond,
};

mod provider_http;
mod timing;

const RECEIVER_TOKEN: &str = "fixture-receiver-secret";

fn assert_idle(listener: &std::net::TcpListener) {
    assert!(matches!(listener.accept(), Err(error) if error.kind() == io::ErrorKind::WouldBlock));
}

pub(super) async fn with_model_service(
    core: &Core,
    inbox: &Arc<Mutex<Inbox>>,
    service: Option<&Service>,
    verify: impl AsyncFnOnce(&mut Peer, &DeliveryWorker),
) {
    let mut worker = model_delivery_worker(core, inbox, service, verify).await;
    timeout(WRITE_LIMIT, worker.finish(async {})).await.unwrap();
}

async fn infer(
    calls: &mut mpsc::UnboundedReceiver<Call>,
    expected_body: &str,
    expected_configuration: (&str, &str, &str),
) -> oneshot::Sender<Result<Option<String>, ()>> {
    call(calls)
        .await
        .expect_built_in(expected_body, expected_configuration)
}

async fn collect_replies<const N: usize>(
    calls: &mut mpsc::UnboundedReceiver<Call>,
    bodies: [&'static str; N],
) -> std::collections::HashMap<&'static str, oneshot::Sender<Result<Option<String>, ()>>> {
    let mut replies = std::collections::HashMap::new();
    let deadline = std::time::Instant::now() + WRITE_LIMIT;
    for _ in bodies {
        let call = loop {
            if let Ok(call) = calls.try_recv() {
                break call;
            }
            assert!(std::time::Instant::now() < deadline, "missing inference");
            tokio::task::yield_now().await;
        };
        let Call::BuiltIn { original, .. } = &call else {
            panic!("expected Built-in inference");
        };
        let body = bodies
            .into_iter()
            .find(|body| *body == original)
            .expect("unexpected SMS");
        let reply = call.expect_built_in(body, (BASE_URL, MODEL, KEY));
        assert!(
            replies.insert(body, reply).is_none(),
            "duplicate inference for {body}"
        );
    }
    replies
}

fn clock(second: u8) -> OffsetDateTime {
    OffsetDateTime::parse("2026-12-24T10:09:00Z", &Rfc3339).unwrap()
        + time::Duration::seconds(i64::from(second))
}

#[test]
fn eligible_messages_acquire_once_and_reuse_the_protected_configuration() {
    static SECOND: AtomicU8 = AtomicU8::new(0);
    let (directory, core) = delivery_fixture::extraction_core();
    let mut calls = provider::control(&core);
    let (listener, origin) = tls::listen("localhost");
    let mut service = Service::with_trusted_root(&origin, tls::TEST_CA).unwrap();
    service.model_clock = || clock(SECOND.load(Ordering::Relaxed));
    let (requested, mut request) = oneshot::channel();
    let (reply, response) = std::sync::mpsc::channel();
    let server = thread::spawn(move || {
        let stream = tls::acceptor()
            .accept(tls::accept_loopback(&listener))
            .unwrap();
        let mut stream = BufReader::new(stream);
        model_credentials::assert_request(&mut stream, RECEIVER_TOKEN);
        requested.send(()).unwrap();
        response.recv_timeout(WRITE_LIMIT).unwrap();
        respond(stream.get_mut(), "200 OK", &bundle("2026-12-24T10:10:00Z"));
        let stream = tls::acceptor()
            .accept(tls::accept_loopback(&listener))
            .unwrap();
        let mut stream = BufReader::new(stream);
        model_credentials::assert_request(&mut stream, RECEIVER_TOKEN);
        assert_eq!(SECOND.load(Ordering::Relaxed), 30);
        respond(
            stream.get_mut(),
            "200 OK",
            &regional_bundle("2026-12-24T10:20:00Z"),
        );
        listener
    });
    core.run(with_model_service(
        &core,
        &Default::default(),
        Some(&service),
        async |peer, _| {
            original(&core, peer, 1, "Disabled AB07", false, false).await;
            core.set_extraction_enabled(true).unwrap();
            original(&core, peer, 2, "No match", false, false).await;
            tokio::time::sleep(Duration::from_millis(50)).await;
            assert!(matches!(
                request.try_recv(),
                Err(oneshot::error::TryRecvError::Empty)
            ));
            let first = original(&core, peer, 3, "First AB07", false, false).await;
            update(&core, &first, ExtractionState::Pending).await;
            request.await.unwrap();
            let concurrent = original(&core, peer, 7, "Concurrent 0192", false, true).await;
            update(&core, &concurrent, ExtractionState::Pending).await;
            reply.send(()).unwrap();
            let mut replies = collect_replies(&mut calls, ["First AB07", "Concurrent 0192"]).await;
            replies
                .remove("Concurrent 0192")
                .unwrap()
                .send(Ok(Some("0192".into())))
                .unwrap();
            update(
                &core,
                &concurrent,
                ExtractionState::Finished(Some("0192".into())),
            )
            .await;
            replies
                .remove("First AB07")
                .unwrap()
                .send(Ok(Some("AB07".into())))
                .unwrap();
            update(
                &core,
                &first,
                ExtractionState::Finished(Some("AB07".into())),
            )
            .await;
            SECOND.store(29, Ordering::Relaxed);
            core.registration().record_cleanup(Cleanup::PairingRemoved {
                receiver_id: "receiver".into(),
                pairing_id: "pair".into(),
                sender_id: "sender".into(),
            });
            let second = original(&core, peer, 4, "Second AB07", true, true).await;
            update(&core, &second, ExtractionState::Pending).await;
            infer(&mut calls, "Second AB07", (BASE_URL, MODEL, KEY))
                .await
                .send(Ok(Some("AB07".into())))
                .unwrap();
            update(
                &core,
                &second,
                ExtractionState::Finished(Some("AB07".into())),
            )
            .await;
            let older = original(&core, peer, 5, "Held AB07", false, true).await;
            update(&core, &older, ExtractionState::Pending).await;
            let reply = infer(&mut calls, "Held AB07", (BASE_URL, MODEL, KEY)).await;
            assert_snapshot_private(&core);
            assert_state_event_private(&core);
            SECOND.store(30, Ordering::Relaxed);
            let refreshed = original(&core, peer, 6, "Refreshed AB07", false, true).await;
            update(&core, &refreshed, ExtractionState::Pending).await;
            infer(&mut calls, "Refreshed AB07", REGIONAL)
                .await
                .send(Ok(Some("AB07".into())))
                .unwrap();
            update(
                &core,
                &refreshed,
                ExtractionState::Finished(Some("AB07".into())),
            )
            .await;
            reply.send(Ok(Some("AB07".into()))).unwrap();
            update(&core, &older, ExtractionState::Finished(None)).await;
            assert!(core.next_event().is_none());
        },
    ));
    let listener = server.join().unwrap();
    assert!(
        matches!(listener.accept(), Err(error) if error.kind() == std::io::ErrorKind::WouldBlock)
    );
    assert_private(core, &directory);
}

#[test]
fn invalid_service_responses_and_failed_protection_end_progress_without_inference() {
    static PROTECT_ATTEMPTS: AtomicUsize = AtomicUsize::new(0);
    let (directory, store) = delivery_fixture::extraction_store();
    let mut storage = store.storage().clone();
    storage.protect = |bytes| {
        PROTECT_ATTEMPTS.fetch_add(1, Ordering::Relaxed);
        assert_eq!(
            bytes,
            KEY.as_bytes(),
            "invalid credentials reached protection"
        );
        Err(io::Error::other(KEY))
    };
    let core = Core::start_with_registration(RegistrationStore::from_storage(storage), true, || {})
        .unwrap();
    let mut calls = provider::control(&core);
    core.set_extraction_enabled(true).unwrap();
    let (listener, origin) = tls::listen("localhost");
    let mut service = Service::with_trusted_root(&origin, tls::TEST_CA).unwrap();
    service.model_clock = || clock(30);
    let valid = bundle("2026-12-24T10:10:01Z");
    let invalid = [
        ("/credential/apiKey", " "),
        ("/credential/expiresAt", "2026-12-24T10:10:00Z"),
        ("/credential/expiresAt", "tomorrow"),
        ("/configuration/model", " "),
        ("/configuration/provider", "another"),
        ("/configuration/region", "another"),
        (
            "/configuration/baseUrl",
            "http://dashscope.aliyuncs.com/compatible-mode/v1",
        ),
        (
            "/configuration/baseUrl",
            "https://dashscope.aliyuncs.com:444/compatible-mode/v1",
        ),
        (
            "/configuration/baseUrl",
            "https://dashscope.aliyuncs.com.example/compatible-mode/v1",
        ),
        (
            "/configuration/baseUrl",
            "https://cn-beijing.maas.aliyuncs.com/compatible-mode/v1",
        ),
        (
            "/configuration/baseUrl",
            "https://user@dashscope.aliyuncs.com/compatible-mode/v1",
        ),
        (
            "/configuration/baseUrl",
            "https://@dashscope.aliyuncs.com/compatible-mode/v1",
        ),
        (
            "/configuration/baseUrl",
            "https://dashscope.aliyuncs.com/another",
        ),
        (
            "/configuration/baseUrl",
            "https://dashscope.aliyuncs.com/other/../compatible-mode/v1",
        ),
        (
            "/configuration/baseUrl",
            "https://dashscope.aliyuncs.com/compatible-mode/v1?",
        ),
        (
            "/configuration/baseUrl",
            "https://dashscope.aliyuncs.com/compatible-mode/v1#",
        ),
    ];
    let count = invalid.len() + 2;
    let server = thread::spawn(move || {
        let acceptor = tls::acceptor();
        let responses = invalid
            .into_iter()
            .map(|(field, value)| {
                let mut invalid = valid.clone();
                *invalid.pointer_mut(field).unwrap() = json!(value);
                ("200 OK", invalid)
            })
            .chain([
                ("503 Service Unavailable", valid.clone()),
                ("200 OK", valid.clone()),
                ("401 Unauthorized", valid.clone()),
            ]);
        for (status, response) in responses {
            let stream = acceptor.accept(tls::accept_loopback(&listener)).unwrap();
            let mut stream = BufReader::new(stream);
            model_credentials::assert_request(&mut stream, RECEIVER_TOKEN);
            respond(stream.get_mut(), status, &response);
        }
        listener
    });
    core.run(with_model_service(
        &core,
        &Default::default(),
        Some(&service),
        async |peer, _| {
            for id in 1..=u8::try_from(count).unwrap() {
                let source = original(&core, peer, id, "Original AB07", false, false).await;
                update(&core, &source, ExtractionState::Pending).await;
                update(&core, &source, ExtractionState::Finished(None)).await;
                assert_snapshot_private(&core);
            }
            assert_state_event_private(&core);
            let denied = original(&core, peer, 50, "Denied AB07", false, false).await;
            update(&core, &denied, ExtractionState::Pending).await;
            update(&core, &denied, ExtractionState::Finished(None)).await;
            let snapshot = core.registration().snapshot().unwrap();
            assert_eq!(snapshot.status, RegistrationStatus::MissingCredential);
            assert_eq!(snapshot.pairings.len(), 2);
            original(&core, peer, 51, "Still delivered AB07", false, true).await;
            assert!(calls.try_recv().is_err());
            assert!(core.next_event().is_none());
        },
    ));
    let listener = server.join().unwrap();
    assert!(matches!(listener.accept(), Err(error) if error.kind() == io::ErrorKind::WouldBlock));
    let log = std::fs::read_to_string(directory.path().join("diagnostics.log")).unwrap();
    assert_eq!(log.matches("ModelAcquisitionFailed").count(), count);
    assert_eq!(PROTECT_ATTEMPTS.load(Ordering::Relaxed), 1);
    assert_private(core, &directory);
}

#[test]
fn a_delayed_acquisition_times_out_and_closes_the_service_request() {
    delayed_acquisition(false);
}

#[test]
fn verified_revocation_cancels_a_delayed_acquisition() {
    delayed_acquisition(true);
}

fn delayed_acquisition(revoke: bool) {
    let (directory, core) = delivery_fixture::extraction_core();
    let inbox = Arc::new(Mutex::new(Inbox::default()));
    core.set_extraction_enabled(true).unwrap();
    let mut calls = provider::control(&core);
    let (listener, origin) = tls::listen("localhost");
    let service = Service::with_trusted_root(&origin, tls::TEST_CA).unwrap();
    let (requested, request) = oneshot::channel();
    let (disconnected, connection_closed) = oneshot::channel();
    let server = thread::spawn(move || {
        let stream = tls::acceptor()
            .accept(tls::accept_loopback(&listener))
            .unwrap();
        let mut stream = BufReader::new(stream);
        model_credentials::assert_request(&mut stream, RECEIVER_TOKEN);
        requested.send(std::time::Instant::now()).unwrap();
        model_credentials::assert_disconnected(&mut stream);
        disconnected.send(()).unwrap();
        listener
    });
    core.run(with_model_service(
        &core,
        &inbox,
        Some(&service),
        async |peer, worker| {
            let source = original(&core, peer, 1, "Delayed AB07", false, false).await;
            update(&core, &source, ExtractionState::Pending).await;
            let started = request.await.unwrap();
            if revoke {
                assert!(matches!(
                    worker.apply_control(
                        core.registration(),
                        "receiver",
                        None,
                        &inbox,
                        "device_revoked",
                        r#"{"type":"device_revoked","version":2,"receiverId":"receiver"}"#,
                    ),
                    Err(DeliveryStatus::Revoked)
                ));
                timeout(Duration::from_secs(1), connection_closed)
                    .await
                    .unwrap()
                    .unwrap();
                assert!(started.elapsed() < Duration::from_secs(3));
            } else {
                update(&core, &source, ExtractionState::Finished(None)).await;
                assert!(
                    (Duration::from_secs(2)..Duration::from_secs(4)).contains(&started.elapsed())
                );
                connection_closed.await.unwrap();
            }
            assert!(calls.try_recv().is_err());
            assert!(inbox.lock().unwrap().latest().is_none());
            assert!(core.next_event().is_none());
        },
    ));
    let listener = server.join().unwrap();
    assert!(matches!(listener.accept(), Err(error) if error.kind() == io::ErrorKind::WouldBlock));
    assert_private(core, &directory);
}

const PRIVATE_MARKERS: [&str; 6] = [KEY, MODEL, RECEIVER_TOKEN, REGIONAL.2, REGIONAL.1, BASE_URL];

fn assert_snapshot_private(core: &Core) {
    assert_public_text(&format!(
        "{:?} {:?} {:?}",
        core.snapshot(),
        core.settings(),
        core.registration().snapshot()
    ));
}

fn assert_state_event_private(core: &Core) {
    let status = DeliveryStatus::Connecting;
    core.commands.submit(Command::Delivery(status)).unwrap();
    let Some(Event::State(snapshot)) = core.next_event() else {
        panic!("expected a live Core state event");
    };
    assert_eq!(snapshot.delivery, status);
    assert_event_private(&Event::State(snapshot));
}

pub(super) fn assert_event_private(event: &Event) {
    match event {
        Event::State(snapshot) => assert_public_text(&format!("{snapshot:?}")),
        Event::Original(sms) => {
            for field in [
                &sms.original.body,
                &sms.original.pairing_id,
                &sms.sender_name,
            ] {
                assert_public_text(field);
            }
        }
        Event::PopupUpdate(update) => {
            if let ExtractionState::Finished(Some(code)) = &update.state {
                assert_public_text(code);
            }
        }
        Event::Refresh => {}
    }
}

fn assert_public_text(text: &str) {
    assert!(PRIVATE_MARKERS.iter().all(|marker| !text.contains(marker)));
}

fn assert_private(core: Core, directory: &tempfile::TempDir) {
    assert_snapshot_private(&core);
    drop(core);
    let files: Vec<_> = directory
        .path()
        .read_dir()
        .unwrap()
        .map(|file| std::fs::read(file.unwrap().path()).unwrap())
        .collect();
    for marker in PRIVATE_MARKERS {
        for contents in &files {
            assert!(
                !contents
                    .windows(marker.len())
                    .any(|bytes| bytes == marker.as_bytes())
            );
        }
    }
}
