use std::{
    fs, io::BufReader, os::windows::fs::OpenOptionsExt, process::Command, sync::mpsc, thread,
    time::Duration,
};

use serde_json::{Value, json};
use slint::{ComponentHandle, Model};
#[cfg(debug_assertions)]
use std::sync::OnceLock;
use tokio_tungstenite::tungstenite::{
    Message,
    protocol::{CloseFrame, frame::coding::CloseCode},
};
use windows_app::{PairingStage, service::DeliveryStatus, set_animation_preference_override, ui};

#[cfg(debug_assertions)]
#[path = "mod.rs"]
mod support;

use super::sms_windows;
use crate::{
    add_sender_desktop::{dpapi, evidence, registration, wait_for},
    click,
    fixture::*,
    select_backend,
};
use windows_sys::Win32::{
    Foundation::{HWND, RECT},
    UI::WindowsAndMessaging::GetWindowRect,
};

#[test]
#[ignore = "requires an unlocked Windows desktop"]
fn denied_receiver_credential_opens_recovery_and_canceled_approval_keeps_registration() {
    if !desktop_child(
        "denied_receiver_credential_opens_recovery_and_canceled_approval_keeps_registration",
    ) {
        return;
    }
    select_backend();
    set_animation_preference_override(Some(false));
    slint::spawn_local(async {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("registration.json");
        let saved = registration(
            Some(dpapi::protect(RECEIVER_TOKEN.as_bytes())),
            &[("我的设备", "sender-1")],
        )
        .to_string();
        fs::write(&path, &saved).unwrap();
        let (listener, service) = listen();
        let (creation, requested) = mpsc::channel();
        let (finish, finishing) = mpsc::channel();
        let (close_ui, ui_closed) = mpsc::channel();
        let server = thread::spawn(move || {
            let tls = acceptor();
            let mut upgrade = BufReader::new(accept(&tls, &listener));
            assert_eq!(
                read_request_parts(&mut upgrade).0,
                "GET /v2/receiver/events HTTP/1.1\r\n"
            );
            write_response(
                upgrade.get_mut(),
                "401 Unauthorized",
                &json!({"code":"credential_invalid"}),
            );
            let mut replacement = BufReader::new(accept(&tls, &listener));
            let (request, headers, body) = read_request_parts(&mut replacement);
            assert_eq!(request, "POST /v2/pairing-sessions HTTP/1.1\r\n");
            assert!(
                headers
                    .iter()
                    .all(|header| !header.to_ascii_lowercase().starts_with("authorization:"))
            );
            assert_eq!(
                serde_json::from_slice::<Value>(&body).unwrap(),
                json!({"mode":"recover_receiver","receiverId":"receiver-1"})
            );
            creation.send(()).unwrap();
            let mut waiting = snapshot("recovery", "awaiting_authorization", 30);
            waiting["mode"] = json!("recover_receiver");
            write_response(replacement.get_mut(), "201 Created", &json!({
                "session":waiting, "pairingToken":TOKEN, "pairingTokenExpiresAt":waiting["expiresAt"]
            }));
            drop(replacement);
            let mut events = accept_events(accept(&tls, &listener), "recovery");
            send_state(&mut events, &waiting);
            finishing.recv_timeout(Duration::from_secs(10)).unwrap();
            waiting["state"] = json!("canceled");
            send_state(&mut events, &waiting);
            events.close(Some(CloseFrame {
                code: CloseCode::Policy, reason: "pairing_session_closed".into(),
            })).unwrap();
            ui_closed.recv_timeout(Duration::from_secs(10)).unwrap();
            assert_eq!(listener.accept().unwrap_err().kind(), std::io::ErrorKind::WouldBlock);
        });
        let main = ui::open_registered(true, path.clone(), move || Some(service.clone()))
            .unwrap()
            .unwrap();
        wait_for(
            || ui::delivery_status() == DeliveryStatus::Credential,
            "the Service rejected R",
        )
        .await;
        assert!(main.get_receiver_credential_missing());
        assert!(!main.get_receiver_revoked());
        assert_eq!(main.get_sender_devices().row_count(), 0);
        evidence(main.window(), "main-rejected-r");
        click(main.window(), 200.0, 188.0);
        let pairing = ui::visible_pairing().unwrap();
        assert!(!pairing.get_adding_device());
        assert!(pairing.get_recovering_receiver());
        assert_eq!(pairing.get_stage(), PairingStage::Preparing);
        evidence(pairing.window(), "pair-rejected-r-preparing");
        wait_for(
            || requested.try_recv().is_ok(),
            "recovery starts without the denied R",
        )
        .await;
        wait_for(|| pairing.get_stage() == PairingStage::Waiting, "recovery QR").await;
        assert!(pairing.get_qr().to_rgb8().is_some());
        finish.send(()).unwrap();
        wait_for(
            || pairing.get_stage() == PairingStage::Canceled,
            "Sender declined approval and canceled the session",
        )
        .await;
        wait_for(
            || {
                fs::read(&path)
                    .ok()
                    .and_then(|bytes| serde_json::from_slice::<Value>(&bytes).ok())
                    .is_some_and(|saved| saved["receiver_credential_rejected"] == true)
            },
            "the rejection marker reached the registration file",
        )
        .await;
        let stored: Value = serde_json::from_slice(&fs::read(path).unwrap()).unwrap();
        let initial: Value = serde_json::from_str(&saved).unwrap();
        assert_eq!(stored["receiver_credential_rejected"], true);
        assert_eq!(
            stored["protected_receiver_token"],
            initial["protected_receiver_token"]
        );
        assert_eq!(stored["active_pairings"], initial["active_pairings"]);
        assert!(pairing.get_qr().to_rgb8().is_none());
        ui::close();
        close_ui.send(()).unwrap();
        server.join().unwrap();
        slint::quit_event_loop().unwrap();
    })
    .unwrap();
    slint::run_event_loop_until_quit().unwrap();
}

