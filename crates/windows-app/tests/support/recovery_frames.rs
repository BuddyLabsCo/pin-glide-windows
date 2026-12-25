use std::{fs, io::BufReader, net::TcpListener, sync::mpsc, thread, time::Duration};

use tokio_tungstenite::tungstenite::protocol::{CloseFrame, frame::coding::CloseCode};

use i_slint_core::animations::{Instant as AnimationTime, current_tick, update_animations};
use serde_json::{Value, json};
use slint::{
    ComponentHandle, LogicalPosition, Window,
    platform::{Key, PointerEventButton, WindowEvent},
};
use windows_app::{
    PairingStage, ReceiverWindow, service::DeliveryStatus, set_animation_preference_override, ui,
};

use super::{click, evidence, pixel, qr_pixels, region, registration, stage, wait_for};
use crate::{assert_redeem, fixture::*};

fn verify_pair_button(window: &Window) {
    let center = LogicalPosition::new(200.0, 188.0);
    let outside = LogicalPosition::new(200.0, 236.0);
    let sample = || pixel(&window.take_snapshot().unwrap(), 52, 180);
    let rest = sample();
    evidence(window, "main-local-r");
    window.dispatch_event(WindowEvent::PointerMoved { position: center });
    let hover = sample();
    assert_ne!(rest, hover);
    evidence(window, "pair-button-hover");
    window.dispatch_event(WindowEvent::PointerPressed {
        position: center,
        button: PointerEventButton::Left,
    });
    assert_eq!(sample(), hover);
    evidence(window, "pair-button-pressed");
    window.dispatch_event(WindowEvent::PointerMoved { position: outside });
    window.dispatch_event(WindowEvent::PointerReleased {
        position: outside,
        button: PointerEventButton::Left,
    });
    window.dispatch_event(WindowEvent::PointerExited);
    for _ in 0..3 {
        window.dispatch_event(WindowEvent::KeyPressed {
            text: Key::Tab.into(),
        });
        window.dispatch_event(WindowEvent::KeyReleased {
            text: Key::Tab.into(),
        });
        let focus = pixel(&window.take_snapshot().unwrap(), 200, 165);
        if (focus.r, focus.g, focus.b) == (40, 78, 121) {
            evidence(window, "pair-button-focus");
            return;
        }
    }
    panic!("the keyboard did not focus Pair a new device");
}

fn verify_preparation(window: &ReceiverWindow) {
    evidence(window.window(), "pair-preparing");
    set_animation_preference_override(Some(true));
    ui::update_motion();
    let cycle = (current_tick().as_millis() / 1800 + 1) * 1800;
    update_animations(AnimationTime::from_millis(cycle + 100));
    let first = window.window().take_snapshot().unwrap();
    evidence(window.window(), "pair-pulse-100");
    update_animations(AnimationTime::from_millis(cycle + 500));
    let later = window.window().take_snapshot().unwrap();
    assert!(
        region(&first, 132, 88, 176, 176) != region(&later, 132, 88, 176, 176),
        "the QR loading card should change during its pulse"
    );
    evidence(window.window(), "pair-pulse-500");
    set_animation_preference_override(Some(false));
    ui::update_motion();
}

async fn capture_waiting(window: &ReceiverWindow) {
    stage(window, PairingStage::Waiting).await;
    assert_eq!(window.get_remaining(), "04:32");
    evidence(window.window(), "pair-waiting-live");
}

fn read_creation(connection: Connection, expected: Value) -> BufReader<Connection> {
    let mut request = BufReader::new(connection);
    let (line, headers, body) = read_request_parts(&mut request);
    assert_eq!(line, "POST /v2/pairing-sessions HTTP/1.1\r\n");
    assert_eq!(serde_json::from_slice::<Value>(&body).unwrap(), expected);
    assert!(
        !headers
            .iter()
            .any(|header| header.to_ascii_lowercase().starts_with("authorization:"))
    );
    request
}

