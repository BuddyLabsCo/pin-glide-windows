use super::*;

use windows_sys::Win32::UI::Input::KeyboardAndMouse::VK_TAB;

const URL: &str = "https://api.example.com/v1";
const MASK: &str = "••••••••";

#[path = "settings_custom_retry.rs"]
mod retry;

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
    click(settings, 80, 206);
    assert_field_focus(settings, 206, false);
    capture_client(settings, 420, 392, "settings-ai-custom-focused-valid");
    edit(settings, "Model name", "demo-chat");
    assert!(read_settings(&path).get("custom").is_none());
    click(settings, 210, 35);
    capture_client(settings, 420, 392, "settings-ai-custom-edit");
    edit(settings, "Reasoning Effort", "low");
    super::super::keyboard::activate(settings);
    click(settings, 80, 276);
    assert_field_focus(settings, 276, false);
    super::super::keyboard::type_text(settings, "demo-key");
    wait_for(
        || {
            let saved = read_settings(&path);
            let protected = &saved["custom"]["protected_api_key"];
            protected.is_array() && super::super::dpapi::unprotect(protected) == b"demo-key"
        },
        "consecutive key presses must commit the entire value",
    );
    click(settings, 210, 35);
    let committed = read_settings(&path);
    assert_masked(settings);
    assert_eq!(
        super::super::dpapi::unprotect(&committed["custom"]["protected_api_key"]),
        b"demo-key"
    );
    click(settings, 210, 35);
    capture_client(settings, 420, 392, "settings-ai-custom-saved");
    click(settings, 362, 277);
    assert_label(settings, "隐藏");
    assert_eq!(value(settings, "API Key"), "demo-key");
    click(settings, 210, 35);
    capture_client(settings, 420, 392, "settings-ai-custom-revealed");
    assert_key_hover(settings, "settings-ai-custom-hide-hover");
    click(settings, 362, 277);
    assert_label(settings, "显示");
    assert_masked(settings);
    assert_key_hover(settings, "settings-ai-custom-show-hover");
    click(settings, 362, 277);
    assert_label(settings, "隐藏");
    assert_eq!(value(settings, "API Key"), "demo-key");
    edit(settings, "Reasoning Effort", "medium");
    wait_custom(&path, "reasoning_effort", "medium");
    assert_label(settings, "显示");
    assert_masked(settings);
    assert_saved_key(settings, "demo-key");
    edit(settings, "Reasoning Effort", "low");
    wait_custom(&path, "reasoning_effort", "low");
    assert_eq!(read_settings(&path), committed);

    edit(settings, "Base URL", "http://api.example.com/v1");
    edit(settings, "Model name", "demo-chat-3");
    assert_label(settings, "请用 HTTPS 地址，本机回环地址可用 HTTP。");
    assert_missing_key(settings);
    assert_eq!(read_settings(&path), committed);
    click(settings, 80, 206);
    assert_field_focus(settings, 206, true);
    capture_client(settings, 420, 392, "settings-ai-custom-focused-invalid");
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
    assert_effort_tab_to_back(settings);

    let locked = OpenOptions::new()
        .read(true)
        .share_mode(1)
        .open(&path)
        .unwrap();
    edit(settings, "Model name", "demo-chat-2");
    assert_label(settings, RETRY);
    assert!(main_capture::live_region_is_polite(
        settings as usize,
        RETRY
    ));
    assert!(!main_capture::keyboard_focusable(settings as usize, RETRY));
    assert_eq!(value(settings, "Model name"), "demo-chat-2");
    assert_eq!(read_settings(&path), committed);
    assert_effort_tab_to_back(settings);
    click(settings, 210, 35);
    capture_client(settings, 420, 392, "settings-ai-custom-save-failed");
    drop(locked);
    edit(settings, "Model name", "demo-chat-2");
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
    assert_missing_key(settings);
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
    let mut restarted = AppProcess(fixture.command().spawn().unwrap());
    let (_, settings) = open_settings(&restarted);
    click(settings, 210, 330);
    assert_label(settings, "API Key");
    assert_saved_key(settings, "demo-key");
    exit_from_tray(&mut restarted);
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
    wait_for(
        || {
            let key = value(settings, "API Key");
            (key.is_empty() || key == MASK || key == "●●●●●●●●") && mask_visible(settings)
        },
        "the rendered saved-key mask must remain visible",
    );
}