#[cfg(debug_assertions)]
#[test]
#[ignore = "requires an unlocked Windows desktop"]
fn startup_resumes_an_issued_replacement_with_unusable_old_credentials() {
    use windows_app::{launch_with_connection, service::Service};

    const CHILD: &str = "PIN_GLIDE_REPLACEMENT_STARTUP_CHILD";
    static SERVICE: OnceLock<Service> = OnceLock::new();
    let Ok(reason) = std::env::var(CHILD) else {
        for reason in ["missing", "revoked"] {
            let directory = tempfile::Builder::new()
                .prefix("PinGlideTest-")
                .tempdir()
                .unwrap();
            let child = Command::new(std::env::current_exe().unwrap())
                .args([
                    "startup_resumes_an_issued_replacement_with_unusable_old_credentials",
                    "--ignored",
                ])
                .env(CHILD, reason)
                .env("PINGLIDE_TEST_DIRECTORY", directory.path())
                .status()
                .unwrap();
            assert!(child.success(), "{reason}");
        }
        return;
    };
    let directory = std::path::PathBuf::from(std::env::var_os("PINGLIDE_TEST_DIRECTORY").unwrap());
    let path = directory.join("registration.json");
    let old = if reason == "revoked" {
        json!({"version":4,"receiver_revoked":true,"active_pairings":{}})
    } else {
        json!({"version":4,"receiver_id":"old-receiver","active_pairings":{}})
    };
    fs::write(&path, old.to_string()).unwrap();
    let (listener, service) = listen();
    let origin = format!(
        "https://localhost:{}",
        listener.local_addr().unwrap().port()
    );
    assert!(SERVICE.set(service).is_ok());
    fs::write(
        path.with_extension("pending.json"),
        json!({
            "version": 4, "active_pairings": {},
            "provisional_pairing": {
                "session_id": "resuming", "receiver_id": "receiver-1",
                "pairing_id": "new-pairing", "sender_id": "new-sender", "protected_key": dpapi::protect(&[21;32]),
            },
            "enrollment": {
                "origin": origin, "session_id": "resuming", "receiver_id": "receiver-1",
                "operation_id": "restart-fixture", "expires_at": {"secs_since_epoch":1,"nanos_since_epoch":0},
                "phase": {"Issued": dpapi::protect(RECEIVER_TOKEN.as_bytes())},
            }
        }).to_string(),
    ).unwrap();
    let server = thread::spawn(move || {
        let verify = std::panic::catch_unwind(|| {
            let tls = acceptor();
            let mut socket = accept_delivery(accept(&tls, &listener));
            write_response(
                &mut accept_pairing_snapshot(&tls, &listener, RECEIVER_TOKEN),
                "200 OK",
                &json!({"items":[{"pairingId":"new-pairing", "senderId":"new-sender"}]}),
            );
            socket.send(Message::Ping(vec![13].into())).unwrap();
            assert_eq!(socket.read().unwrap(), Message::Pong(vec![13].into()));
            let active: Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
            assert_eq!(active["receiver_id"], "receiver-1");
            assert_eq!(
                active["active_pairings"]["new-pairing"]["sender_id"],
                "new-sender"
            );
            assert!(active["receiver_revoked"].is_null());
            assert!(!path.with_extension("pending.json").exists());
            check_hidden_delivery(&mut socket);
            assert!(
                matches!(listener.accept(), Err(error) if error.kind() == std::io::ErrorKind::WouldBlock)
            );
        });
        slint::quit_event_loop().unwrap();
        verify.unwrap();
    });
    launch_with_connection(false, || SERVICE.get().cloned()).unwrap();
    server.join().unwrap();
}

