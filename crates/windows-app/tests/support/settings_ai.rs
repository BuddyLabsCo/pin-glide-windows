use std::{fs, fs::OpenOptions, os::windows::fs::OpenOptionsExt, path::Path};

use serde_json::json;
use windows_sys::Win32::{
    Globalization::GetUserDefaultUILanguage,
    UI::{
        HiDpi::{DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2, SetThreadDpiAwarenessContext},
        Input::KeyboardAndMouse::{VK_DOWN, VK_RETURN, VK_UP},
    },
};

use super::{
    AppProcess, Fixture, assert_label, capture_client, click, key, main_capture, read_settings,
    seed_registration, visible, wait_for, wait_for_window, window_size,
};

const ENTRY: &str = "AI 提取验证码";
const SWITCH: &str = "用 AI 提取验证码";
const SOURCE: &str = "模型来源";
const RETRY: &str = "保存失败，请重试。";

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
    let child = AppProcess(fixture.command().spawn().unwrap());
    let main = wait_for_window(child.0.id(), |window| {
        window_size::client_size(window, 400, 576).is_some()
    });
    click(main, 360, 40);
    let settings = wait_for_window(child.0.id(), |window| {
        window_size::client_size(window, 420, 392).is_some()
    });
    let handle = settings as usize;
    // SAFETY: Windows returns the current user's UI language without side effects.
    let system_chinese = unsafe { GetUserDefaultUILanguage() & 0x03ff == 4 };
    if !system_chinese {
        click(settings, 350, 90);
        key(settings, VK_DOWN);
        key(settings, VK_RETURN);
    }
    assert_label(settings, ENTRY);
    capture_client(settings, 420, 392, "settings-ai-entry");
    click(settings, 210, 330);
    assert_label(settings, SWITCH);
    assert!(!main_capture::accessible_name(handle, SOURCE).unwrap());
    capture_client(settings, 420, 392, "settings-ai-off");
    let previous_windows = fs::read(&windows_path).unwrap();
    main_capture::toggle(handle, SWITCH);
    wait_saved(&path, true, "built_in");
    assert_label(settings, SOURCE);
    click(settings, 210, 35);
    capture_client(settings, 420, 392, "settings-ai-builtin");
    click(settings, 35, 32);
    assert_label(settings, "弹窗显示时长（秒）");
    capture_client(settings, 420, 392, "settings-ai-builtin-entry");
    click(settings, 210, 330);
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
    capture_client(settings, 420, 392, "settings-ai-custom-awaiting");
    click(settings, 210, 330);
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
    wait_for(|| visible(main), "Back must show Main");
    drop(child);

    let saved = json!({
        "version": 1, "enabled": true, "source": "custom",
        "custom": {
            "base_url": "https://api.example.com/v1",
            "model_name": "demo-chat",
            "reasoning_effort": "low",
            "protected_api_key": super::dpapi::protect(b"synthetic-key")
        }
    });
    fs::write(&path, saved.to_string()).unwrap();

    let restarted = AppProcess(fixture.command().spawn().unwrap());
    let main = wait_for_window(restarted.0.id(), |window| {
        window_size::client_size(window, 400, 576).is_some()
    });
    click(main, 360, 40);
    let settings = wait_for_window(restarted.0.id(), |window| {
        window_size::client_size(window, 420, 392).is_some()
    });
    assert_label(settings, ENTRY);
    capture_client(settings, 420, 392, "settings-ai-enabled");
    click(settings, 210, 330);
    assert_label(settings, SWITCH);
    let handle = settings as usize;
    assert_label(settings, "Base URL");
    assert_eq!(
        main_capture::edit_value(handle, "Base URL", None),
        "https://api.example.com/v1"
    );
    assert_eq!(
        main_capture::edit_value(handle, "Model name", None),
        "demo-chat"
    );
    assert_eq!(
        main_capture::edit_value(handle, "API Key", None),
        "••••••••"
    );
    click(settings, 35, 32);
    click(settings, 350, 90);
    if system_chinese {
        key(settings, VK_DOWN);
    }
    key(settings, VK_DOWN);
    key(settings, VK_RETURN);
    assert_label(settings, "Interface language");
    click(settings, 210, 330);
    assert_label(settings, "Use AI to extract codes");
    assert_label(settings, "Model source");
    main_capture::toggle(handle, "Use AI to extract codes");
    wait_saved(&path, false, "custom");
    assert!(!main_capture::accessible_name(handle, "Model source").unwrap());
    drop(restarted);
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