fn reject_recovery_creation(connection: Connection) {
    let mut request = read_creation(
        connection,
        json!({"mode":"recover_receiver","receiverId":"receiver-1"}),
    );
    write_response(
        request.get_mut(),
        "404 Not Found",
        &json!({
            "code":"resource_not_found","status":404,"requestId":"fixture",
            "type":"about:blank","title":"Not found","detail":"Receiver cannot be recovered"
        }),
    );
}

fn issue_replacement(
    tls: &native_tls::TlsAcceptor,
    listener: &TcpListener,
    session: &str,
    lifetime: u64,
    scan: &mpsc::Receiver<Value>,
) {
    let initial = snapshot(session, "awaiting_authorization", lifetime);
    let mut request = read_creation(accept(tls, listener), json!({"mode":"new_receiver"}));
    write_response(
        request.get_mut(),
        "201 Created",
        &json!({
            "session":initial,"pairingToken":TOKEN,"pairingTokenExpiresAt":initial["expiresAt"]
        }),
    );
    drop(request);
    let mut events = accept_events(accept(tls, listener), session);
    send_state(&mut events, &initial);
    let qr = scan.recv_timeout(Duration::from_secs(8)).unwrap();
    let claimed = claim(initial);
    send_state(&mut events, &claimed);
    sender_handshake(&mut events, &qr);
    let mut complete = accept_completion(accept(tls, listener), session);
    credential_ready(&mut events, complete.get_mut(), claimed);
    let mut redemption = BufReader::new(accept(tls, listener));
    assert_redeem(&mut redemption, session, 0);
    write_response(
        redemption.get_mut(),
        "200 OK",
        &json!({"receiverId":"receiver-1","receiverToken":RECEIVER_TOKEN}),
    );
}

fn reject_first_upgrade(connection: Connection) {
    let mut connection = BufReader::new(connection);
    let (request, headers, _) = read_request_parts(&mut connection);
    assert_eq!(request, "GET /v2/receiver/events HTTP/1.1\r\n");
    assert!(headers.iter().any(|header| {
        header
            .trim()
            .eq_ignore_ascii_case(&format!("Authorization: Bearer {RECEIVER_TOKEN}"))
    }));
    write_response(
        connection.get_mut(),
        "401 Unauthorized",
        &json!({"code":"credential_invalid"}),
    );
}

