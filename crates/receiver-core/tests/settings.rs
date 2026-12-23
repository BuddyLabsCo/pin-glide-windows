use std::fs;

use receiver_core::{Core, CustomModel, ModelSource, SettingsSnapshot};
use serde_json::json;

#[path = "support/storage.rs"]
mod platform;

#[test]
fn consent_defaults_off_and_restores_the_last_source_after_restart() {
    let directory = tempfile::tempdir().unwrap();
    let storage = platform::storage(&directory);
    let core = Core::start(storage.clone(), false, || {}).unwrap();
    let settings = core.settings();
    assert!(!settings.enabled);
    assert_eq!(settings.source, ModelSource::BuiltIn);
    core.set_extraction_enabled(true).unwrap();
    core.set_model_source(ModelSource::Custom).unwrap();
    let mut canceled = core.extraction_cancellations();
    core.set_extraction_enabled(false).unwrap();
    assert!(canceled.has_changed().unwrap());
    canceled.borrow_and_update();
    core.stop();
    assert!(core.set_extraction_enabled(true).is_err());
    drop(core);

    let restarted = Core::start(storage, false, || {}).unwrap();
    assert!(!restarted.settings().enabled);
    assert_eq!(restarted.settings().source, ModelSource::Custom);
    restarted.set_extraction_enabled(true).unwrap();
    assert_eq!(restarted.settings().source, ModelSource::Custom);
    assert!(restarted.settings().custom.is_none());
}

#[test]
fn failed_consent_and_source_writes_preserve_committed_settings() {
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("core-settings.json");
    let storage = platform::storage(&directory);
    let core = Core::start(storage.clone(), false, || {}).unwrap();
    core.set_extraction_enabled(true).unwrap();
    let committed = fs::read(&path).unwrap();
    fs::remove_file(&path).unwrap();
    fs::create_dir(&path).unwrap();
    let canceled = core.extraction_cancellations();
    assert!(core.set_extraction_enabled(false).is_err());
    assert!(canceled.has_changed().unwrap());
    assert!(core.settings().enabled);
    assert!(core.set_model_source(ModelSource::Custom).is_err());
    assert_eq!(core.settings().source, ModelSource::BuiltIn);
    fs::remove_dir(&path).unwrap();
    fs::write(&path, committed).unwrap();
    core.set_model_source(ModelSource::Custom).unwrap();
    core.set_extraction_enabled(false).unwrap();
    drop(core);
    let restarted = Core::start(storage, false, || {}).unwrap();
    assert!(!restarted.settings().enabled);
    assert_eq!(restarted.settings().source, ModelSource::Custom);
}

#[test]
fn unsupported_settings_fail_closed_and_remain_intact() {
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("core-settings.json");
    let bytes = json!({"version": 2, "enabled": true, "source": "built_in"}).to_string();
    fs::write(&path, &bytes).unwrap();
    let core = Core::start(platform::storage(&directory), false, || {}).unwrap();
    assert!(!core.settings().enabled);
    assert!(core.set_extraction_enabled(true).is_err());
    let canceled = core.extraction_cancellations();
    assert!(core.set_extraction_enabled(false).is_err());
    assert!(canceled.has_changed().unwrap());
    assert_eq!(fs::read_to_string(path).unwrap(), bytes);
}

#[test]
fn source_changes_preserve_saved_custom_values_without_exposing_the_key() {
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("core-settings.json");
    let storage = platform::storage(&directory);
    let custom = json!({
        "base_url": "https://api.example.com/v1",
        "model_name": "demo-chat",
        "reasoning_effort": "low",
        "protected_api_key": (storage.protect)(b"synthetic-key").unwrap()
    });
    fs::write(
        &path,
        json!({"version":1,"enabled":true,"source":"custom","custom":custom}).to_string(),
    )
    .unwrap();
    let core = Core::start(storage.clone(), true, || {}).unwrap();
    core.set_model_source(ModelSource::BuiltIn).unwrap();
    core.set_extraction_enabled(false).unwrap();
    core.stop();
    drop(core);
    let restarted = Core::start(storage, true, || {}).unwrap();
    restarted.set_extraction_enabled(true).unwrap();
    restarted.set_model_source(ModelSource::Custom).unwrap();
    let SettingsSnapshot {
        enabled,
        source,
        custom: snapshot,
    } = restarted.settings();
    assert!(enabled);
    assert_eq!(source, ModelSource::Custom);
    let model = snapshot.unwrap();
    assert!(model.is_configured());
    let CustomModel {
        base_url,
        model_name,
        reasoning_effort,
        has_saved_key,
    } = model;
    assert_eq!(base_url, "https://api.example.com/v1");
    assert_eq!(model_name, "demo-chat");
    assert_eq!(reasoning_effort.as_deref(), Some("low"));
    assert!(has_saved_key);
    let saved: serde_json::Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
    assert_eq!(saved["custom"], custom);
}

#[test]
fn loaded_custom_readiness_requires_all_required_values() {
    let directory = tempfile::tempdir().unwrap();
    let storage = platform::storage(&directory);
    let path = directory.path().join("core-settings.json");
    let key = (storage.protect)(b"synthetic-key").unwrap();
    for (url, model, has_key, configured) in [
        ("https://api.example.com/v1", "", true, false),
        ("https://api.example.com/v1", "   ", true, false),
        ("https://api.example.com/v1", "model", false, false),
        ("https:api.example.com", "model", true, false),
        ("http://api.example.com/v1", "model", true, false),
        ("http://127.0.0.2:1234/v1", "model", true, true),
        ("http://[::1]:1234/v1", "model", true, true),
        ("http://localhost:1234/v1", "model", true, true),
        ("https://api.example.com/v1", "model", true, true),
    ] {
        let custom = json!({
            "base_url": url,
            "model_name": model,
            "reasoning_effort": "low",
            "protected_api_key": if has_key { key.clone() } else { Vec::new() }
        });
        let bytes =
            json!({"version":1,"enabled":true,"source":"custom","custom":custom}).to_string();
        fs::write(&path, &bytes).unwrap();
        let core = Core::start(storage.clone(), false, || {}).unwrap();
        let custom = core.settings().custom.unwrap();
        assert_eq!(
            custom.is_configured(),
            configured,
            "{url} {model:?} {has_key}"
        );
        assert_eq!(custom.has_saved_key, has_key);
        assert_eq!(custom.model_name, model);
        assert_eq!(custom.base_url, url);
        assert_eq!(fs::read_to_string(&path).unwrap(), bytes);
    }
}