pub(super) fn assert_saved_key(settings: HWND, expected: &str) {
    click(settings, 210, 35);
    assert_masked(settings);
    click(settings, 362, 277);
    assert_label(settings, "隐藏");
    assert_eq!(value(settings, "API Key"), expected);
    click(settings, 362, 277);
    assert_label(settings, "显示");
    assert_masked(settings);
}

fn assert_missing_key(settings: HWND) {
    assert_eq!(value(settings, "API Key"), "");
    wait_for(
        || !mask_visible(settings),
        "missing key must have no saved-key mask",
    );
}

fn physical(settings: HWND, logical: i32) -> i32 {
    logical * window_size::logical_dpi(settings) / 96
}

fn mask_visible(settings: HWND) -> bool {
    let (width, height) = (physical(settings, 58), physical(settings, 20));
    let pixels = main_capture::capture_rgb(
        settings,
        (physical(settings, 158), physical(settings, 266)),
        (width, height),
    );
    let mut spans = 0;
    let mut previous = false;
    for x in 0..width {
        let dark = (0..height).any(|y| {
            let start = ((y * width + x) * 3) as usize;
            pixels[start..start + 3] == [34, 49, 47]
        });
        if dark && !previous {
            spans += 1;
        }
        previous = dark;
    }
    spans == 8
}

fn field_pixel(settings: HWND, x: i32, y: i32) -> Vec<u8> {
    main_capture::capture_rgb(
        settings,
        (physical(settings, x), physical(settings, y)),
        (1, 1),
    )
}

fn assert_key_hover(settings: HWND, state: &str) {
    // Back's hover fill proves the pointer exit reached the UI.
    let exited = || {
        field_pixel(settings, 375, 268) == [255, 255, 255]
            && field_pixel(settings, 24, 20) == [234, 242, 238]
    };
    super::super::keyboard::with_pointer_at(settings, 36, 32, || {
        wait_for(exited, "key visibility button must start white");
        super::super::keyboard::with_pointer_at(settings, 362, 277, || {
            wait_for(
                || {
                    let x = physical(settings, 350);
                    let dpi = window_size::logical_dpi(settings);
                    let integer_scale = dpi % 96 == 0;
                    let height = (dpi / 96).max(1) + i32::from(!integer_scale);
                    let border_at = |y| {
                        let pixels = main_capture::capture_rgb(
                            settings,
                            (x, physical(settings, y)),
                            (1, height),
                        );
                        let (pixels, _) = pixels.as_chunks::<3>();
                        let matching = |pixel: &[u8; 3]| *pixel == [213, 223, 217];
                        // Fractional DPI can round the edge into the next physical row.
                        if integer_scale {
                            pixels.iter().all(matching)
                        } else {
                            pixels.iter().any(matching)
                        }
                    };
                    field_pixel(settings, 375, 268) == [237, 245, 241]
                        && border_at(261)
                        && border_at(290)
                },
                "hover fill must preserve both key field borders",
            );
            capture_client(settings, 420, 392, state);
        });
        wait_for(
            exited,
            "key visibility button must return to white after pointer exit",
        );
    });
}

fn assert_effort_tab_to_back(settings: HWND) {
    click(settings, 80, 311);
    assert_field_focus(settings, 311, false);
    key(settings, VK_TAB);
    wait_for(
        || field_pixel(settings, 21, 32) == [76, 128, 116],
        "Tab after Reasoning Effort must focus Back to Settings",
    );
}

fn assert_field_focus(settings: HWND, y: i32, invalid: bool) {
    let border = if invalid {
        [144, 61, 52]
    } else {
        [213, 223, 217]
    };
    wait_for(
        || field_pixel(settings, 148, y) == [0, 107, 96] && field_pixel(settings, 150, y) == border,
        "the independent focus outline must preserve the field border",
    );
}

fn wait_custom(path: &Path, field: &str, expected: &str) {
    wait_for(
        || read_settings(path)["custom"][field] == expected,
        "Custom change must be saved",
    );
}
