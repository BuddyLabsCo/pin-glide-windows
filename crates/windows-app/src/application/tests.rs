use std::{
    fs,
    path::Path,
    sync::{
        atomic::{AtomicBool, Ordering},
        mpsc,
    },
    thread,
    time::Duration,
};

use serde_json::json;
use windows_sys::Win32::{
    System::Threading::GetCurrentThreadId,
    UI::WindowsAndMessaging::{PostThreadMessageW, WM_QUIT},
};

use super::*;
use crate::{fixture::*, storage::RegistrationStore};

fn register(directory: &Path) -> std::path::PathBuf {
    let path = directory.join("registration.json");
    let store = RegistrationStore::new(path.clone());
    fs::write(
        &path,
        json!({
            "version":4, "receiver_id":"receiver-1",
            "protected_receiver_token": store.protect_token(RECEIVER_TOKEN).unwrap(),
            "active_pairings":{"pairing-1":{
                "sender_id":"sender-1", "name":"Phone",
                "protected_key":store.protect_token(&"K".repeat(32)).unwrap()
            }}
        })
        .to_string(),
    )
    .unwrap();
    path
}

#[test]
fn explicit_registration_uses_its_own_storage_connector_and_callback() {
    in_test_process(|directory| {
        let _process = Process::start(None).unwrap();
        let other = tempfile::tempdir().unwrap();
        let path = register(other.path());
        let (listener, service) = listen();
        static NOTIFIED: AtomicBool = AtomicBool::new(false);
        let operation = PairingOperation::start_with_registration(
            move || Some(service),
            || NOTIFIED.store(true, Ordering::Release),
            path,
            PairingStart::Registered,
        );
        let mut socket = accept_delivery(accept(&acceptor(), &listener));
        assert!(NOTIFIED.load(Ordering::Acquire));
        assert!(!directory.join("registration.json").exists());
        operation.shutdown();
        assert_peer_left(&mut socket);
    });
}

#[test]
fn registered_login_receives_during_backend_failure() {
    in_test_process(|directory| {
        register(directory);
        let instance = platform::Instance::claim(false).unwrap().unwrap();
        let (listener, service) = listen();
        // SAFETY: this thread owns the native tray loop.
        let owner = unsafe { GetCurrentThreadId() };
        let (failed, start) = mpsc::channel();
        let server = thread::spawn(move || {
            start.recv_timeout(Duration::from_secs(5)).unwrap();
            let result = std::panic::catch_unwind(|| {
                let mut socket = accept_delivery(accept(&acceptor(), &listener));
                send_authenticated_delivery(
                    &mut socket,
                    "pairing-1",
                    "sender-1",
                    &[b'K'; 32],
                    ("hidden", 1),
                    json!({"type":"verification_message","smsText":"Hidden SMS"}),
                );
                assert_receipt(&mut socket, "sender-1", "hidden");
            });
            // SAFETY: the tray thread made its queue before calling the backend selector.
            assert_ne!(unsafe { PostThreadMessageW(owner, WM_QUIT, 0, 0) }, 0);
            result.unwrap();
        });
        run_with_connection(
            instance,
            false,
            || {
                failed.send(()).unwrap();
                Err(slint::PlatformError::Other("fixture failure".into()))
            },
            platform::Instance::listen,
            move || Some(service),
        )
        .unwrap();
        server.join().unwrap();
    });
}

#[test]
fn fresh_pairing_forwards_one_original_through_the_slint_loop_without_extraction() {
    use crate::{
        service::PairingProgress,
        startup_tests::{select_test_backend, wait_for},
    };

    in_test_process(|directory| {
        select_test_backend().unwrap();
        let (listener, service) = listen();
        let _process = Process::start(Some(service.clone())).unwrap();
        thread_local! {
            static ORIGINALS: RefCell<Vec<ReceivedSms>> = const { RefCell::new(Vec::new()) };
        }
        PROCESS.with_borrow_mut(|host| {
            host.as_mut().unwrap().show_original = |message| {
                ORIGINALS.with_borrow_mut(|messages| messages.push(message));
            };
        });
        let operation = PairingOperation::start_on(
            &current_core().unwrap(),
            || Some(7),
            move || Some(service),
            PairingStart::Fresh,
        );
        let tls = acceptor();
        let waiting = snapshot("fresh", "awaiting_authorization", 30);
        accept_creation(accept(&tls, &listener), &waiting);
        let mut events = accept_events(accept(&tls, &listener), "fresh");
        send_state(&mut events, &waiting);
        wait_for(
            || matches!(operation.current(), PairingProgress::Waiting { .. }),
            "missing QR",
        );
        let PairingProgress::Waiting { code, .. } = operation.current() else {
            panic!("QR expired")
        };
        let claimed = claim(waiting);
        send_state(&mut events, &claimed);
        let key = sender_handshake(&mut events, &decode_qr(&code));
        let mut complete = accept_completion(accept(&tls, &listener), "fresh");
        credential_ready(&mut events, complete.get_mut(), claimed);
        let mut redeem = std::io::BufReader::new(accept(&tls, &listener));
        let (request, headers, _) = read_request_parts(&mut redeem);
        assert_eq!(
            request,
            "POST /v2/pairing-sessions/fresh/receiver-token HTTP/1.1\r\n"
        );
        assert_bearer(&headers);
        write_response(
            redeem.get_mut(),
            "200 OK",
            &json!({
                "receiverId":"receiver-1","receiverToken":RECEIVER_TOKEN
            }),
        );
        let mut socket = accept_delivery(accept(&tls, &listener));
        wait_for(
            || matches!(operation.current(), PairingProgress::Completed { .. }),
            "missing enrollment",
        );
        let log = directory.join("delivery-rejections.log");
        let server = thread::spawn(move || {
            let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                let (ready, running) = mpsc::channel();
                slint::invoke_from_event_loop(move || ready.send(()).unwrap()).unwrap();
                running.recv_timeout(Duration::from_secs(5)).unwrap();
                for (sequence, text) in [(1, json!("Test original")), (2, json!(false))] {
                    let id = sequence.to_string();
                    send_authenticated_delivery(
                        &mut socket,
                        "pairing-1",
                        "sender-1",
                        &key,
                        (&id, sequence),
                        json!({"type":"verification_message","smsText":text}),
                    );
                    assert_receipt(&mut socket, "sender-1", &id);
                }
                wait_for(
                    || fs::read(&log).is_ok_and(|log| log == b"InvalidPlaintext\n"),
                    "missing rejection",
                );
                assert!(
                    matches!(listener.accept(), Err(error) if error.kind() == std::io::ErrorKind::WouldBlock)
                );
            }));
            slint::quit_event_loop().unwrap();
            result.unwrap();
            socket
        });
        slint::run_event_loop_until_quit().unwrap();
        let _socket = server.join().unwrap();
        let originals = ORIGINALS.take();
        assert_eq!(originals.len(), 1);
        assert_eq!(originals[0].original.body, "Test original");
        assert_eq!(originals[0].sender_name, "未命名设备");
        assert!(operation.latest_otp().is_none());
        operation.shutdown();
    });
}
