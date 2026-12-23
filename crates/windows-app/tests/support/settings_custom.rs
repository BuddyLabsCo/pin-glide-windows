use super::*;

const URL: &str = "https://api.example.com/v1";
const MASK: &str = "••••••••";

#[test]
#[ignore = "requires an unlocked interactive Windows desktop"]
fn custom_edits_commit_mask_retry_and_restore() {
    // SAFETY: the test interacts only with windows owned by the isolated fixture.
    unsafe {
        assert!(!SetThreadDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2).is_null())
    };
    let fixture = Fixture::new();
    let registration = fixture.path().join("registration.json");
    seed_registration(&registration, false);
    let path = fixture.path().join("core-settings.json");
    let preferences = fixture.path().join("settings.json");
    fs::write(
        &path,
        json!({"version":1,"enabled":true,"source":"custom"}).to_string(),
    )
    .unwrap();
    let mut child = AppProcess(fixture.command().spawn().unwrap());
    let (_, settings) = open_settings(&child);
    // SAFETY: this query only reads the Windows UI language.
    if unsafe { GetUserDefaultUILanguage() & 0x03ff != 4 } {
        click(settings, 350, 90);
        key(settings, VK_DOWN);
        key(settings, VK_RETURN);
    }
    let windows_before = fs::read(&preferences).unwrap();
    assert_status(settings, "自定义待配置");
    click(settings, 210, 330);
    assert_label(settings, "Base URL");
    click(settings, 210, 35);
    capture_client(settings, 420, 392, "settings-ai-custom-empty");

    edit(settings, "Base URL", URL);
    edit(settings, "Model name", "demo-chat");
    assert!(read_settings(&path).get("custom").is_none());
    click(settings, 210, 35);
    capture_client(settings, 420, 392, "settings-ai-custom-edit");
    edit(settings, "Reasoning Effort", "low");
    edit(settings, "API Key", "demo");
    wait_custom(&path, "model_name", "demo-chat");
    edit(settings, "API Key", "demo-key");
    wait_for(
        || {
            super::super::dpapi::unprotect(&read_settings(&path)["custom"]["protected_api_key"])
                == b"demo-key"
        },
        "quick key edits must commit the entire value",
    );
    let committed = read_settings(&path);
    assert_masked(settings);
    click(settings, 210, 35);
    capture_client(settings, 420, 392, "settings-ai-custom-saved");
    click(settings, 362, 277);
    assert_label(settings, "隐藏");
    assert_eq!(value(settings, "API Key"), "demo-key");
    click(settings, 210, 35);
    capture_client(settings, 420, 392, "settings-ai-custom-revealed");
    click(settings, 362, 277);
    assert_label(settings, "显示");
    assert_masked(settings);
    click(settings, 362, 277);
    assert_label(settings, "隐藏");
    assert_eq!(value(settings, "API Key"), "demo-key");
    click(settings, 210, 35);
    capture_client(settings, 420, 392, "settings-ai-custom-revealed");
    click(settings, 362, 277);
    assert_label(settings, "显示");

    edit(settings, "Base URL", "http://api.example.com/v1");
    edit(settings, "Model name", "demo-chat-3");
    assert_label(settings, "请用 HTTPS 地址，本机回环地址可用 HTTP。");
    assert_eq!(value(settings, "API Key"), "");
    assert_eq!(read_settings(&path), committed);
    click(settings, 210, 35);
    capture_client(settings, 420, 392, "settings-ai-custom-invalid");
    click(settings, 35, 32);
    assert_status(settings, "自定义");
    capture_client(settings, 420, 392, "settings-ai-enabled");
    click(settings, 210, 330);
    assert_label(settings, "Base URL");
    assert_eq!(value(settings, "Base URL"), URL);
    assert_eq!(value(settings, "Model name"), "demo-chat");
    assert_masked(settings);

    let locked = OpenOptions::new()
        .read(true)
        .share_mode(1)
        .open(&path)
        .unwrap();
    edit(settings, "Model name", "demo-chat-2");
    assert_label(settings, RETRY);
    assert_eq!(value(settings, "Model name"), "demo-chat-2");
    assert_eq!(read_settings(&path), committed);
    click(settings, 210, 35);
    capture_client(settings, 420, 392, "settings-ai-custom-save-failed");
    drop(locked);
    click(settings, 100, 340);
    wait_custom(&path, "model_name", "demo-chat-2");
    assert!(!main_capture::accessible_name(settings as usize, RETRY).unwrap());
    edit(settings, "Base URL", "https://api.example.com:443/v2");
    wait_custom(&path, "base_url", "https://api.example.com:443/v2");
    assert_eq!(
        read_settings(&path)["custom"]["protected_api_key"],
        committed["custom"]["protected_api_key"]
    );
    edit(settings, "Reasoning Effort", "");
    wait_for(
        || read_settings(&path)["custom"]["reasoning_effort"].is_null(),
        "clearing effort must commit",
    );
    edit(settings, "Base URL", "https://different.example.com/v1");
    assert_eq!(value(settings, "API Key"), "");
    edit(settings, "Base URL", URL);
    wait_custom(&path, "base_url", URL);
    assert_masked(settings);
    assert_eq!(fs::read(&preferences).unwrap(), windows_before);
    click(settings, 362, 277);
    assert_label(settings, "隐藏");
    click(settings, 35, 32);
    click(settings, 210, 330);
    assert_label(settings, "显示");
    assert_masked(settings);
    edit(settings, "Model name", "");
    click(settings, 325, 170);
    key(settings, VK_UP);
    key(settings, VK_RETURN);
    wait_saved(&path, true, "built_in");
    click(settings, 325, 170);
    key(settings, VK_DOWN);
    key(settings, VK_RETURN);
    wait_saved(&path, true, "custom");
    assert_label(settings, "Base URL");
    assert_eq!(value(settings, "Model name"), "demo-chat-2");
    edit(settings, "Model name", "");
    main_capture::toggle(settings as usize, SWITCH);
    wait_saved(&path, false, "custom");
    main_capture::toggle(settings as usize, SWITCH);
    wait_saved(&path, true, "custom");
    assert_label(settings, "Base URL");
    assert_eq!(value(settings, "Model name"), "demo-chat-2");
    let committed = fs::read(&path).unwrap();
    click(settings, 35, 32);
    assert_label(settings, "弹窗显示时长（秒）");
    click(settings, 330, 270);
    edit(settings, "弹窗显示时长（秒）", "45");
    click(settings, 210, 35);
    wait_for(
        || read_settings(&preferences)["popup_duration_seconds"] == 45,
        "Windows preference must save independently",
    );
    assert_eq!(fs::read(&path).unwrap(), committed);
    exit_from_tray(&mut child);
    assert_settings_survive_registration_replacement(&fixture, &registration, &path);
}

