use std::{fs, os::windows::fs::OpenOptionsExt, path::Path};

use slint::{
    ComponentHandle, LogicalPosition, LogicalSize, Window,
    platform::{Key, PointerEventButton, WindowEvent},
};
use windows_sys::Win32::UI::WindowsAndMessaging::{
    GetForegroundWindow, SendMessageW, WM_DISPLAYCHANGE, WM_WTSSESSION_CHANGE, WTS_SESSION_UNLOCK,
};

use super::*;
use crate::{
    platform::{self, displays::SIMULATED},
    storage::settings::SettingsStore,
    ui::{self, test_windows::pause},
};

#[test]
#[ignore = "requires an interactive Windows desktop with simulated display layouts"]
fn popup_display_selection_and_sms_placement_follow_the_active_layout() {
    crate::fixture::run_isolated(
        |command| command.arg("--ignored").status().unwrap(),
        |directory| {
            platform::enable_per_monitor_dpi().unwrap();
            crate::startup_tests::select_test_backend().unwrap();
            platform::set_animation_preference_override(Some(false));
            platform::SESSION_QUERY_OVERRIDE.set(Some(|| Some(true)));
            let tray = platform::Tray::new(&platform::wide("Popup display fixture")).unwrap();
            let tray_hwnd = tray.window();
            // SAFETY: the fixture sends the simulated unlock only to its own tray window.
            unsafe {
                SendMessageW(
                    tray_hwnd,
                    WM_WTSSESSION_CHANGE,
                    WTS_SESSION_UNLOCK as usize,
                    0,
                )
            };
            let path = directory.join("settings.json");
            reset_settings(&path, 1);
            SIMULATED.replace(Some(displays_at(2)));
            let settings = crate::ui::settings::test_window(&path);
            settings.set_chinese(true);
            settings.set_startup(true);
            settings.set_language_index(1);
            ui::HOST.replace(Some(settings.clone_strong()));
            settings.show().unwrap();
            settings.invoke_focus_page();
            slint::spawn_local(async move {
                let store = SettingsStore::new(path.clone());
                verify_picker(&settings, &store, tray_hwnd).await;
                verify_unavailable_choice(&settings, &path, &store, tray_hwnd).await;
                verify_placement(&settings, &path, &store, tray_hwnd).await;
                ui::close();
                slint::quit_event_loop().unwrap();
            })
            .unwrap();
            slint::run_event_loop_until_quit().unwrap();
        },
    );
}

async fn verify_picker(
    settings: &ReceiverWindow,
    store: &SettingsStore,
    tray: windows_sys::Win32::Foundation::HWND,
) {
    let window = settings.window();
    window.dispatch_event(WindowEvent::ScaleFactorChanged { scale_factor: 2.0 });
    window.set_size(LogicalSize::new(420.0, 460.0).to_physical(2.0));
    pause(60).await;
    capture("A", window, [0, 0]);

    let mut mirrored = displays_at(1);
    mirrored.push(Display {
        id: [99; 32],
        ..mirrored[0]
    });
    SIMULATED.replace(Some(mirrored));
    click(window, 355.0, 290.0);
    assert_open(1).await;
    capture("C", window, [0, 0]);
    press(window, Key::Escape);
    assert_closed().await;

    SIMULATED.replace(Some(displays_at(3)));
    click(window, 355.0, 290.0);
    assert_open(3).await;
    press(window, Key::DownArrow);
    assert_eq!(store.read().unwrap().unwrap().popup_display, 1);
    click(window, 280.0, 364.0);
    assert_closed().await;
    assert_eq!(store.read().unwrap().unwrap().popup_display, 2);
    press(window, Key::Space);
    assert_open(3).await;
    capture("B", window, [0, 0]);
    click(window, 205.0, 38.0);
    assert_closed().await;

    SIMULATED.replace(Some(displays_at(6)));
    click(window, 355.0, 290.0);
    assert_open(6).await;
    press(window, Key::End);
    press(window, Key::Return);
    assert_closed().await;
    assert_eq!(settings.get_popup_display(), 6);
    click(window, 355.0, 290.0);
    assert_open(6).await;
    capture("D", window, [0, 0]);
    let before_scroll = window.take_snapshot().unwrap();
    window.dispatch_event(WindowEvent::PointerScrolled {
        position: LogicalPosition::new(300.0, 350.0),
        delta_x: 0.0,
        delta_y: 99.0,
    });
    pause(60).await;
    assert_ne!(
        window.take_snapshot().unwrap().as_slice(),
        before_scroll.as_slice()
    );
    SIMULATED.replace(Some(displays_at(2)));
    display_change(tray);
    assert_closed().await;
    assert_eq!(store.read().unwrap().unwrap().popup_display, 6);
}