#[cfg(debug_assertions)]
fn check_hidden_delivery(socket: &mut Socket) {
    use crate::main_capture::{accessible_name, main_window};
    use windows_sys::Win32::UI::WindowsAndMessaging::{PostMessageW, WM_CLOSE};
    assert!(main_window().is_none());
    for (sequence, text) in [(1, "First original"), (2, "After reopening")] {
        send_authenticated_delivery(
            socket,
            "new-pairing",
            "new-sender",
            &[21; 32],
            (text, sequence),
            json!({"type":"verification_message", "smsText": text}),
        );
        assert_receipt(socket, "new-sender", text);
        support::wait_for(
            || {
                let windows = sms_windows();
                windows.len() == usize::from(sequence)
                    && windows.iter().any(|&handle| {
                        accessible_name(handle as usize, text).unwrap_or(false)
                            && accessible_name(handle as usize, "未命名设备").unwrap_or(false)
                    })
            },
            "missing original and Sender",
        );
        if sequence == 1 {
            slint::invoke_from_event_loop(ui::open).unwrap();
            support::wait_for(|| main_window().is_some(), "Main did not reopen");
            let window = main_window().unwrap();
            // SAFETY: this is the test process's visible Main window.
            assert_ne!(unsafe { PostMessageW(window, WM_CLOSE, 0, 0) }, 0);
            support::wait_for(|| main_window().is_none(), "Main did not close");
        }
    }
}

#[test]
#[ignore = "requires an unlocked Windows desktop"]
fn removal_and_revocation_refresh_the_live_windows() {
    if !desktop_child("removal_and_revocation_refresh_the_live_windows") {
        return;
    }
    select_backend();
    set_animation_preference_override(Some(false));
    slint::spawn_local(exercise()).unwrap();
    slint::run_event_loop_until_quit().unwrap();
}

fn desktop_child(test: &str) -> bool {
    const CHILD: &str = "PIN_GLIDE_RECOVERY_DESKTOP_CHILD";
    if std::env::var(CHILD).as_deref() == Ok(test) {
        return true;
    }
    let child = Command::new(std::env::current_exe().unwrap())
        .args([test, "--ignored"])
        .env(CHILD, test)
        .status()
        .unwrap();
    assert!(child.success(), "{test}");
    false
}

const REMOVED_SMS: &str = "【鹊信】这是一条测试短信，验证码 482913。请勿用于真实登录。";
const SURVIVING_SMS: &str = "【鹊信】您的包裹已送达前台。\n请于 20:00 前领取。";

