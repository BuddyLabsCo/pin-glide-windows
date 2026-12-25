use super::{
    AppProcess, Fixture, assert_label, capture_client, click, keyboard, main_capture,
    read_settings, seed_registration, visible, wait_for, wait_for_window, window_size,
};
use std::{fs, os::windows::fs::OpenOptionsExt};
use windows_sys::Win32::{
    Foundation::{ERROR_HOTKEY_ALREADY_REGISTERED, GetLastError, HWND},
    UI::{
        HiDpi::{DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2, SetThreadDpiAwarenessContext},
        Input::KeyboardAndMouse::{
            GetKeyNameTextW, MOD_ALT, MOD_CONTROL, RegisterHotKey, UnregisterHotKey, VK_CONTROL,
            VK_ESCAPE, VK_F11, VK_MENU, VK_NEXT, VK_PACKET, VK_RETURN,
        },
    },
};

const LABEL: &str = "复制验证码快捷键";
const HINT: &str = "请依次输入单个按键，按Enter提交，按Esc取消。";
const CONFIRMATION: &str = "这是 Windows 常用快捷键，按 Enter 确定。";

#[test]
#[ignore = "requires an unlocked interactive Windows desktop"]
fn shortcut_capture_shows_field_feedback_and_preserves_the_effective_registration() {
    // SAFETY: use physical coordinates when addressing the fixture windows.
    unsafe {
        assert!(
            !SetThreadDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2).is_null()
        );
    }
    let fixture = Fixture::new();
    seed_registration(&fixture.path().join("registration.json"), false);
    let path = fixture.path().join("settings.json");
    let child = AppProcess(fixture.command().spawn().unwrap());
    let settings = open_settings(&child, true);
    if !main_capture::accessible_name(settings as usize, LABEL).unwrap_or(false) {
        click(settings, 350, 90);
        super::key(
            settings,
            windows_sys::Win32::UI::Input::KeyboardAndMouse::VK_DOWN,
        );
        super::key(settings, VK_RETURN);
        assert_label(settings, LABEL);
    }
    assert_label(settings, "未设置");
    capture_client(settings, 420, 392, "settings-shortcut-default");
    begin(settings);
    send_keys(settings, &[VK_CONTROL, b'C'.into()]);
    assert_label(settings, "Ctrl + C，按Enter提交，按Esc取消。");
    send_keys(settings, &[VK_RETURN]);
    assert_label(settings, CONFIRMATION);
    assert!(read_settings(&path).get("shortcut").is_none());
    send_keys(settings, &[VK_ESCAPE]);
    assert_label(settings, "未设置");
    assert!(read_settings(&path).get("shortcut").is_none());
    begin(settings);
    send_keys(settings, &[VK_CONTROL]);
    assert_label(settings, "Ctrl，请继续输入");
    send_keys(settings, &[b'K'.into()]);
    assert_label(settings, "Ctrl + K，按Enter提交，按Esc取消。");
    send_keys(settings, &[b'D'.into()]);
    assert_label(settings, "Ctrl + K + D，按Enter提交，按Esc取消。");
    send_keys(settings, &[VK_RETURN]);
    assert_label(settings, "全局快捷键只能包含一个普通键。请重新录入。");
    assert!(read_settings(&path).get("shortcut").is_none());
    let occupied = Occupied::new(MOD_CONTROL | MOD_ALT, b'Q'.into());
    begin(settings);
    send_keys(settings, &[VK_CONTROL, VK_MENU, b'Q'.into(), VK_RETURN]);
    assert_label(settings, "此快捷键已被占用。");
    assert_label(settings, "未设置");
    assert!(read_settings(&path).get("shortcut").is_none());
    capture_client(settings, 420, 392, "settings-shortcut-first-conflict");
    drop(occupied);
    begin(settings);
    send_keys(settings, &[VK_MENU, VK_CONTROL, VK_CONTROL, b'V'.into()]);
    assert_label(settings, "Alt + Ctrl + V，按Enter提交，按Esc取消。");
    send_keys(settings, &[VK_RETURN]);
    assert_label(settings, CONFIRMATION);
    assert!(read_settings(&path).get("shortcut").is_none());
    send_keys(settings, &[VK_RETURN]);
    wait_for(
        || read_settings(&path)["shortcut"]["key"] == b'V',
        "Enter must save the confirmed Windows shortcut",
    );
    assert_label(settings, "Ctrl + Alt + V");
    assert_eq!(read_settings(&path)["shortcut"]["key"], b'V');
    let saved = fs::read(&path).unwrap();
    capture_client(settings, 420, 392, "settings-shortcut-assigned");
    click(settings, 170, 35);
    begin(settings);
    capture_client(settings, 420, 392, "settings-shortcut-capture");
    send_keys(settings, &[b'Q'.into()]);
    assert_label(settings, "Q，请继续输入");
    send_keys(settings, &[VK_ESCAPE]);
    assert_label(settings, "Ctrl + Alt + V");
    assert_eq!(fs::read(&path).unwrap(), saved);

    // SAFETY: reserve a test chord on the current thread to simulate another app owning it.
    let occupied = Occupied::new(MOD_CONTROL | MOD_ALT, b'Q'.into());
    begin(settings);
    send_keys(settings, &[VK_CONTROL, VK_MENU, b'Q'.into(), VK_RETURN]);
    assert_label(settings, "此快捷键已被占用，原有快捷键保持不变。");
    drop(occupied);
    capture_client(settings, 420, 392, "settings-shortcut-conflict");
    assert_label(settings, "Ctrl + Alt + V");
    assert_eq!(fs::read(&path).unwrap(), saved);

    let locked = fs::OpenOptions::new()
        .read(true)
        .share_mode(1)
        .open(&path)
        .unwrap();
    begin(settings);
    send_keys(settings, &[VK_CONTROL, VK_MENU, b'Q'.into(), VK_RETURN]);
    assert_label(settings, "无法保存快捷键，请重试。");
    capture_client(settings, 420, 392, "settings-shortcut-save-failed");
    assert_label(settings, "Ctrl + Alt + V");
    assert_eq!(fs::read(&path).unwrap(), saved);
    assert!(
        !Occupied::available(MOD_CONTROL | MOD_ALT, b'V'.into()),
        "the old OS registration must survive a failed save"
    );
    drop(Occupied::new(MOD_CONTROL | MOD_ALT, b'Q'.into()));
    drop(locked);
    begin(settings);
    send_keys(settings, &[VK_CONTROL, VK_MENU, b'Q'.into(), VK_RETURN]);
    assert_label(settings, "Ctrl + Alt + Q");
    assert_eq!(read_settings(&path)["shortcut"]["key"], b'Q');
    drop(Occupied::new(MOD_CONTROL | MOD_ALT, b'V'.into()));

    drop(child);
    let restarted = AppProcess(fixture.command().spawn().unwrap());
    let settings = open_settings(&restarted, false);
    assert_label(settings, "Ctrl + Alt + Q");
    begin(settings);
    send_keys(settings, &[VK_CONTROL, VK_F11, VK_RETURN]);
    wait_for(
        || read_settings(&path)["shortcut"]["key"] == VK_F11,
        "Enter must save the preceding keys",
    );
    assert_eq!(read_settings(&path)["shortcut"]["modifiers"], MOD_CONTROL);
    begin(settings);
    send_keys(settings, &[VK_CONTROL, VK_NEXT, VK_RETURN]);
    let expected = format!("Ctrl + {}", page_down_name());
    assert_label(settings, &expected);
    let saved = read_settings(&path);
    assert_eq!(saved["shortcut"]["key"], VK_NEXT);
    assert_eq!(saved["shortcut"]["modifiers"], MOD_CONTROL);
    assert!(!Occupied::available(MOD_CONTROL, VK_NEXT.into()));
    click(settings, 354, 210);
    assert_label(settings, "未设置");
    assert!(read_settings(&path).get("shortcut").is_none());
    drop(Occupied::new(MOD_CONTROL, VK_NEXT.into()));
}