async fn verify_unavailable_choice(
    settings: &ReceiverWindow,
    path: &Path,
    store: &SettingsStore,
    tray: windows_sys::Win32::Foundation::HWND,
) {
    let window = settings.window();
    SIMULATED.replace(Some(displays_at(3)));
    click(window, 355.0, 290.0);
    assert_open(3).await;
    press(window, Key::End);
    press(window, Key::Return);
    assert_closed().await;
    SIMULATED.replace(Some(displays_at(2)));
    display_change(tray);
    settings.invoke_focus_page();
    pause(60).await;
    capture("E", window, [0, 0]);
    click(window, 355.0, 290.0);
    assert_open(2).await;
    capture("F", window, [0, 0]);
    press(window, Key::Escape);
    assert_closed().await;
    assert_eq!(settings.get_popup_display(), 3);

    settings.set_chinese(false);
    settings.set_language_index(2);
    settings.invoke_focus_page();
    capture("English-unavailable", window, [0, 0]);
    click(window, 355.0, 290.0);
    assert_open(2).await;
    capture("English", window, [0, 0]);
    press(window, Key::Escape);
    assert_closed().await;
    settings.set_chinese(true);
    settings.set_language_index(1);

    let locked = fs::OpenOptions::new()
        .read(true)
        .share_mode(1)
        .open(path)
        .unwrap();
    click(window, 355.0, 290.0);
    assert_open(2).await;
    press(window, Key::Return);
    assert_closed().await;
    assert_eq!(settings.get_popup_display(), 3);
    assert!(settings.get_popup_display_save_failed());
    drop(locked);
    click(window, 355.0, 290.0);
    assert_open(2).await;
    press(window, Key::Return);
    assert_closed().await;
    assert!(!settings.get_popup_display_save_failed());
    assert_eq!(store.read().unwrap().unwrap().popup_display, 1);
}

async fn verify_placement(
    settings: &ReceiverWindow,
    path: &Path,
    store: &SettingsStore,
    tray: windows_sys::Win32::Foundation::HWND,
) {
    let window = settings.window();
    settings.set_chinese(true);
    window.dispatch_event(WindowEvent::ScaleFactorChanged { scale_factor: 1.5 });
    window.set_size(LogicalSize::new(420.0, 460.0).to_physical(1.5));
    window.set_position(slint::PhysicalPosition::new(586, 206));
    pause(60).await;
    // SAFETY: GetForegroundWindow has no preconditions.
    let foreground = unsafe { GetForegroundWindow() };
    click(window, 355.0, 290.0);
    assert_open(2).await;
    // SAFETY: GetForegroundWindow has no preconditions.
    assert_eq!(unsafe { GetForegroundWindow() }, foreground);
    capture("G-settings", window, [586, 206]);
    let mut primary_cards = Vec::new();
    for _ in 0..5 {
        let popup = short_sms().await;
        assert_target(&popup, 0);
        primary_cards.push(popup);
    }
    press(window, Key::DownArrow);
    press(window, Key::Return);
    assert_closed().await;
    let secondary = short_sms().await;
    assert_target(&secondary, 1);
    assert!(!primary_cards[0].window().is_visible());
    for card in &primary_cards[1..] {
        assert_target(card, 0);
    }
    settings.invoke_focus_page();
    pause(60).await;
    capture("five-settings", window, [586, 206]);
    capture_stack("five");
    ui::close_sms();

    let secondary = sms().await;
    assert_target(&secondary, 1);
    capture("H-settings", window, [586, 206]);
    capture_stack("H");
    let mut mixed_dpi = displays_at(2);
    mixed_dpi[1].scale = 1.75;
    mixed_dpi[1].work[3] -= 12;
    SIMULATED.replace(Some(mixed_dpi));
    display_change(tray);
    pause(60).await;
    assert_target(&secondary, 1);
    SIMULATED.replace(Some(displays_at(1)));
    display_change(tray);
    pause(60).await;
    assert_target(&secondary, 0);
    assert_eq!(store.read().unwrap().unwrap().popup_display, 2);
    ui::close_sms();

    SIMULATED.replace(Some(displays_at(3)));
    click(window, 355.0, 290.0);
    assert_open(3).await;
    press(window, Key::End);
    press(window, Key::Return);
    assert_closed().await;
    SIMULATED.replace(Some(displays_at(2)));
    display_change(tray);
    settings.invoke_focus_page();
    pause(60).await;
    assert_target(&sms().await, 0);
    capture("I-settings", window, [586, 206]);
    capture_stack("I");
    assert_eq!(store.read().unwrap().unwrap().popup_display, 3);
    let restarted = crate::ui::settings::test_window(path);
    assert_eq!(restarted.get_popup_display(), 3);
    let mut replacement = displays_at(3);
    replacement[2].id = [77; 32];
    SIMULATED.replace(Some(replacement));
    assert_target(&sms().await, 2);
}

