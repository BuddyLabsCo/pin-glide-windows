use std::{fs, sync::Barrier};

use receiver_core::{Core, ModelSource};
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
    let snapshot = restarted.settings().custom.unwrap();
    assert_eq!(snapshot.base_url, "https://api.example.com/v1");
    assert_eq!(snapshot.model_name, "demo-chat");
    assert_eq!(snapshot.reasoning_effort.as_deref(), Some("low"));
    assert!(snapshot.has_saved_key);
    let saved: serde_json::Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
    assert_eq!(saved["custom"], custom);
    assert!(!format!("{snapshot:?}").contains("synthetic-key"));
}

#[test]
fn shutdown_finishes_accepted_saves_and_rejects_new_edits() {
    let directory = tempfile::tempdir().unwrap();
    let storage = platform::storage(&directory);
    let core = Core::start(storage.clone(), false, || {}).unwrap();
    let start = Barrier::new(2);
    let saved = std::thread::scope(|scope| {
        let edit = scope.spawn(|| {
            start.wait();
            core.set_extraction_enabled(true)
        });
        start.wait();
        core.stop();
        edit.join().unwrap().is_ok()
    });
    assert!(core.set_extraction_enabled(true).is_err());
    drop(core);
    let restarted = Core::start(storage, false, || {}).unwrap();
    assert_eq!(restarted.settings().enabled, saved);
}
