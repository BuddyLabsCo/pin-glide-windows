use std::{
    io::{self, BufReader, Read, Write},
    sync::atomic::{AtomicU8, AtomicUsize, Ordering},
    thread,
};

use serde_json::{Value, json};
use time::{OffsetDateTime, format_description::well_known::Rfc3339};

use super::*;
use crate::{
    CustomModel, ExtractionProvider, Inference,
    registration::{Cleanup, RegistrationStatus, RegistrationStore},
    service::{
        Service,
        tests::{socket, tls},
    },
};

const KEY: &str = "synthetic-temporary-model-key";
const MODEL: &str = "synthetic-bailian-model";
const BASE_URL: &str = "https://dashscope.aliyuncs.com/compatible-mode/v1";
const REGIONAL_BASE_URL: &str = "https://test.cn-beijing.maas.aliyuncs.com/compatible-mode/v1";

type HeldInference = oneshot::Sender<oneshot::Sender<Option<String>>>;

#[derive(Default)]
struct InferenceCheck {
    held: Mutex<Option<HeldInference>>,
}

impl ExtractionProvider for InferenceCheck {
    fn acquire(&self) -> crate::Acquisition<'_> {
        panic!("expected real credential acquisition");
    }

    fn infer_built_in<'a>(
        &'a self,
        base_url: &'a str,
        model: &'a str,
        key: &'a str,
        body: &'a str,
    ) -> Inference<'a> {
        let expected = if body.starts_with("Refreshed") {
            (REGIONAL_BASE_URL, "regional-model", "other-temporary-key")
        } else {
            (BASE_URL, MODEL, KEY)
        };
        assert_eq!((base_url, model, key), expected);
        assert!(body.contains("AB07"));
        if body.starts_with("Held") {
            let (reply, result) = oneshot::channel();
            self.held
                .lock()
                .unwrap()
                .take()
                .unwrap()
                .send(reply)
                .unwrap();
            return Box::pin(async { result.await.map_err(|_| ()) });
        }
        Box::pin(async { Ok(Some("AB07".into())) })
    }

    fn infer_custom<'a>(&'a self, _: &'a CustomModel, _: &'a str, _: &'a str) -> Inference<'a> {
        panic!("expected Built-in inference");
    }
}

fn bundle(expires_at: &str) -> Value {
    json!({
        "credential": {"apiKey": KEY, "expiresAt": expires_at},
        "configuration": {
            "baseUrl": format!("{BASE_URL}///"),
            "model": MODEL, "provider": "bailian", "region": "cn-beijing"
        }
    })
}

fn clock(second: u8) -> OffsetDateTime {
    OffsetDateTime::parse("2026-12-24T10:09:00Z", &Rfc3339).unwrap()
        + time::Duration::seconds(i64::from(second))
}