fn assert_settings_survive_registration_replacement(
    fixture: &Fixture,
    registration: &Path,
    path: &Path,
) {
    let committed = fs::read(path).unwrap();
    let replacement = json!({
        "version":4,
        "receiver_id":"replacement",
        "active_pairings":{
            "replacement-pairing":{
                "sender_id":"replacement-sender",
                "name":"Replacement",
                "protected_key":super::super::dpapi::protect(&[9;32])
            }
        },
        "protected_receiver_token":super::super::dpapi::protect(b"synthetic-replacement-token")
    });
    for record in [
        json!({"version":4,"receiver_revoked":true,"active_pairings":{}}),
        replacement,
    ] {
        fs::write(registration, record.to_string()).unwrap();
        let core = receiver_core::Core::start(
            windows_app::platform_storage(fixture.path().into()),
            false,
            || {},
        )
        .unwrap();
        assert_eq!(core.settings().source, receiver_core::ModelSource::Custom);
        assert_eq!(fs::read(path).unwrap(), committed);
        assert_eq!(core.reveal_custom_key(URL).unwrap().as_str(), "demo-key");
        assert!(!format!("{:?}", core.settings()).contains("demo-key"));
    }
    for entry in fs::read_dir(fixture.path()).unwrap() {
        let path = entry.unwrap().path();
        if path.is_file() {
            assert!(
                !fs::read(path)
                    .unwrap()
                    .windows(b"demo-key".len())
                    .any(|bytes| bytes == b"demo-key")
            );
        }
    }
}

fn edit(settings: HWND, label: &str, text: &str) {
    main_capture::edit_value(settings as usize, label, Some(text));
}

fn value(settings: HWND, label: &str) -> String {
    main_capture::edit_value(settings as usize, label, None)
}

pub(super) fn assert_masked(settings: HWND) {
    let key = value(settings, "API Key");
    assert!(
        key.is_empty() || key == MASK || key == "●●●●●●●●",
        "API Key must be masked"
    );
}

fn wait_custom(path: &Path, field: &str, expected: &str) {
    wait_for(
        || read_settings(path)["custom"][field] == expected,
        "Custom change must be saved",
    );
}