#[test]
#[ignore = "requires an interactive Windows desktop"]
fn unavailable_saved_shortcut_can_be_cleared() {
    // SAFETY: use physical coordinates when addressing the fixture windows.
    unsafe {
        assert!(
            !SetThreadDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2).is_null()
        );
    }
    let fixture = Fixture::new();
    seed_registration(&fixture.path().join("registration.json"), false);
    let path = fixture.path().join("settings.json");
    let saved = serde_json::json!({
        "version": 3,
        "language": "chinese",
        "launch_at_login": false,
        "popup_duration_seconds": 30,
        "shortcut": {"key": b'V', "modifiers": MOD_CONTROL | MOD_ALT},
    });
    fs::write(&path, saved.to_string()).unwrap();

    let child = AppProcess(fixture.command().spawn().unwrap());
    let settings = open_settings(&child, false);
    assert_label(settings, "Ctrl + Alt + V");
    capture_client(settings, 420, 392, "settings-shortcut-restored");
    let locked = fs::OpenOptions::new()
        .read(true)
        .share_mode(1)
        .open(&path)
        .unwrap();
    click(settings, 354, 210);
    assert_label(settings, "无法保存快捷键，请重试。");
    capture_client(settings, 420, 392, "settings-shortcut-clear-save-failed");
    assert_eq!(read_settings(&path), saved);
    assert!(!Occupied::available(MOD_CONTROL | MOD_ALT, b'V'.into()));
    drop(locked);
    drop(child);

    let occupied = Occupied::new(MOD_CONTROL | MOD_ALT, b'V'.into());
    let child = AppProcess(fixture.command().spawn().unwrap());
    let settings = open_settings(&child, false);
    let feedback = "已保存的快捷键被占用，当前没有生效的快捷键。";
    assert_label(settings, feedback);
    capture_client(settings, 420, 392, "settings-shortcut-restore-conflict");
    assert_label(settings, "未设置");
    assert_eq!(read_settings(&path), saved);
    click(settings, 354, 210);
    wait_for(
        || {
            read_settings(&path).get("shortcut").is_none()
                && !main_capture::accessible_name(settings as usize, feedback).unwrap()
        },
        "Clear must remove the unavailable shortcut and its feedback",
    );
    assert!(!Occupied::available(MOD_CONTROL | MOD_ALT, b'V'.into()));
    drop(occupied);
}