#[test]
fn eligible_messages_acquire_once_and_reuse_the_protected_configuration() {
    static SECOND: AtomicU8 = AtomicU8::new(0);
    let (directory, core) = delivery_fixture::extraction_core();
    let (hold, held) = oneshot::channel();
    core.set_test_extraction_provider(Arc::new(InferenceCheck {
        held: Mutex::new(Some(hold)),
    }));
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
        assert_request(&mut stream);
        requested.send(()).unwrap();
        response.recv_timeout(WRITE_LIMIT).unwrap();
        respond(stream.get_mut(), "200 OK", &bundle("2026-12-24T10:10:00Z"));
        let stream = tls::acceptor()
            .accept(tls::accept_loopback(&listener))
            .unwrap();
        let mut stream = BufReader::new(stream);
        assert_request(&mut stream);
        assert_eq!(SECOND.load(Ordering::Relaxed), 30);
        let mut refreshed = bundle("2026-12-24T10:20:00Z");
        refreshed["configuration"]["baseUrl"] =
            json!("https://test.cn-beijing.maas.aliyuncs.com:443/compatible-mode/v1/");
        refreshed["configuration"]["model"] = json!("regional-model");
        refreshed["credential"]["apiKey"] = json!("other-temporary-key");
        respond(stream.get_mut(), "200 OK", &refreshed);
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
            reply.send(()).unwrap();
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
            update(
                &core,
                &second,
                ExtractionState::Finished(Some("AB07".into())),
            )
            .await;
            let older = original(&core, peer, 5, "Held AB07", false, true).await;
            update(&core, &older, ExtractionState::Pending).await;
            let reply = held.await.unwrap();
            SECOND.store(30, Ordering::Relaxed);
            let refreshed = original(&core, peer, 6, "Refreshed AB07", false, true).await;
            update(&core, &refreshed, ExtractionState::Pending).await;
            update(
                &core,
                &refreshed,
                ExtractionState::Finished(Some("AB07".into())),
            )
            .await;
            reply.send(Some("AB07".into())).unwrap();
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
    core.set_test_extraction_provider(Arc::new(InferenceCheck::default()));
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
            assert_request(&mut stream);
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
            }
            let denied = original(&core, peer, 50, "Denied AB07", false, false).await;
            update(&core, &denied, ExtractionState::Pending).await;
            update(&core, &denied, ExtractionState::Finished(None)).await;
            let snapshot = core.registration().snapshot().unwrap();
            assert_eq!(snapshot.status, RegistrationStatus::MissingCredential);
            assert_eq!(snapshot.pairings.len(), 2);
            original(&core, peer, 51, "Still delivered AB07", false, true).await;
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
    core.set_test_extraction_provider(Arc::new(InferenceCheck::default()));
    let (listener, origin) = tls::listen("localhost");
    let service = Service::with_trusted_root(&origin, tls::TEST_CA).unwrap();
    let (requested, request) = oneshot::channel();
    let (disconnected, connection_closed) = oneshot::channel();
    let server = thread::spawn(move || {
        let stream = tls::acceptor()
            .accept(tls::accept_loopback(&listener))
            .unwrap();
        let mut stream = BufReader::new(stream);
        assert_request(&mut stream);
        requested.send(std::time::Instant::now()).unwrap();
        let result = stream.read(&mut [0u8]);
        assert!(
            matches!(result, Ok(0))
                || matches!(result, Err(error) if matches!(
                    error.kind(), io::ErrorKind::UnexpectedEof | io::ErrorKind::ConnectionReset | io::ErrorKind::ConnectionAborted
                )),
            "expected the pending HTTP request to close"
        );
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
            } else {
                update(&core, &source, ExtractionState::Finished(None)).await;
                assert!(
                    (Duration::from_secs(2)..Duration::from_secs(4)).contains(&started.elapsed())
                );
            }
            connection_closed.await.unwrap();
            assert!(inbox.lock().unwrap().latest().is_none());
            assert!(core.next_event().is_none());
        },
    ));
    let listener = server.join().unwrap();
    assert!(matches!(listener.accept(), Err(error) if error.kind() == io::ErrorKind::WouldBlock));
    assert_private(core, &directory);
}

fn assert_private(core: Core, directory: &tempfile::TempDir) {
    let snapshot = format!("{:?} {:?}", core.snapshot(), core.settings());
    drop(core);
    let files: Vec<_> = directory
        .path()
        .read_dir()
        .unwrap()
        .map(|file| std::fs::read(file.unwrap().path()).unwrap())
        .collect();
    for marker in [KEY, MODEL, "fixture-receiver-secret", "other-temporary-key"] {
        assert!(!snapshot.contains(marker));
        for contents in &files {
            assert!(
                !contents
                    .windows(marker.len())
                    .any(|bytes| bytes == marker.as_bytes())
            );
        }
    }
}

fn assert_request(stream: &mut impl std::io::BufRead) {
    let (line, headers, body) = socket::read_request_parts(stream);
    assert_eq!(line, "POST /v2/model/credentials HTTP/1.1\r\n");
    assert_eq!(
        headers
            .iter()
            .filter_map(|header| {
                let (name, value) = header.split_once(':')?;
                name.eq_ignore_ascii_case("authorization")
                    .then_some(value.trim())
            })
            .collect::<Vec<_>>(),
        ["Bearer fixture-receiver-secret"]
    );
    assert!(headers.iter().all(|header| {
        !header
            .to_ascii_lowercase()
            .starts_with("transfer-encoding:")
    }));
    assert!(body.is_empty());
}

fn respond(stream: &mut impl Write, status: &str, body: &Value) {
    let body = body.to_string();
    write!(stream, "HTTP/1.1 {status}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}", body.len()).unwrap();
    stream.flush().unwrap();
}
