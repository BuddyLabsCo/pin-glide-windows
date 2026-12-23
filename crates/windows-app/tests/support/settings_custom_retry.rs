use super::*;

const KEY: &str = "synthetic-retry-key";
const MODEL: &str = "retry-model";
const EFFORT: &str = "retry-effort";
const REVEAL_ERROR: &str = "无法读取密钥，请重新输入。";

#[test]
#[ignore = "requires an unlocked interactive Windows desktop"]
fn failed_source_and_enablement_retries_preserve_and_commit_the_draft() {
    // SAFETY: use the same per-monitor coordinates as the isolated fixture windows.
    unsafe {
        assert!(!SetThreadDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2).is_null())
    };
    for (enabled, source) in [(true, "built_in"), (false, "custom")] {
        let fixture = Fixture::new();
        let (mut child, settings, path) = open_fixture(
            &fixture,
            json!({"version":1,"enabled":enabled,"source":source}),
        );
        let previous = fs::read(&path).unwrap();
        let locked = lock(&path);
        let retry_point = if enabled {
            click(settings, 325, 170);
            key(settings, VK_DOWN);
            key(settings, VK_RETURN);
            (190, 170)
        } else {
            click(settings, 105, 76);
            (280, 76)
        };
        assert_label(settings, RETRY);
        assert_label(settings, "API Key");
        edit(settings, "Base URL", URL);
        edit(settings, "Model name", MODEL);
        edit(settings, "Reasoning Effort", EFFORT);
        edit(settings, "API Key", KEY);
        assert_label(settings, RETRY);
        assert_eq!(fs::read(&path).unwrap(), previous);
        click(settings, 210, 35);
        wait_for(
            || field_pixel(settings, 148, 206) != [0, 107, 96],
            "the Base URL must start unfocused",
        );
        let hold = path.with_extension("hold");
        let accepted = path.with_extension("accepted");
        assert!(!accepted.exists());
        fs::write(&hold, []).unwrap();
        click(settings, retry_point.0, retry_point.1);
        wait_for(
            || accepted.exists(),
            "the locked retry must enter the writer",
        );
        assert_eq!(fs::read(&path).unwrap(), previous);
        fs::remove_file(hold).unwrap();
        // The focus transition confirms the UI has finished the locked retry.
        click(settings, 80, 206);
        assert_field_focus(settings, 206, false);
        assert_label(settings, RETRY);
        assert_draft(settings);
        assert_eq!(fs::read(&path).unwrap(), previous);
        drop(locked);
        click(settings, retry_point.0, retry_point.1);
        wait_saved(&path, true, "custom");
        wait_custom(&path, "model_name", MODEL);
        assert_draft(settings);
        assert_eq!(read_settings(&path)["custom"]["reasoning_effort"], EFFORT);
        assert_eq!(
            super::super::super::dpapi::unprotect(
                &read_settings(&path)["custom"]["protected_api_key"]
            ),
            KEY.as_bytes()
        );
        assert_saved_key(settings, KEY);
        assert!(!main_capture::accessible_name(settings as usize, RETRY).unwrap());
        exit_from_tray(&mut child);
    }
}

#[test]
#[ignore = "requires an unlocked interactive Windows desktop"]
fn failed_show_keeps_the_pending_write_error_visible_until_edit_succeeds() {
    // SAFETY: use per-monitor coordinates for this fixture only.
    unsafe {
        assert!(!SetThreadDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2).is_null())
    };
    let fixture = Fixture::new();
    let (mut child, settings, path) = open_fixture(
        &fixture,
        json!({
            "version":1,"enabled":true,"source":"custom",
            "custom":{
                "base_url":URL,"model_name":"initial","reasoning_effort":null,
                "protected_api_key":[1,2,3]
            }
        }),
    );
    assert_label(settings, "API Key");
    let previous = fs::read(&path).unwrap();
    let locked = lock(&path);
    edit(settings, "Model name", MODEL);
    assert_label(settings, RETRY);
    click(settings, 362, 277);
    assert_label(settings, REVEAL_ERROR);
    assert_label(settings, RETRY);
    assert_eq!(value(settings, "Model name"), MODEL);
    assert_eq!(fs::read(&path).unwrap(), previous);
    click(settings, 210, 35);
    capture_client(
        settings,
        420,
        392,
        "settings-ai-custom-show-and-save-failed",
    );
    drop(locked);
    edit(settings, "Model name", MODEL);
    wait_custom(&path, "model_name", MODEL);
    wait_for(
        || {
            !main_capture::accessible_name(settings as usize, RETRY).unwrap()
                && !main_capture::accessible_name(settings as usize, REVEAL_ERROR).unwrap()
        },
        "successful edit clears both errors",
    );
    edit(settings, "API Key", KEY);
    wait_for(
        || {
            read_settings(&path)["custom"]["protected_api_key"]
                .as_array()
                .is_some_and(|bytes| bytes.len() > 3)
        },
        "entering a new synthetic key replaces the unreadable value",
    );
    assert_saved_key(settings, KEY);
    exit_from_tray(&mut child);
}