#[test]
#[ignore = "requires an interactive Windows desktop"]
fn windows_registration_failure_is_shown_when_restoring_a_shortcut() {
    // SAFETY: use physical coordinates when addressing the fixture windows.
    unsafe {
        assert!(
            !SetThreadDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2).is_null()
        );
    }
    let fixture = Fixture::new();
    seed_registration(&fixture.path().join("registration.json"), false);
    let path = fixture.path().join("settings.json");
    let saved = serde_json::json!({
        "version": 3, "language": "chinese", "launch_at_login": false,
        "shortcut": {"key": VK_PACKET, "modifiers": MOD_CONTROL},
    });
    fs::write(&path, saved.to_string()).unwrap();
    let child = AppProcess(fixture.command().spawn().unwrap());
    let settings = open_settings(&child, false);
    assert_label(settings, "无法在 Windows 中注册快捷键，请重试。");
    assert_label(settings, "未设置");
    assert_eq!(read_settings(&path), saved);
    capture_client(settings, 420, 392, "settings-shortcut-register-failed");
}

fn open_settings(child: &AppProcess, activate: bool) -> HWND {
    let main = wait_for_window(child.0.id(), |window| {
        visible(window) && window_size::client_size(window, 400, 576).is_some()
    });
    if activate {
        keyboard::activate(main);
    }
    click(main, 360, 40);
    wait_for_window(child.0.id(), |window| {
        visible(window) && window_size::client_size(window, 420, 392).is_some()
    })
}

fn page_down_name() -> String {
    const EXTENDED_PAGE_DOWN_SCAN_CODE: i32 = 0x0151_0000;
    let mut name = [0; 64];
    // SAFETY: the extended Windows scan code is scalar and the output buffer is writable.
    let length = unsafe {
        GetKeyNameTextW(
            EXTENDED_PAGE_DOWN_SCAN_CODE,
            name.as_mut_ptr(),
            name.len() as i32,
        )
    };
    assert!(length > 0);
    String::from_utf16(&name[..length as usize]).unwrap()
}

struct Occupied;

impl Occupied {
    fn new(modifiers: u32, key: u32) -> Self {
        // SAFETY: the test reserves and releases the chord on the same thread.
        let registered = unsafe { RegisterHotKey(std::ptr::null_mut(), 1, modifiers, key) };
        assert_ne!(registered, 0);
        Self
    }

    fn available(modifiers: u32, key: u32) -> bool {
        // SAFETY: use a separate id on the test thread and release any successful probe.
        unsafe {
            if RegisterHotKey(std::ptr::null_mut(), 2, modifiers, key) == 0 {
                assert_eq!(GetLastError(), ERROR_HOTKEY_ALREADY_REGISTERED);
                return false;
            }
            assert_ne!(UnregisterHotKey(std::ptr::null_mut(), 2), 0);
        }
        true
    }
}

impl Drop for Occupied {
    fn drop(&mut self) {
        // SAFETY: release this test thread's registration.
        unsafe { UnregisterHotKey(std::ptr::null_mut(), 1) };
    }
}

fn begin(settings: HWND) {
    keyboard::activate(settings);
    click(settings, 302, 210);
    assert_label(settings, HINT);
}

fn send_keys(settings: HWND, keys: &[u16]) {
    for &key in keys {
        keyboard::press(settings, &[key]);
    }
}
