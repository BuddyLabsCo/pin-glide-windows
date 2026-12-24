use std::io::Write;

use super::*;
use reply_cases::{
    NULL_AND_NUMERIC, OVERSIZED_HEADERS, boundary_reply, reply, response, responses, sms,
};

#[test]
fn built_in_validates_the_shared_reply_cases_without_retry() {
    let _directory = verify_responses(responses());
}

#[test]
fn built_in_accepts_null_but_logs_a_numeric_otp_as_an_inference_failure() {
    for (content, malformed) in NULL_AND_NUMERIC {
        let directory = verify_responses(vec![
            (response("200 OK", &boundary_reply()), Some("ABCD")),
            (response("200 OK", &reply(content)), None),
        ]);
        let log = std::fs::read_to_string(directory.path().join("diagnostics.log"));
        if malformed {
            let log = log.unwrap();
            assert_eq!(log.lines().count(), 1);
            assert!(log.ends_with(" ModelInferenceFailed\n"), "{log}");
        } else {
            assert_eq!(log.unwrap_err().kind(), io::ErrorKind::NotFound);
        }
    }
}

fn verify_responses(cases: Vec<(String, Option<&'static str>)>) -> tempfile::TempDir {
    let (directory, core) = delivery_fixture::extraction_core();
    core.set_extraction_enabled(true).unwrap();
    let (listener, service) = service_peer();
    let provider = provider_peer(&core);
    let service_thread = thread::spawn(move || {
        let mut stream = accept(&listener);
        model_credentials::assert_request(&mut stream, RECEIVER_TOKEN);
        respond(stream.get_mut(), "200 OK", &bundle("2099-01-01T00:00:00Z"));
        listener
    });
    let expected: Vec<_> = cases
        .iter()
        .map(|(wire, code)| (wire == OVERSIZED_HEADERS, *code))
        .collect();
    let provider_thread = thread::spawn(move || {
        for (index, (wire, _)) in cases.into_iter().enumerate() {
            let mut stream = accept(&provider);
            let request = provider_request(&mut stream, KEY);
            let sms = sms(index);
            assert_eq!(
                request["messages"][1]["content"],
                format!("```text\n{sms}\n```")
            );
            if let Err(error) = stream.get_mut().write_all(wire.as_bytes()) {
                assert!(
                    wire.len() > 65536
                        && matches!(
                            error.kind(),
                            io::ErrorKind::ConnectionReset
                                | io::ErrorKind::ConnectionAborted
                                | io::ErrorKind::BrokenPipe
                        ),
                    "{error}"
                );
            }
            if wire == OVERSIZED_HEADERS {
                stream
                    .get_ref()
                    .get_ref()
                    .set_read_timeout(Some(Duration::from_secs(1)))
                    .unwrap();
                model_credentials::assert_disconnected(&mut stream);
            }
        }
        provider
    });
    let inbox = Arc::new(Mutex::new(Inbox::default()));
    core.run(with_model_service(
        &core,
        &inbox,
        Some(&service),
        async |peer, _| {
            for (index, (headers_only, expected)) in expected.into_iter().enumerate() {
                let started = Instant::now();
                let original = original(
                    &core,
                    peer,
                    u8::try_from(index + 1).unwrap(),
                    &sms(index),
                    false,
                    false,
                )
                .await;
                update(&core, &original, ExtractionState::Pending).await;
                update(
                    &core,
                    &original,
                    ExtractionState::Finished(expected.map(str::to_owned)),
                )
                .await;
                if headers_only {
                    assert!(started.elapsed() < crate::service::built_in::STAGE_LIMIT);
                }
                assert!(original.is_active());
                assert_eq!(inbox.lock().unwrap().latest(), Some("ABCD"));
            }
            assert!(core.next_event().is_none());
        },
    ));
    assert_idle(&service_thread.join().unwrap());
    assert_idle(&provider_thread.join().unwrap());
    assert_private(core, &directory);
    directory
}