fn reset_settings(path: &Path, number: i32) {
    fs::write(
        path,
        format!(r#"{{"version":3,"popup_display":{number},"popup_duration_seconds":30}}"#),
    )
    .unwrap();
}

fn displays_at(count: u16) -> Vec<Display> {
    (0..count)
        .map(|index| {
            let left = i32::from(index) * 1812;
            Display {
                id: [index; 32],
                bounds: [left, 0, left + 1800, 1125],
                work: [left, 0, left + 1800, 1054],
                scale: 1.5,
                primary: index == 0,
            }
        })
        .collect()
}

fn click(window: &Window, x: f32, y: f32) {
    let position = LogicalPosition::new(x, y);
    let button = PointerEventButton::Left;
    window.dispatch_event(WindowEvent::PointerMoved { position });
    window.dispatch_event(WindowEvent::PointerPressed { position, button });
    window.dispatch_event(WindowEvent::PointerReleased { position, button });
    window.dispatch_event(WindowEvent::PointerExited);
}

fn press(window: &Window, key: Key) {
    window.dispatch_event(WindowEvent::KeyPressed { text: key.into() });
    window.dispatch_event(WindowEvent::KeyReleased { text: key.into() });
}

async fn assert_open(count: usize) {
    pause(60).await;
    assert_eq!(
        IDENTIFICATION.with_borrow(|state| state.as_ref().map(|state| state._numbers.len())),
        Some(count)
    );
}

async fn assert_closed() {
    pause(60).await;
    assert!(IDENTIFICATION.with_borrow(Option::is_none));
}

fn display_change(tray: windows_sys::Win32::Foundation::HWND) {
    // SAFETY: only the fixture's tray receives this simulated display event.
    unsafe { SendMessageW(tray, WM_DISPLAYCHANGE, 0, 0) };
}

async fn sms() -> crate::SmsWindow {
    ui::show_sms(
        receiver_core::Sms {
            body: "【鹊信】这是一条测试短信，验证码 482913。请勿用于真实登录。".into(),
            otp: "482913".into(),
        },
        "我的设备".into(),
        true,
    )
    .await
    .unwrap()
    .unwrap()
}

async fn short_sms() -> crate::SmsWindow {
    ui::show_sms(
        receiver_core::Sms {
            body: "这是一条测试短信。".into(),
            otp: String::new(),
        },
        "我的设备".into(),
        true,
    )
    .await
    .unwrap()
    .unwrap()
}

fn assert_target(popup: &crate::SmsWindow, index: usize) {
    let display = displays::active().unwrap()[index];
    let position = popup.window().position();
    let size = popup.window().size();
    let margin = (12.0 * display.scale).round() as i32;
    assert!(position.y >= display.work[1]);
    assert!(position.y + size.height as i32 <= display.work[3]);
    assert_eq!(position.x + size.width as i32, display.work[2] - margin);
}

fn capture(name: &str, window: &Window, position: [i32; 2]) {
    let Some(directory) =
        std::env::var_os("PINGLIDE_DISPLAY_EVIDENCE").map(std::path::PathBuf::from)
    else {
        return;
    };
    let frame = window.take_snapshot().unwrap();
    let width = frame.width();
    let height = frame.height();
    let mut ppm = format!("P6\n{width} {height}\n255\n").into_bytes();
    ppm.extend(
        frame
            .as_slice()
            .iter()
            .flat_map(|pixel| [pixel.r, pixel.g, pixel.b]),
    );
    fs::write(directory.join(format!("{name}.ppm")), ppm).unwrap();
    fs::write(
        directory.join(format!("{name}.position")),
        format!("{} {}", position[0], position[1]),
    )
    .unwrap();
}

fn capture_stack(name: &str) {
    #[cfg(debug_assertions)]
    for (index, (_, popup)) in ui::synthetic_popup_windows().into_iter().enumerate() {
        let window = popup.window();
        let position = window.position();
        capture(
            &format!("{name}-sms-{index}"),
            window,
            [position.x, position.y],
        );
    }
}
