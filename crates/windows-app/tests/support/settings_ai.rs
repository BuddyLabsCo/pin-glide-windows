use std::{fs, fs::OpenOptions, os::windows::fs::OpenOptionsExt, path::Path};

use serde_json::json;
use windows_sys::Win32::{
    Foundation::HWND,
    Globalization::GetUserDefaultUILanguage,
    UI::{
        HiDpi::{DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2, SetThreadDpiAwarenessContext},
        Input::KeyboardAndMouse::{VK_DOWN, VK_RETURN, VK_UP},
        WindowsAndMessaging::{WM_APP, WM_RBUTTONUP},
    },
};

use super::{
    AppProcess, Fixture, assert_label, capture_client, class, click, key, main_capture,
    move_pointer, post, read_settings, seed_registration, visible, wait_for, wait_for_window,
    window_size,
};

const ENTRY: &str = "AI 提取验证码";
const SWITCH: &str = "用 AI 提取验证码";
const SOURCE: &str = "模型来源";
const RETRY: &str = "保存失败，请重试。";

#[path = "settings_custom.rs"]
mod custom;

#[test]
#[ignore = "requires an unlocked interactive Windows desktop"]
fn consent_and_model_source_survive_reopen_restart_and_failed_writes() {
    // SAFETY: the test uses logical coordinates converted to the fixture's physical DPI.
    unsafe {
        assert!(!SetThreadDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2).is_null())
    };
    let fixture = Fixture::new();
    seed_registration(&fixture.path().join("registration.json"), false);
    let windows_path = fixture.path().join("settings.json");
    let path = fixture.path().join("core-settings.json");
    let observer = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    observer.set_nonblocking(true).unwrap();
    let proxy = format!("http://{}", observer.local_addr().unwrap());
    let mut child = AppProcess(
        fixture
            .command()
            .env("HTTPS_PROXY", &proxy)
            .env("HTTP_PROXY", &proxy)
            .env("ALL_PROXY", &proxy)
            .env_remove("NO_PROXY")
            .spawn()
            .unwrap(),
    );
    let (main, settings) = open_settings(&child);
    let handle = settings as usize;
    // SAFETY: Windows returns the current user's UI language without side effects.
    let system_chinese = unsafe { GetUserDefaultUILanguage() & 0x03ff == 4 };
    if !system_chinese {
        click(settings, 350, 90);
        key(settings, VK_DOWN);
        key(settings, VK_RETURN);
    }
    assert_label(settings, ENTRY);
    assert_status(settings, "已关闭");
    move_pointer(settings, 210, 35);
    capture_client(settings, 420, 392, "settings-ai-entry");
    open_ai_settings(settings);
    assert_label(settings, SWITCH);
    assert!(!main_capture::accessible_name(handle, SOURCE).unwrap());
    capture_client(settings, 420, 392, "settings-ai-off");
    let previous_windows = fs::read(&windows_path).unwrap();
    click(settings, 105, 76);
    wait_saved(&path, true, "built_in");
    assert_label(settings, SOURCE);
    click(settings, 210, 35);
    capture_client(settings, 420, 392, "settings-ai-builtin");
    click(settings, 35, 32);
    assert_label(settings, "弹窗显示时长（秒）");
    assert_status(settings, "内置 · 百炼");
    move_pointer(settings, 210, 35);
    capture_client(settings, 420, 392, "settings-ai-builtin-entry");
    open_ai_settings(settings);
    assert_label(settings, SOURCE);
    click(settings, 325, 170);
    key(settings, VK_DOWN);
    key(settings, VK_RETURN);
    wait_saved(&path, true, "custom");
    assert_label(settings, "Base URL");
    click(settings, 210, 35);
    capture_client(settings, 420, 392, "settings-ai-custom-empty");
    click(settings, 35, 32);
    assert_label(settings, "弹窗显示时长（秒）");
    assert_status(settings, "自定义待配置");
    move_pointer(settings, 210, 35);
    capture_client(settings, 420, 392, "settings-ai-custom-awaiting");
    open_ai_settings(settings);
    assert_label(settings, "Base URL");

    let locked = OpenOptions::new()
        .read(true)
        .share_mode(1)
        .open(&path)
        .unwrap();
    click(settings, 325, 170);
    key(settings, VK_UP);
    key(settings, VK_RETURN);
    assert_label(settings, RETRY);
    assert_eq!(read_settings(&path)["source"], "custom");
    assert!(!main_capture::accessible_name(handle, "Base URL").unwrap());
    click(settings, 210, 35);
    capture_client(settings, 420, 392, "settings-ai-source-save-failed");
    drop(locked);
    click(settings, 190, 170);
    wait_saved(&path, true, "built_in");
    let locked = OpenOptions::new()
        .read(true)
        .share_mode(1)
        .open(&path)
        .unwrap();
    main_capture::toggle(handle, SWITCH);
    assert_label(settings, RETRY);
    assert!(!main_capture::accessible_name(handle, SOURCE).unwrap());
    assert_eq!(read_settings(&path)["enabled"], true);
    click(settings, 210, 35);
    capture_client(settings, 420, 392, "settings-ai-switch-save-failed");
    drop(locked);
    click(settings, 280, 76);
    wait_saved(&path, false, "built_in");
    assert_eq!(fs::read(&windows_path).unwrap(), previous_windows);
    click(settings, 35, 32);
    click(settings, 35, 36);
    wait_for(
        || visible(main) && window_size::client_size(main, 400, 576).is_some(),
        "Back must show Main",
    );
    exit_from_tray(&mut child);
    assert!(
        matches!(observer.accept(), Err(error) if error.kind() == std::io::ErrorKind::WouldBlock),
        "isolated Settings must never contact the configured Service"
    );
    let committed = fs::read(&path).unwrap();
    let mut restarted = AppProcess(fixture.command().spawn().unwrap());
    let (_, settings) = open_settings(&restarted);
    assert_status(settings, "已关闭");
    open_ai_settings(settings);
    assert_label(settings, SWITCH);
    assert!(!main_capture::accessible_name(settings as usize, SOURCE).unwrap());
    assert_eq!(fs::read(&path).unwrap(), committed);
    exit_from_tray(&mut restarted);

    check_custom_configuration(&fixture, &proxy, &observer, system_chinese);
}