pub(super) async fn re_enroll() {
    set_animation_preference_override(Some(false));
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("registration.json");
    fs::write(
        &path,
        registration(Some(vec![1]), &[("原有设备", "original")]).to_string(),
    )
    .unwrap();
    let (listener, service) = listen();
    let (scan, qr) = mpsc::channel::<Value>();
    let (second_scan, second_qr) = mpsc::channel::<Value>();
    let (prepared, capture_done) = mpsc::channel();
    let (deny, denied) = mpsc::channel();
    let (stalled, upgrade_waiting) = mpsc::channel();
    let (resume, finish_upgrade) = mpsc::channel();
    let server = thread::spawn(move || {
        let tls = acceptor();
        capture_done.recv_timeout(Duration::from_secs(8)).unwrap();
        reject_recovery_creation(accept(&tls, &listener));
        issue_replacement(&tls, &listener, "new-receiver", 272, &qr);
        let mut delivery = accept_delivery(accept(&tls, &listener));
        cancel_unapproved_recovery(&tls, &listener, denied);
        issue_replacement(&tls, &listener, "replacement", 30, &second_qr);
        let upgrade = accept(&tls, &listener);
        stalled.send(()).unwrap();
        finish_upgrade.recv_timeout(Duration::from_secs(8)).unwrap();
        reject_first_upgrade(upgrade);
        assert_peer_left(&mut delivery);
    });
    let main = ui::open_registered(true, path.clone(), move || Some(service.clone()))
        .unwrap()
        .unwrap();
    wait_for(
        || ui::delivery_status() == DeliveryStatus::MissingCredential,
        "unreadable R in tray",
    )
    .await;
    verify_recovery_terminal_buttons();
    verify_pair_button(main.window());
    click(main.window(), 200.0, 188.0);
    let window = ui::visible_pairing().unwrap();
    assert!(!window.get_adding_device());
    assert_eq!(main.get_page(), windows_app::ReceiverPage::Pairing);
    assert_eq!(window.get_stage(), PairingStage::Preparing);
    verify_preparation(&window);
    prepared.send(()).unwrap();
    stage(&window, PairingStage::RecoveryUnavailable).await;
    let window = choose_new_registration(&window, (220.0, 333.0));
    capture_waiting(&window).await;
    let pixels = qr_pixels(&window);
    let width = pixels.len().isqrt();
    scan.send(decode_pixels(width, width, &pixels)).unwrap();
    stage(&window, PairingStage::Completed).await;
    wait_for(
        || ui::delivery_status() == DeliveryStatus::Ready,
        "tray follows re-enrolled Receiver",
    )
    .await;
    window.invoke_finish_naming();
    assert_eq!(main.get_page(), windows_app::ReceiverPage::Devices);
    assert!(main.window().is_visible());
    let mut stored: Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
    stored["protected_receiver_token"] = json!([1]);
    fs::write(&path, stored.to_string()).unwrap();
    click(main.window(), 200.0, 188.0);
    let recovery = ui::visible_pairing().expect("Main opened recovery for unreadable R");
    let replacement = register_after_canceled_approval(recovery, deny).await;
    assert!(!replacement.get_adding_device());
    stage(&replacement, PairingStage::Waiting).await;
    let pixels = qr_pixels(&replacement);
    let width = pixels.len().isqrt();
    second_scan
        .send(decode_pixels(width, width, &pixels))
        .unwrap();
    stage(&replacement, PairingStage::Connecting).await;
    wait_for(
        || upgrade_waiting.try_recv().is_ok(),
        "replacement R reached its first upgrade",
    )
    .await;
    reopen_pending_replacement(&main, &replacement, &path.with_extension("pending.json")).await;
    resume.send(()).unwrap();
    stage(&replacement, PairingStage::Failed).await;
    assert!(replacement.get_qr().to_rgb8().is_none());
    assert_eq!(fs::read_to_string(&path).unwrap(), stored.to_string());
    assert!(!path.with_extension("pending.json").exists());
    evidence(replacement.window(), "replacement-upgrade-failed");
    ui::close();
    server.join().unwrap();
}

fn cancel_unapproved_recovery(
    tls: &native_tls::TlsAcceptor,
    listener: &TcpListener,
    denied: mpsc::Receiver<()>,
) {
    let mut request = read_creation(
        accept(tls, listener),
        json!({"mode":"recover_receiver","receiverId":"receiver-1"}),
    );
    let mut session = snapshot("no-approver", "awaiting_authorization", 30);
    session["mode"] = json!("recover_receiver");
    write_response(
        request.get_mut(),
        "201 Created",
        &json!({
            "session":session,"pairingToken":TOKEN,"pairingTokenExpiresAt":session["expiresAt"]
        }),
    );
    drop(request);
    let mut events = accept_events(accept(tls, listener), "no-approver");
    send_state(&mut events, &session);
    denied.recv_timeout(Duration::from_secs(8)).unwrap();
    session["state"] = json!("canceled");
    send_state(&mut events, &session);
    events
        .close(Some(CloseFrame {
            code: CloseCode::Policy,
            reason: "pairing_session_closed".into(),
        }))
        .unwrap();
}

async fn register_after_canceled_approval(
    recovery: ReceiverWindow,
    deny: mpsc::Sender<()>,
) -> ReceiverWindow {
    stage(&recovery, PairingStage::Waiting).await;
    deny.send(()).unwrap();
    stage(&recovery, PairingStage::Canceled).await;
    choose_new_registration(&recovery, (370.0, 40.0))
}

