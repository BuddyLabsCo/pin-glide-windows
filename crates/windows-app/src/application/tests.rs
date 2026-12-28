use std::{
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
use crate::{
    fixture::*, registration_fixture::register, service::DeliveryStatus, startup_tests::wait_for,
};

#[path = "tests/enrollment.rs"]
mod enrollment;
#[path = "tests/migration.rs"]
mod migration;
#[path = "tests/recovery.rs"]
mod recovery;

#[test]
fn main_retry_starts_reception_after_storage_is_restored_without_creating_a_pairing() {
    in_test_process(|directory| {
        crate::startup_tests::select_test_backend().unwrap();
        let path = directory.join("registration.json");
        std::fs::write(&path, br#"{"version":99}"#).unwrap();
        let (listener, service) = listen();
        let process = Process::start(Some(service)).unwrap();
        ui::open();
        let main = ui::visible_main().unwrap();
        assert!(main.get_registration_unavailable());

        register(directory, "Restored");
        main.invoke_open_pairing();
        assert!(ui::visible_main().is_some());
        assert!(!main.get_registration_unavailable());
        let tls = acceptor();
        let items = json!({"items":[{"pairingId":"pairing-1","senderId":"sender-1"}]});
        let mut socket = accept_delivery(respond_before_delivery(&tls, &listener, &items));
        write_response(
            &mut accept_pairing_snapshot(&tls, &listener, RECEIVER_TOKEN),
            "200 OK",
            &items,
        );
        let core = current_core().unwrap();
        wait_for(
            || core.snapshot().delivery == DeliveryStatus::Ready,
            "restored registration is Ready",
        );
        assert!(core.pairing_operation().is_none());
        assert!(
            matches!(listener.accept(), Err(error) if error.kind() == std::io::ErrorKind::WouldBlock)
        );
        drop(process);
        assert_peer_left(&mut socket);
    });
}

#[test]
fn isolated_fixture_has_no_default_service_connection() {
    const ORIGIN: &str = "https://127.0.0.1:12345";
    run_isolated(
        |command| {
            assert!(ui::connect_service_at(Some(ORIGIN)).is_some());
            command.status().unwrap()
        },
        |_| {
            assert!(ui::connect_service_at(Some(ORIGIN)).is_none());
            assert!(ui::connect_service().is_none());
        },
    );
}

#[test]
fn explicit_registration_uses_its_own_storage_connector_and_callback() {
    in_test_process(|directory| {
        let _process = Process::start(None).unwrap();
        let other = tempfile::tempdir().unwrap();
        let path = register(other.path(), "Phone");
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
fn core_reception_publishes_connection_changes_without_ui_dispatch() {
    use DeliveryStatus::{Disconnected, Ready, Unconfigured};

    in_test_process(|directory| {
        register(directory, "Phone");
        let core = Arc::new(
            Core::start(crate::platform_storage(directory.to_owned()), true, || {}).unwrap(),
        );
        let (listener, service) = listen();
        assert_eq!(
            core.start_reception(
                Some(service),
                crate::service::connectivity_source(),
                Arc::new(|| None),
                || None
            )
            .unwrap(),
            ReceptionStartup::Registered,
        );
        let mut first = accept_delivery(accept(&acceptor(), &listener));
        wait_for(
            || core.snapshot().delivery == Ready,
            "Core did not become ready without UI dispatch",
        );
        let add_sender =
            PairingOperation::start_on(&core, || None, || None, PairingStart::AddSender);
        wait_for(
            || add_sender.delivery_status() == Unconfigured,
            "Add Sender fixture did not finish",
        );
        assert_eq!(core.snapshot().delivery, Ready);
        add_sender.shutdown();
        first.close(None).unwrap();
        let mut second = accept_delivery(accept(&acceptor(), &listener));

        let mut states = Vec::new();
        wait_for(
            || {
                states.extend(
                    std::iter::from_fn(|| core.next_event()).filter_map(|event| match event {
                        Event::State(snapshot)
                            if matches!(snapshot.delivery, Ready | Disconnected) =>
                        {
                            Some(snapshot.delivery)
                        }
                        _ => None,
                    }),
                );
                // Pairing progress can repeat the current Delivery status.
                states.dedup();
                states == [Ready, Disconnected, Ready]
            },
            "Core missed the loss or recovery transition",
        );
        while core.next_event().is_some() {}
        core.stop_reception();
        assert_peer_left(&mut second);
        assert_eq!(core.snapshot().delivery, Disconnected);
        assert!(std::iter::from_fn(|| core.next_event()).any(|event| {
            matches!(event, Event::State(snapshot) if snapshot.delivery == Disconnected)
        }));
    });
}

#[test]
fn registered_login_receives_during_backend_failure() {
    in_test_process(|directory| {
        let path = register(directory, "Phone");
        let mut saved: serde_json::Value =
            serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
        saved["active_pairings"]["pairing-2"] = json!({
            "sender_id":"sender-2", "name":"Removed while closed",
            "protected_key":crate::platform_storage(directory.into()).protect(&[b'L'; 32]).unwrap()
        });
        std::fs::write(path, saved.to_string()).unwrap();
        let instance = platform::Instance::claim(false).unwrap().unwrap();
        let (listener, service) = listen();
        let log = directory.join("diagnostics.log");
        // SAFETY: this thread owns the native tray loop.
        let owner = unsafe { GetCurrentThreadId() };
        let (failed, attempts) = mpsc::channel::<Arc<Core>>();
        let server = thread::spawn(move || {
            let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                let core = attempts.recv_timeout(Duration::from_secs(5)).unwrap();
                let tls = acceptor();
                let snapshot = json!({"items":[{"pairingId":"pairing-1","senderId":"sender-1"}]});
                let upgrade = respond_before_delivery(&tls, &listener, &snapshot);
                wait_for(
                    || core.registration().snapshot().unwrap().pairings.len() == 1,
                    "tray startup did not reconcile while the Delivery upgrade was held",
                );
                let registration = core.registration().snapshot().unwrap();
                assert_eq!(registration.pairings[0].name, "Phone");
                assert!(!registration.pairings[0].needs_repair);
                assert_ne!(core.snapshot().delivery, DeliveryStatus::Ready);
                let mut socket = accept_delivery(upgrade);
                write_response(
                    &mut accept_pairing_snapshot(&tls, &listener, RECEIVER_TOKEN),
                    "200 OK",
                    &snapshot,
                );
                for sequence in 1..=81 {
                    let id = sequence.to_string();
                    let text = if sequence == 81 {
                        json!(null)
                    } else {
                        json!("Hidden SMS")
                    };
                    send_authenticated_delivery(
                        &mut socket,
                        "pairing-1",
                        "sender-1",
                        &[b'K'; 32],
                        (&id, sequence),
                        json!({"type":"verification_message","smsText":text}),
                    );
                    assert_receipt(&mut socket, "sender-1", &id);
                }
                wait_for(
                    || has_single_invalid_plaintext(&log),
                    "authentication stalled in the tray",
                );
                wait_for(
                    || core.snapshot().delivery == DeliveryStatus::Ready,
                    "tray fallback never became ready",
                );
                assert!(platform::Instance::claim(true).unwrap().is_none());
                let resumed = attempts.recv_timeout(Duration::from_secs(5)).unwrap();
                assert!(Arc::ptr_eq(&core, &resumed));
                send_event(
                    &mut socket,
                    json!({"type":"device_revoked","version":2,"receiverId":"receiver-1"}),
                );
                wait_for(
                    || core.snapshot().delivery == DeliveryStatus::Revoked,
                    "tray fallback missed revocation",
                );
                assert!(platform::Instance::claim(true).unwrap().is_none());
                attempts.recv_timeout(Duration::from_secs(5)).unwrap();
            }));
            // SAFETY: the tray thread owns this message queue until the server signals exit.
            assert_ne!(unsafe { PostThreadMessageW(owner, WM_QUIT, 0, 0) }, 0);
            result.unwrap();
        });
        let mut expected = [
            None,
            Some(DeliveryStatus::Ready),
            Some(DeliveryStatus::Revoked),
        ]
        .into_iter();
        run_with_connection(
            instance,
            false,
            || {
                let core = current_core().unwrap();
                if let Some(status) = expected.next().unwrap() {
                    assert_eq!(platform::delivery_status(), status);
                    assert!(
                        !std::iter::from_fn(|| core.next_event())
                            .any(|event| matches!(event, Event::Original(_)))
                    );
                }
                failed.send(core).unwrap();
                Err(slint::PlatformError::Other("fixture failure".into()))
            },
            platform::Instance::listen,
            move || Some(service),
        )
        .unwrap();
        server.join().unwrap();
        assert_eq!(expected.len(), 0);
    });
}

#[test]
fn issued_receiver_authenticates_before_the_ui_backend_recovers() {
    in_test_process(|directory| {
        let (listener, service) = listen();
        let path = crate::registration_fixture::issued(directory, &listener);
        let instance = platform::Instance::claim(false).unwrap().unwrap();
        // SAFETY: this is the thread which will run the fallback message loop.
        let owner = unsafe { GetCurrentThreadId() };
        let (failed, start) = mpsc::channel::<Arc<Core>>();
        let server = thread::spawn(move || {
            let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                let core = start.recv_timeout(Duration::from_secs(5)).unwrap();
                let mut socket = accept_delivery(accept(&acceptor(), &listener));
                wait_for(
                    || core.snapshot().delivery == DeliveryStatus::Ready,
                    "issued R did not become ready during fallback",
                );
                assert!(path.exists() && !path.with_extension("pending.json").exists());
                send_authenticated_delivery(
                    &mut socket,
                    "pairing-1",
                    "sender-1",
                    &[b'K'; 32],
                    ("issued", 1),
                    json!({"type":"verification_message","smsText":"Before UI"}),
                );
                assert_receipt(&mut socket, "sender-1", "issued");
                socket
            }));
            let retry = usize::from(result.is_ok());
            // SAFETY: the owner is running the fixture's native tray loop.
            assert_ne!(unsafe { PostThreadMessageW(owner, WM_QUIT, retry, 0) }, 0);
            result.unwrap()
        });
        let mut first = true;
        run_with_connection(
            instance,
            false,
            || {
                if std::mem::take(&mut first) {
                    failed.send(current_core().unwrap()).unwrap();
                    return Err(slint::PlatformError::Other("fixture failure".into()));
                }
                crate::startup_tests::select_test_backend()?;
                slint::invoke_from_event_loop(|| {
                    assert_eq!(ui::delivery_status(), DeliveryStatus::Ready);
                    assert_eq!(ui::popup_count(), 0);
                    slint::quit_event_loop().unwrap();
                })
                .unwrap();
                Ok(())
            },
            platform::Instance::listen,
            move || Some(service),
        )
        .unwrap();
        let mut socket = server.join().unwrap();
        assert_peer_left(&mut socket);
    });
}