fn check_custom_configuration(
    fixture: &Fixture,
    proxy: &str,
    observer: &std::net::TcpListener,
    system_chinese: bool,
) {
    let path = fixture.path().join("core-settings.json");
    let provider = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    provider.set_nonblocking(true).unwrap();
    let provider_url = format!("http://{}/v1", provider.local_addr().unwrap());
    let saved = json!({
        "version": 1, "enabled": true, "source": "custom",
        "custom": {
            "base_url": provider_url,
            "model_name": "demo-chat",
            "reasoning_effort": "low",
            "protected_api_key": super::dpapi::protect(b"synthetic-key")
        }
    });
    let mut incomplete = saved.clone();
    incomplete["custom"]["model_name"] = json!(" ");
    fs::write(&path, incomplete.to_string()).unwrap();
    let mut incomplete_app = AppProcess(fixture.command().spawn().unwrap());
    let (_, settings) = open_settings(&incomplete_app);
    assert_status(settings, "自定义待配置");
    open_ai_settings(settings);
    assert_label(settings, "Base URL");
    assert_eq!(
        main_capture::edit_value(settings as usize, "Model name", None),
        " "
    );
    custom::assert_saved_key(settings, "synthetic-key");
    assert_eq!(read_settings(&path), incomplete);
    exit_from_tray(&mut incomplete_app);
    fs::write(&path, saved.to_string()).unwrap();

    let mut restarted = AppProcess(
        fixture
            .command()
            .env("HTTPS_PROXY", proxy)
            .env("HTTP_PROXY", proxy)
            .env("ALL_PROXY", proxy)
            .env("NO_PROXY", "127.0.0.1")
            .spawn()
            .unwrap(),
    );
    let (_, settings) = open_settings(&restarted);
    assert_label(settings, ENTRY);
    assert_status(settings, "自定义");
    move_pointer(settings, 210, 35);
    capture_client(settings, 420, 392, "settings-ai-enabled");
    open_ai_settings(settings);
    assert_label(settings, SWITCH);
    let handle = settings as usize;
    assert_label(settings, "Base URL");
    assert_eq!(
        main_capture::edit_value(handle, "Base URL", None),
        provider_url
    );
    assert_eq!(
        main_capture::edit_value(handle, "Model name", None),
        "demo-chat"
    );
    custom::assert_saved_key(settings, "synthetic-key");
    click(settings, 325, 170);
    key(settings, VK_UP);
    key(settings, VK_RETURN);
    wait_saved(&path, true, "built_in");
    assert_eq!(read_settings(&path)["custom"], saved["custom"]);
    click(settings, 325, 170);
    key(settings, VK_DOWN);
    key(settings, VK_RETURN);
    wait_saved(&path, true, "custom");
    assert_eq!(read_settings(&path), saved);
    click(settings, 35, 32);
    click(settings, 350, 90);
    if system_chinese {
        key(settings, VK_DOWN);
    }
    key(settings, VK_DOWN);
    key(settings, VK_RETURN);
    assert_label(settings, "Interface language");
    open_ai_settings(settings);
    assert_label(settings, "Use AI to extract codes");
    assert_label(settings, "Model source");
    main_capture::toggle(handle, "Use AI to extract codes");
    wait_saved(&path, false, "custom");
    assert!(!main_capture::accessible_name(handle, "Model source").unwrap());
    exit_from_tray(&mut restarted);
    assert!(
        matches!(provider.accept(), Err(error) if error.kind() == std::io::ErrorKind::WouldBlock),
        "selecting configured Custom must never contact its provider"
    );
    assert!(
        matches!(observer.accept(), Err(error) if error.kind() == std::io::ErrorKind::WouldBlock),
        "source selection must not issue a Service credential request"
    );
}