async fn exercise() {
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("registration.json");
    let stored = registration(
        Some(dpapi::protect(RECEIVER_TOKEN.as_bytes())),
        &[("我的设备", "sender-1"), ("备用设备", "sender-2")],
    );
    fs::write(&path, stored.to_string()).unwrap();
    let locked = fs::OpenOptions::new()
        .read(true)
        .share_mode(1)
        .open(&path)
        .unwrap();
    let (listener, service) = listen();
    let (advance, next) = mpsc::channel();
    let server = thread::spawn(move || {
        let mut socket = accept_delivery(accept(&acceptor(), &listener));
        send_authenticated_delivery(
            &mut socket,
            "0",
            "sender-1",
            &[21; 32],
            ("synthetic", 7),
            json!({
                "type": "verification_message",
                "smsText": REMOVED_SMS,
            }),
        );
        assert_receipt(&mut socket, "sender-1", "synthetic");
        next.recv_timeout(Duration::from_secs(10)).unwrap();
        send_authenticated_delivery(
            &mut socket,
            "1",
            "sender-2",
            &[21; 32],
            ("parcel", 8),
            json!({
                "type": "verification_message",
                "smsText": SURVIVING_SMS,
            }),
        );
        assert_receipt(&mut socket, "sender-2", "parcel");
        next.recv_timeout(Duration::from_secs(10)).unwrap();
        send_event(
            &mut socket,
            json!({"type":"pairing_removed","version":2,"pairingId":"0","senderId":"sender-1"}),
        );
        socket.send(Message::Ping(vec![29].into())).unwrap();
        assert_eq!(socket.read().unwrap(), Message::Pong(vec![29].into()));
        next.recv_timeout(Duration::from_secs(10)).unwrap();
        send_event(
            &mut socket,
            json!({"type":"pairing_removed","version":2,"pairingId":"1","senderId":"sender-2"}),
        );
        next.recv_timeout(Duration::from_secs(10)).unwrap();
        send_event(
            &mut socket,
            json!({"type":"device_revoked","version":2,"receiverId":"receiver-1"}),
        );
        assert_peer_left(&mut socket);
    });
    let main = ui::open_registered(true, path.clone(), move || Some(service.clone()))
        .unwrap()
        .unwrap();
    wait_for(|| sms_windows().len() == 1, "the first synthetic SMS popup").await;
    let removed_window = sms_windows()[0];
    advance.send(()).unwrap();
    wait_for(|| sms_windows().len() == 2, "both synthetic SMS popups").await;
    let before = sms_windows();
    main.invoke_open_settings();
    assert!(ui::settings_visible());
    assert_eq!(sms_windows(), before);
    main.invoke_settings_back();
    assert_eq!(main.get_page(), windows_app::ReceiverPage::Devices);
    assert_eq!(sms_windows(), before);
    let bottom = before
        .iter()
        .map(|&handle| window_bounds(handle).bottom)
        .max()
        .unwrap();
    #[cfg(debug_assertions)]
    {
        capture_popup(removed_window, REMOVED_SMS, "scoped-popups-before-removed");
        capture_popup(
            *before.iter().find(|&&hwnd| hwnd != removed_window).unwrap(),
            SURVIVING_SMS,
            "scoped-popups-before-survivor",
        );
    }
    advance.send(()).unwrap();
    wait_for(
        || main.get_sender_devices().row_count() == 1 && sms_windows().len() == 1,
        "Pairing removal closes only its popup and clears its row before the file can be replaced",
    )
    .await;
    assert_eq!(fs::read_to_string(&path).unwrap(), stored.to_string());
    drop(locked);
    let remaining = sms_windows();
    let survivor = before
        .into_iter()
        .find(|&popup| popup != removed_window)
        .unwrap();
    assert_eq!(remaining, [survivor]);
    assert_eq!(window_bounds(remaining[0]).bottom, bottom);
    #[cfg(debug_assertions)]
    capture_popup(survivor, SURVIVING_SMS, "scoped-popups-after");
    assert_eq!(
        main.get_sender_devices().row_data(0).unwrap().name,
        "备用设备"
    );
    assert_eq!(ui::delivery_status(), DeliveryStatus::Ready);
    evidence(main.window(), "main-one-key-after-delete");
    wait_for(
        || {
            fs::read(&path)
                .ok()
                .and_then(|bytes| serde_json::from_slice::<Value>(&bytes).ok())
                .is_some_and(|stored| {
                    stored["active_pairings"]["0"].is_null()
                        && stored["active_pairings"]["1"]["sender_id"] == "sender-2"
                })
        },
        "the scoped write retries and preserves the other Pairing",
    )
    .await;
    advance.send(()).unwrap();
    wait_for(
        || main.get_sender_devices().row_count() == 0,
        "the final Pairing was removed",
    )
    .await;
    assert_eq!(ui::delivery_status(), DeliveryStatus::Unregistered);
    evidence(main.window(), "main-no-phones");
    main.invoke_open_pairing();
    let add = ui::visible_pairing().unwrap();
    assert!(add.get_adding_device());
    evidence(add.window(), "revocation-before");
    advance.send(()).unwrap();
    wait_for(
        || {
            main.get_receiver_revoked()
                && main.get_page() == windows_app::ReceiverPage::Devices
                && main.window().is_visible()
        },
        "revocation closes Add a device and shows the reason on Main",
    )
    .await;
    assert_eq!(ui::delivery_status(), DeliveryStatus::Revoked);
    assert!(ui::visible_pairing().is_none());
    evidence(main.window(), "revocation-after");
    ui::close();
    server.join().unwrap();
    slint::quit_event_loop().unwrap();
}

fn window_bounds(window: HWND) -> RECT {
    let mut rect = RECT::default();
    #[expect(
        clippy::undocumented_unsafe_blocks,
        reason = "the visible fixture window and its output are valid"
    )]
    unsafe {
        assert_ne!(GetWindowRect(window, &raw mut rect), 0);
    }
    rect
}

#[cfg(debug_assertions)]
fn capture_popup(hwnd: HWND, body: &str, name: &str) {
    let (_, popup) = ui::synthetic_popup_windows()
        .into_iter()
        .find(|(id, _)| *id == hwnd as usize)
        .unwrap();
    assert_eq!(popup.get_sms(), body);
    assert!(popup.get_otp().is_empty());
    evidence(popup.window(), name);
}
