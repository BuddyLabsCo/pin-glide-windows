use std::{
    cell::RefCell,
    fs,
    io::{self, BufRead, BufReader, Read, Write},
    net::TcpListener,
    ptr,
    sync::mpsc,
    thread,
    time::{Duration, Instant},
};

use receiver_core::ModelSource;
use serde_json::json;

use super::*;
use crate::storage::settings::{Language, PopupDuration, SettingsStore, Shortcut};

const CUSTOM_KEY: &str = "pre-migration-api-key";
const CUSTOM_MODEL: &str = "pre-migration-model";

#[test]
fn pre_migration_records_reconnect_display_original_and_copy_latest_otp_without_repairing() {
    in_test_process(|directory| {
        crate::startup_tests::select_test_backend().unwrap();
        platform::SESSION_QUERY_OVERRIDE.set(Some(|| Some(true)));
        platform::CAPTURED_WRITES.with_borrow_mut(|writes| *writes = Some(Vec::new()));

        let model_listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let base_url = format!(
            "http://{}/provider/v1/",
            model_listener.local_addr().unwrap()
        );
        let storage = crate::platform_storage(directory.to_owned());
        seed_pre_migration_state(directory, &storage, &base_url);

        let preferences = SettingsStore::for_current_user().unwrap().read().unwrap();
        let preferences = preferences.expect("pre-migration settings.json must load");
        assert_eq!(preferences.language, Language::English);
        assert!(!preferences.launch_at_login);
        assert_eq!(
            preferences.popup_duration_seconds,
            PopupDuration::parse("45").unwrap()
        );
        assert_eq!(preferences.popup_display, 2);
        assert_eq!(
            preferences.shortcut,
            Some(Shortcut {
                modifiers: 3,
                key: 67
            })
        );

        let (service_listener, service) = listen();
        let process = Process::start(Some(service.clone())).unwrap();
        thread_local! {
            static ORIGINALS: RefCell<Vec<ReceivedSms>> = const { RefCell::new(Vec::new()) };
        }
        PROCESS.with_borrow_mut(|host| {
            host.as_mut().unwrap().show_original = |message| {
                ORIGINALS.with_borrow_mut(|messages| messages.push(message));
            };
        });

        let core = current_core().unwrap();
        let settings = core.settings();
        assert!(settings.enabled);
        assert_eq!(settings.source, ModelSource::Custom);
        assert_eq!(
            core.reveal_custom_key(&base_url).unwrap().as_str(),
            CUSTOM_KEY
        );
        // Use a deterministic unlocked epoch so this test stays independent of host screen lock.
        assert_eq!(
            core.start_reception(
                Some(service),
                crate::service::connectivity_source(),
                Arc::new(|| Some(0)),
                crate::service::test_code,
            )
            .unwrap(),
            ReceptionStartup::Registered,
            "registered pre-migration Receiver must not enter enrollment"
        );

        let items = json!({
            "items": [
                {"pairingId": "pairing-1", "senderId": "sender-1"},
                {"pairingId": "pairing-2", "senderId": "sender-2"}
            ]
        });
        let (reconnected_tx, reconnected_rx) = mpsc::channel();
        let model_server = thread::spawn(move || serve_custom_model(model_listener));
        let service_server = thread::spawn(move || {
            let tls = acceptor();
            let mut first =
                accept_delivery(respond_before_delivery(&tls, &service_listener, &items));
            write_response(
                &mut accept_pairing_snapshot(&tls, &service_listener, RECEIVER_TOKEN),
                "200 OK",
                &items,
            );
            reconnected_rx.recv_timeout(Duration::from_secs(5)).unwrap();
            // Simulate a transport drop and verify rustls Delivery reconnects without re-pairing.
            first.close(None).unwrap();
            let mut second = accept_delivery(accept(&tls, &service_listener));
            send_authenticated_delivery(
                &mut second,
                "pairing-1",
                "sender-1",
                &[b'K'; 32],
                ("mig-1", 1),
                json!({
                    "type": "verification_message",
                    "smsText": "Your Pin Glide login code is 482913."
                }),
            );
            assert_receipt(&mut second, "sender-1", "mig-1");
            second
        });

        wait_for(
            || core.snapshot().delivery == DeliveryStatus::Ready,
            "pre-migration Receiver did not reach Ready over rustls",
        );
        let pairings = core.registration().snapshot().unwrap().pairings;
        assert_eq!(pairings.len(), 2);
        assert_eq!(pairings[0].name, "Primary Phone");
        assert_eq!(pairings[1].name, "Work Phone");
        assert!(pairings.iter().all(|pairing| !pairing.needs_repair));
        assert!(core.pairing_operation().is_none());

        reconnected_tx.send(()).unwrap();
        let mut second_socket = service_server.join().unwrap();
        model_server.join().unwrap();

        wait_for(
            || {
                dispatch();
                ORIGINALS.with_borrow(|items| items.len() == 1)
                    && core.latest_otp().is_some_and(|otp| otp.code() == "482913")
            },
            "Original display and Latest OTP extraction did not settle",
        );
        let originals = ORIGINALS.take();
        assert_eq!(originals[0].sender_name, "Primary Phone");
        assert_eq!(
            originals[0].original.body,
            "Your Pin Glide login code is 482913."
        );
        assert!(platform::copy_latest_otp(ptr::null_mut()).is_some());
        assert_eq!(
            platform::CAPTURED_WRITES.take().unwrap(),
            vec!["482913".to_string()]
        );

        drop(core);
        drop(process);
        assert_peer_left(&mut second_socket);
        platform::SESSION_QUERY_OVERRIDE.set(None);
    });
}