fn choose_new_registration(recovery: &ReceiverWindow, (x, y): (f32, f32)) -> ReceiverWindow {
    assert!(recovery.get_recovering_receiver());
    click(recovery.window(), x, y);
    let pairing = ui::visible_pairing().unwrap();
    assert!(!pairing.get_recovering_receiver());
    pairing
}

async fn reopen_pending_replacement(
    main: &windows_app::ReceiverWindow,
    replacement: &ReceiverWindow,
    pending: &std::path::Path,
) {
    let staged = fs::read(pending).unwrap();
    let host = crate::main_capture::fixture_window(440, 560).expect("visible replacement window");
    ui::open_settings();
    assert!(ui::settings_visible());

    wait_for(
        || crate::main_capture::fixture_window(420, 392).is_some(),
        "the native Settings window appeared",
    )
    .await;
    click_settings_back();
    wait_for(
        || main.get_page() == windows_app::ReceiverPage::Devices && main.window().is_visible(),
        "Settings Back returned to Main",
    )
    .await;
    main.invoke_open_pairing();
    assert!(ui::visible_pairing().is_some());
    assert_eq!(
        crate::main_capture::fixture_window(440, 560),
        Some(host),
        "Main reopened the original replacement window"
    );
    assert_eq!(replacement.get_stage(), PairingStage::Connecting);
    assert_eq!(fs::read(pending).unwrap(), staged);
}

fn click_settings_back() {
    use windows_sys::Win32::UI::WindowsAndMessaging::{
        PostMessageW, WM_LBUTTONDOWN, WM_LBUTTONUP, WM_MOUSEMOVE,
    };
    let window = crate::main_capture::fixture_window(420, 392).expect("visible Settings window");
    // SAFETY: the handle belongs to this fixture's visible Settings window.
    unsafe {
        let point = (36 * crate::window_size::logical_dpi(window) / 96) as isize;
        let position = point | (point << 16);
        assert_ne!(PostMessageW(window, WM_MOUSEMOVE, 0, position), 0);
        assert_ne!(PostMessageW(window, WM_LBUTTONDOWN, 1, position), 0);
        assert_ne!(PostMessageW(window, WM_LBUTTONUP, 0, position), 0);
    }
}

fn verify_recovery_terminal_buttons() {
    use std::{cell::Cell, rc::Rc};

    let window = ReceiverWindow::new().unwrap();
    window.set_page(windows_app::ReceiverPage::Pairing);
    window.set_chinese(true);
    window.show().unwrap();
    let action = Rc::new(Cell::new(None));
    let record = action.clone();
    window.on_refresh(move || record.set(Some("refresh")));
    let record = action.clone();
    window.on_register_new_receiver(move || record.set(Some("register")));

    for terminal in [
        PairingStage::Failed,
        PairingStage::Expired,
        PairingStage::Canceled,
    ] {
        window.set_stage(terminal);
        window.set_recovering_receiver(false);
        let reference = window.window().take_snapshot().unwrap();
        window.set_recovering_receiver(true);
        let recovery = window.window().take_snapshot().unwrap();
        assert!(
            region(&reference, 0, 65, 440, 495) == region(&recovery, 0, 65, 440, 495),
            "recovery uses the regular retry layout for {terminal:?}"
        );
        assert!(pixel(&recovery, 170, 333) == pixel(&recovery, 270, 333));
        assert!(pixel(&recovery, 170, 333) != pixel(&recovery, 150, 333));
        click(window.window(), 220.0, 333.0);
        assert_eq!(action.take(), Some("refresh"));
        click(window.window(), 370.0, 40.0);
        assert_eq!(action.take(), Some("register"));
        window.window().dispatch_event(WindowEvent::PointerExited);
    }
    window.hide().unwrap();
}
