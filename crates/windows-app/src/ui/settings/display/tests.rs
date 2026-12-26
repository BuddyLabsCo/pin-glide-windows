use std::{fs, os::windows::fs::OpenOptionsExt, path::Path};

use slint::{
    ComponentHandle, LogicalPosition, LogicalSize, Window,
    platform::{Key, PointerEventButton, WindowEvent},
};
use windows_sys::Win32::UI::WindowsAndMessaging::{
    IsWindow, PostMessageW, SendMessageW, WM_DISPLAYCHANGE, WM_KEYDOWN, WM_KEYUP,
    WM_WTSSESSION_CHANGE, WTS_SESSION_UNLOCK,
};

use windows_sys::Win32::UI::Input::KeyboardAndMouse::VK_ESCAPE;

use super::*;

#[path = "../../../../tests/support/display_desktop.rs"]
mod desktop;
mod placement;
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
            crate::select_backend().unwrap();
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
            let physical = displays::active().unwrap()[0];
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
                verify_failed_overlay_and_shortcut_capture(&settings, &store).await;
                verify_unavailable_choice(&settings, &path, &store, tray_hwnd).await;
                placement::verify(&settings, &path, &store, tray_hwnd, physical).await;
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

    let mut mirrored = displays_at(1);
    mirrored.push(Display {
        id: [99; 32],
        ..mirrored[0]
    });
    SIMULATED.replace(Some(mirrored));
    click(window, 355.0, 290.0);
    assert_open(1).await;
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
    check_scroll(window, store).await;
    click(window, 355.0, 290.0);
    assert_open(6).await;
    SIMULATED.replace(Some(displays_at(2)));
    display_change(tray);
    assert_closed().await;
    assert_eq!(saved(store), 1);
}

async fn check_scroll(window: &Window, store: &SettingsStore) {
    window.dispatch_event(WindowEvent::PointerScrolled {
        position: LogicalPosition::new(300.0, 350.0),
        delta_x: 0.0,
        delta_y: 120.0,
    });
    pause(180).await;
    click(window, 280.0, 332.0);
    assert_closed().await;
    assert_eq!(saved(store), 1, "the wheel must reveal the first option");

    click(window, 355.0, 290.0);
    assert_open(6).await;
    press(window, Key::End);
    press(window, Key::Return);
    assert_closed().await;
    assert_eq!(saved(store), 6);

    click(window, 355.0, 290.0);
    assert_open(6).await;
    let start = LogicalPosition::new(379.0, 391.0);
    let end = LogicalPosition::new(379.0, 321.0);
    let button = PointerEventButton::Left;
    window.dispatch_event(WindowEvent::PointerMoved { position: start });
    window.dispatch_event(WindowEvent::PointerPressed {
        position: start,
        button,
    });
    window.dispatch_event(WindowEvent::PointerMoved { position: end });
    window.dispatch_event(WindowEvent::PointerReleased {
        position: end,
        button,
    });
    click(window, 280.0, 332.0);
    assert_closed().await;
    assert_eq!(
        saved(store),
        1,
        "dragging the thumb must reveal the first option"
    );
}

async fn verify_failed_overlay_and_shortcut_capture(
    settings: &ReceiverWindow,
    store: &SettingsStore,
) {
    use crate::platform::displays::{FAILED_NUMBER, LAST_NUMBER};
    let window = settings.window();
    LAST_NUMBER.set(std::ptr::null_mut());
    FAILED_NUMBER.set(Some(2));
    click(window, 355.0, 290.0);
    assert_closed().await;
    assert!(WindowInner::from_pub(window).active_popups().is_empty());
    assert!(settings.get_popup_display_open_failed());
    let partial = LAST_NUMBER.get();
    assert!(!partial.is_null());
    // SAFETY: IsWindow only checks whether the test-created handle is still live.
    assert_eq!(unsafe { IsWindow(partial) }, 0);
    assert_eq!(saved(store), 1);

    FAILED_NUMBER.set(None);
    settings.invoke_change_shortcut();
    assert!(settings.get_capturing_shortcut());
    click(window, 355.0, 290.0);
    assert_open(2).await;
    assert!(!settings.get_popup_display_open_failed());
    assert!(!settings.get_capturing_shortcut());
    let hwnd = platform::window_geometry::with_hwnd(window, |hwnd| hwnd).unwrap();
    // SAFETY: both native key messages go to the live fixture window.
    unsafe {
        assert_ne!(PostMessageW(hwnd, WM_KEYDOWN, VK_ESCAPE.into(), 1), 0);
        assert_ne!(PostMessageW(hwnd, WM_KEYUP, VK_ESCAPE.into(), 1), 0);
    }
    assert_closed().await;
    assert!(WindowInner::from_pub(window).active_popups().is_empty());
    assert_eq!(saved(store), 1);
}

fn saved(store: &SettingsStore) -> i32 {
    store.read().unwrap().unwrap().popup_display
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
    click(window, 355.0, 290.0);
    assert_open(2).await;
    press(window, Key::Escape);
    assert_closed().await;
    assert_eq!(settings.get_popup_display(), 3);

    settings.set_chinese(false);
    settings.set_language_index(2);
    settings.invoke_focus_page();
    click(window, 355.0, 290.0);
    assert_open(2).await;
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

#[track_caller]
fn assert_open(count: usize) -> impl std::future::Future<Output = ()> {
    let caller = std::panic::Location::caller();
    async move {
        pause(60).await;
        assert_eq!(
            IDENTIFICATION.with_borrow(|state| state.as_ref().map(|state| state._numbers.len())),
            Some(count),
            "the picker must open at {caller}",
        );
    }
}

async fn assert_closed() {
    pause(60).await;
    assert!(IDENTIFICATION.with_borrow(Option::is_none));
}

fn display_change(tray: windows_sys::Win32::Foundation::HWND) {
    // SAFETY: only the fixture's tray receives this simulated display event.
    unsafe { SendMessageW(tray, WM_DISPLAYCHANGE, 0, 0) };
}
