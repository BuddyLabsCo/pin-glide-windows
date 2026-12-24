use std::io::Write;

use super::*;
use crate::service::delivery::tests::extraction::reply_cases;

#[test]
fn built_in_validates_the_shared_reply_cases_without_retry() {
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
    let cases = responses();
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
        }
        provider
    });
    let inbox = Arc::new(Mutex::new(Inbox::default()));
    core.run(with_model_service(
        &core,
        &inbox,
        Some(&service),
        async |peer, _| {
            for (index, (_, expected)) in responses().into_iter().enumerate() {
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
                assert!(original.is_active());
                assert_eq!(inbox.lock().unwrap().latest(), Some("ABCD"));
            }
            assert!(core.next_event().is_none());
        },
    ));
    assert_idle(&service_thread.join().unwrap());
    assert_idle(&provider_thread.join().unwrap());
    assert_private(core, &directory);
}

fn sms(index: usize) -> String {
    format!("Case {index}: ABCD, AB07, AB0, AB07ABCDE, AB-07, 汉B07, 1234 and 0192")
}

fn responses() -> Vec<(String, Option<&'static str>)> {
    use reply_cases::{boundary_reply, chunked_response, invalid_replies, reply, response};
    let boundary = boundary_reply();
    let oversized = boundary.replace("ABCD", "AB07");
    let mut cases = vec![(response("200 OK", &boundary), Some("ABCD"))];
    cases.extend(invalid_replies().map(|body| (response("200 OK", &body), None)));
    cases.extend([
        (response("200 OK", &reply(r#"{"otp":null}"#)), None),
        (response("200 OK", &reply(r#"{"otp":1234}"#)), None),
        (response("500 Internal Server Error", &reply(r#"{"otp":"AB07"}"#)), None),
        ("HTTP/1.1 307 Temporary Redirect\r\nLocation: /compatible-mode/v1/chat/completions\r\nContent-Length: 0\r\nConnection: close\r\n\r\n".into(), None),
        (response("200 OK", &format!("{oversized} ")), None),
        (chunked_response(&oversized, " "), None),
    ]);
    cases
}