fn seed_pre_migration_state(
    directory: &std::path::Path,
    storage: &receiver_core::Storage,
    base_url: &str,
) {
    fs::write(
        directory.join("registration.json"),
        json!({
            "version": 4,
            "receiver_id": "receiver-1",
            "protected_receiver_token": storage.protect(RECEIVER_TOKEN.as_bytes()).unwrap(),
            "active_pairings": {
                "pairing-1": {
                    "sender_id": "sender-1",
                    "name": "Primary Phone",
                    "protected_key": storage.protect(&[b'K'; 32]).unwrap()
                },
                "pairing-2": {
                    "sender_id": "sender-2",
                    "name": "Work Phone",
                    "protected_key": storage.protect(&[b'L'; 32]).unwrap()
                }
            }
        })
        .to_string(),
    )
    .unwrap();
    fs::write(
        directory.join("core-settings.json"),
        json!({
            "version": 1,
            "enabled": true,
            "source": "custom",
            "custom": {
                "base_url": base_url,
                "model_name": CUSTOM_MODEL,
                "reasoning_effort": "low",
                "protected_api_key": storage.protect(CUSTOM_KEY.as_bytes()).unwrap()
            }
        })
        .to_string(),
    )
    .unwrap();
    fs::write(
        directory.join("settings.json"),
        json!({
            "version": 3,
            "language": "english",
            "launch_at_login": false,
            "popup_duration_seconds": 45,
            "popup_display": 2,
            "shortcut": {"modifiers": 3, "key": 67}
        })
        .to_string(),
    )
    .unwrap();
}

fn serve_custom_model(listener: TcpListener) {
    listener.set_nonblocking(true).unwrap();
    let deadline = Instant::now() + Duration::from_secs(5);
    let stream = loop {
        match listener.accept() {
            Ok((stream, _)) => break stream,
            Err(error) if error.kind() == io::ErrorKind::WouldBlock => {
                assert!(
                    Instant::now() < deadline,
                    "custom model server did not receive an extraction request within 5s"
                );
                thread::sleep(Duration::from_millis(10));
            }
            Err(error) => panic!("custom model server accept failed: {error}"),
        }
    };
    stream.set_nonblocking(false).unwrap();
    stream
        .set_read_timeout(Some(Duration::from_secs(5)))
        .unwrap();
    stream
        .set_write_timeout(Some(Duration::from_secs(5)))
        .unwrap();
    let mut reader = BufReader::new(stream);
    let mut line = String::new();
    reader.read_line(&mut line).unwrap();
    assert_eq!(line, "POST /provider/v1/chat/completions HTTP/1.1\r\n");
    let mut auth = None;
    let mut content_length = 0usize;
    loop {
        line.clear();
        assert_ne!(reader.read_line(&mut line).unwrap(), 0);
        if line == "\r\n" {
            break;
        }
        let (name, value) = line.split_once(':').unwrap();
        if name.eq_ignore_ascii_case("authorization") {
            auth = Some(value.trim().to_string());
        } else if name.eq_ignore_ascii_case("content-length") {
            content_length = value.trim().parse().unwrap();
        }
    }
    assert_eq!(auth.as_deref(), Some("Bearer pre-migration-api-key"));
    let mut body = vec![0u8; content_length];
    reader.read_exact(&mut body).unwrap();
    let parsed: serde_json::Value = serde_json::from_slice(&body).unwrap();
    assert_eq!(parsed["model"], CUSTOM_MODEL);
    let payload = json!({
        "choices": [{
            "finish_reason": "stop",
            "message": {"content": r#"{"otp":"482913"}"#}
        }]
    })
    .to_string();
    let response = format!(
        "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
        payload.len(),
        payload
    );
    reader.into_inner().write_all(response.as_bytes()).unwrap();
}