fn observe_outbound_requests(command: &mut std::process::Command) -> std::process::ExitStatus {
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    listener.set_nonblocking(true).unwrap();
    let proxy = format!("http://{}", listener.local_addr().unwrap());
    let mut child = command
        .env("HTTPS_PROXY", &proxy)
        .env("HTTP_PROXY", &proxy)
        .env("ALL_PROXY", &proxy)
        .env_remove("NO_PROXY")
        .spawn()
        .unwrap();
    let mut requests = 0;
    loop {
        let status = child.try_wait().unwrap();
        match listener.accept() {
            Ok(_) => requests += 1,
            Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                if let Some(status) = status {
                    assert_eq!(requests, 0, "unexpected credential or model traffic");
                    return status;
                }
                thread::sleep(Duration::from_millis(10));
            }
            Err(error) => panic!("outbound observer failed: {error}"),
        }
    }
}

#[test]
fn fresh_pairing_forwards_one_original_through_the_slint_loop_without_extraction() {
    use crate::{service::PairingProgress, startup_tests::select_test_backend};

    run_isolated(observe_outbound_requests, |directory| {
        select_test_backend().unwrap();
        let (listener, origin) = listen_origin();
        let upgraded = Arc::new(AtomicBool::new(false));
        let service = receiver_core::service::test_support::monitored_service(
            tls::TEST_CA,
            &origin,
            upgraded.clone(),
        );
        let process = Process::start(Some(service.clone())).unwrap();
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
        let (mut redeem, key) = first_redemption(&listener, &operation, "fresh");
        assert_redeem(&mut redeem, "fresh", 0);
        write_response(
            redeem.get_mut(),
            "200 OK",
            &json!({
                "receiverId":"receiver-1","receiverToken":RECEIVER_TOKEN
            }),
        );
        let mut socket = accept_delivery(accept(&acceptor(), &listener));
        wait_for(
            || matches!(operation.current(), PairingProgress::Completed { .. }),
            "missing enrollment",
        );
        let mut snapshot = accept_pairing_snapshot(&acceptor(), &listener, RECEIVER_TOKEN);
        upgraded.store(true, Ordering::Release);
        write_response(
            &mut snapshot,
            "200 OK",
            &json!({"items":[{"pairingId":"pairing-1","senderId":"sender-1"}]}),
        );
        let log = directory.join("diagnostics.log");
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
                wait_for(|| has_single_invalid_plaintext(&log), "missing rejection");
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
        let core = current_core().unwrap();
        core.set_extraction_enabled(true).unwrap();
        core.set_model_source(receiver_core::ModelSource::Custom)
            .unwrap();
        core.set_model_source(receiver_core::ModelSource::BuiltIn)
            .unwrap();
        core.set_extraction_enabled(false).unwrap();
        operation.shutdown();
        drop(process);
        assert!(
            matches!(listener.accept(), Err(error) if error.kind() == std::io::ErrorKind::WouldBlock)
        );
    });
}

fn first_redemption(
    listener: &std::net::TcpListener,
    operation: &PairingOperation,
    session: &str,
) -> (std::io::BufReader<Connection>, [u8; 32]) {
    use crate::service::PairingProgress;

    let tls = acceptor();
    let waiting = snapshot(session, "awaiting_authorization", 30);
    accept_creation(accept(&tls, listener), &waiting);
    let mut events = accept_events(accept(&tls, listener), session);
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
    let mut complete = accept_completion(accept(&tls, listener), session);
    credential_ready(&mut events, complete.get_mut(), claimed);
    (std::io::BufReader::new(accept(&tls, listener)), key)
}