fn open_settings(child: &AppProcess) -> (HWND, HWND) {
    let main = wait_for_window(child.0.id(), |window| {
        visible(window) && window_size::client_size(window, 400, 576).is_some()
    });
    click(main, 360, 40);
    let settings = wait_for_window(child.0.id(), |window| {
        visible(window) && window_size::client_size(window, 420, 392).is_some()
    });
    (main, settings)
}

fn open_ai_settings(settings: HWND) {
    click(settings, 210, 350);
}

fn assert_status(settings: HWND, expected: &str) {
    wait_for(
        || {
            main_capture::accessible_description(settings as usize, ENTRY).as_deref()
                == Some(expected)
        },
        expected,
    );
}

pub(super) fn exit_from_tray(child: &mut AppProcess) {
    let process = child.0.id();
    let tray = wait_for_window(process, |window| {
        class(window) == "BuddyLabsCo.PinGlide.Tray"
    });
    post(tray, WM_APP + 1, 1, WM_RBUTTONUP as isize);
    let menu = wait_for_window(process, |window| {
        visible(window) && class(window) == "#32768"
    });
    for code in [VK_DOWN, VK_DOWN, VK_DOWN, VK_RETURN] {
        key(menu, code);
    }
    wait_for(
        || child.0.try_wait().unwrap().is_some(),
        "receiver must exit through the tray",
    );
    assert!(child.0.wait().unwrap().success());
}

#[cfg(debug_assertions)]
#[test]
#[ignore = "requires an unlocked interactive Windows desktop"]
fn desktop_exit_waits_for_accepted_save_and_restores_it() {
    const MODE: &str = "PINGLIDE_SETTINGS_EXIT_CHILD";
    if std::env::var_os(MODE).is_some() {
        let directory =
            std::path::PathBuf::from(std::env::var_os("PINGLIDE_TEST_DIRECTORY").unwrap());
        let exit = std::thread::spawn(move || {
            wait_for(
                || directory.join("core-settings.accepted").exists(),
                "save must be accepted",
            );
            slint::quit_event_loop().unwrap();
            fs::write(directory.join("exit-requested"), []).unwrap();
        });
        windows_app::launch_with_connection(true, || None).unwrap();
        exit.join().unwrap();
        return;
    }
    // SAFETY: use the test thread's per-monitor coordinates for the fixture windows.
    unsafe {
        assert!(!SetThreadDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2).is_null())
    };
    let fixture = Fixture::new();
    seed_registration(&fixture.path().join("registration.json"), false);
    let path = fixture.path().join("core-settings.json");
    let previous = json!({"version":1,"enabled":false,"source":"built_in"}).to_string();
    fs::write(&path, &previous).unwrap();
    fs::write(
        fixture.path().join("settings.json"),
        json!({"version":3,"language":"chinese"}).to_string(),
    )
    .unwrap();
    let hold = path.with_extension("hold");
    fs::write(&hold, []).unwrap();
    let mut child = AppProcess(
        std::process::Command::new(std::env::current_exe().unwrap())
            .args([
                "settings_ai::desktop_exit_waits_for_accepted_save_and_restores_it",
                "--ignored",
                "--exact",
            ])
            .env(MODE, "1")
            .env("PINGLIDE_TEST_DIRECTORY", fixture.path())
            .spawn()
            .unwrap(),
    );
    let (_, settings) = open_settings(&child);
    open_ai_settings(settings);
    assert_label(settings, SWITCH);
    click(settings, 105, 76);
    wait_for(
        || fixture.path().join("exit-requested").exists(),
        "exit must be requested during the save",
    );
    assert!(child.0.try_wait().unwrap().is_none());
    assert_eq!(fs::read_to_string(&path).unwrap(), previous);
    fs::remove_file(hold).unwrap();
    wait_for(
        || child.0.try_wait().unwrap().is_some(),
        "the accepted save must finish before exit",
    );
    assert!(child.0.wait().unwrap().success());
    wait_saved(&path, true, "built_in");
    let committed = fs::read(&path).unwrap();
    let mut restarted = AppProcess(fixture.command().spawn().unwrap());
    let (_, settings) = open_settings(&restarted);
    assert_status(settings, "内置 · 百炼");
    open_ai_settings(settings);
    assert_label(settings, SOURCE);
    assert_eq!(fs::read(&path).unwrap(), committed);
    exit_from_tray(&mut restarted);
}

fn wait_saved(path: &Path, enabled: bool, source: &str) {
    wait_for(
        || {
            path.exists()
                && read_settings(path)["enabled"] == enabled
                && read_settings(path)["source"] == source
        },
        "Core settings were not saved",
    );
}