#[test]
#[ignore = "requires an unlocked interactive Windows desktop"]
fn successful_show_after_enablement_retry_clears_only_the_reveal_error() {
    // SAFETY: use per-monitor coordinates for this fixture only.
    unsafe {
        assert!(!SetThreadDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2).is_null())
    };
    let fixture = Fixture::new();
    let (mut child, settings, path) = open_fixture(
        &fixture,
        json!({
            "version":1,"enabled":false,"source":"custom",
            "custom":{
                "base_url":URL,"model_name":MODEL,"reasoning_effort":EFFORT,
                "protected_api_key":super::super::super::dpapi::protect(KEY.as_bytes())
            }
        }),
    );
    let locked = lock(&path);
    click(settings, 105, 76);
    assert_label(settings, RETRY);
    assert_label(settings, "API Key");
    click(settings, 362, 277);
    assert_label(settings, REVEAL_ERROR);
    assert_masked(settings);
    drop(locked);
    click(settings, 280, 76);
    wait_saved(&path, true, "custom");
    click(settings, 362, 277);
    assert_label(settings, "隐藏");
    assert_eq!(value(settings, "API Key"), KEY);
    wait_for(
        || !main_capture::accessible_name(settings as usize, REVEAL_ERROR).unwrap(),
        "successful Show must clear the stale read error",
    );
    click(settings, 362, 277);
    assert_masked(settings);

    main_capture::toggle(settings as usize, SWITCH);
    wait_saved(&path, false, "custom");
    let locked = lock(&path);
    click(settings, 105, 76);
    assert_label(settings, RETRY);
    assert_label(settings, "API Key");
    edit(settings, "Model name", "");
    assert_label(settings, "请输入模型名称。");
    click(settings, 362, 277);
    assert_label(settings, REVEAL_ERROR);
    assert_label(settings, "请输入模型名称。");
    drop(locked);
    click(settings, 280, 76);
    wait_saved(&path, true, "custom");
    click(settings, 362, 277);
    assert_label(settings, "隐藏");
    assert_eq!(value(settings, "API Key"), KEY);
    assert_label(settings, "请输入模型名称。");
    wait_for(
        || !main_capture::accessible_name(settings as usize, REVEAL_ERROR).unwrap(),
        "successful Show must preserve the independent validation error",
    );
    click(settings, 362, 277);
    edit(settings, "Model name", MODEL);

    let locked = lock(&path);
    edit(settings, "Model name", "retry-updated");
    assert_label(settings, RETRY);
    click(settings, 362, 277);
    assert_label(settings, "隐藏");
    assert_eq!(value(settings, "API Key"), KEY);
    assert_label(settings, RETRY);
    drop(locked);
    edit(settings, "Model name", "retry-updated");
    wait_custom(&path, "model_name", "retry-updated");
    assert_label(settings, "显示");
    assert_masked(settings);
    assert!(!main_capture::accessible_name(settings as usize, RETRY).unwrap());
    exit_from_tray(&mut child);
}

fn open_fixture(
    fixture: &Fixture,
    initial: serde_json::Value,
) -> (AppProcess, HWND, std::path::PathBuf) {
    seed_registration(&fixture.path().join("registration.json"), false);
    fs::write(
        fixture.path().join("settings.json"),
        json!({"version":3,"language":"chinese"}).to_string(),
    )
    .unwrap();
    let path = fixture.path().join("core-settings.json");
    fs::write(&path, initial.to_string()).unwrap();
    let child = AppProcess(fixture.command().spawn().unwrap());
    let (_, settings) = open_settings(&child);
    click(settings, 210, 330);
    assert_label(settings, SWITCH);
    (child, settings, path)
}

fn lock(path: &Path) -> fs::File {
    OpenOptions::new()
        .read(true)
        .share_mode(1)
        .open(path)
        .unwrap()
}

fn assert_draft(settings: HWND) {
    assert_eq!(value(settings, "Base URL"), URL);
    assert_eq!(value(settings, "Model name"), MODEL);
    assert_eq!(value(settings, "Reasoning Effort"), EFFORT);
}
