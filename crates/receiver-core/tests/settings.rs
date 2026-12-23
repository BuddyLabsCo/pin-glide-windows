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
fn custom_key_is_protected_independently_of_registration_and_only_read_on_request() {
    use std::sync::atomic::{AtomicUsize, Ordering};
    static READS: AtomicUsize = AtomicUsize::new(0);
    let directory = tempfile::tempdir().unwrap();
    let mut storage = platform::storage(&directory);
    storage.unprotect = |bytes| {
        READS.fetch_add(1, Ordering::SeqCst);
        Ok(zeroize::Zeroizing::new(
            bytes.iter().map(|byte| !byte).collect(),
        ))
    };
    let core = Core::start(storage.clone(), false, || {}).unwrap();
    while core.next_event().is_some() {}
    core.set_extraction_enabled(true).unwrap();
    core.set_model_source(ModelSource::Custom).unwrap();
    core.save_custom_model(
        "http://127.0.0.1:80/v1",
        "demo",
        "low",
        Some("synthetic-display-marker"),
    )
    .unwrap();
    core.save_custom_model("http://127.0.0.1/v2", "demo-2", "", None)
        .unwrap();
    assert_eq!(READS.load(Ordering::SeqCst), 0);
    assert!(core.next_event().is_none());
    assert!(core.reveal_custom_key("http://127.0.0.1:81/v2").is_err());
    assert!(core.reveal_custom_key("https://127.0.0.1/v2").is_err());
    assert_eq!(READS.load(Ordering::SeqCst), 0);
    assert_eq!(
        core.reveal_custom_key("http://127.0.0.1/v3")
            .unwrap()
            .as_str(),
        "synthetic-display-marker"
    );
    assert_eq!(READS.load(Ordering::SeqCst), 1);
    core.set_model_source(ModelSource::BuiltIn).unwrap();
    assert!(core.reveal_custom_key("http://127.0.0.1/v2").is_err());
    core.set_model_source(ModelSource::Custom).unwrap();
    core.set_extraction_enabled(false).unwrap();
    assert!(core.reveal_custom_key("http://127.0.0.1/v2").is_err());
    core.set_extraction_enabled(true).unwrap();
    let committed = core.settings();
    let path = directory.path().join("core-settings.json");
    let bytes = fs::read(&path).unwrap();
    drop(core);
    let registration = directory.path().join("registration.json");
    for record in [
        json!({"version":4, "receiver_revoked":true, "active_pairings":{}}),
        json!({"version":4, "receiver_id":"replaced", "active_pairings":{}}),
    ] {
        fs::write(&registration, record.to_string()).unwrap();
        let restarted = Core::start(storage.clone(), false, || {}).unwrap();
        assert_eq!(restarted.settings(), committed);
        assert_eq!(fs::read(&path).unwrap(), bytes);
        assert!(!format!("{:?}", restarted.settings()).contains("synthetic-display-marker"));
    }
    assert_eq!(READS.load(Ordering::SeqCst), 1);
    for entry in fs::read_dir(directory.path()).unwrap() {
        let path = entry.unwrap().path();
        if path.is_file() {
            assert!(
                !fs::read(path)
                    .unwrap()
                    .windows(b"synthetic-display-marker".len())
                    .any(|slice| slice == b"synthetic-display-marker")
            );
        }
    }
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

#[test]
fn complete_custom_edits_commit_and_reuse_keys_only_at_the_saved_origin() {
    let directory = tempfile::tempdir().unwrap();
    let storage = platform::storage(&directory);
    let path = directory.path().join("core-settings.json");
    let core = Core::start(storage.clone(), false, || {}).unwrap();
    core.set_extraction_enabled(true).unwrap();
    core.set_model_source(ModelSource::Custom).unwrap();
    assert!(
        core.save_custom_model("http://example.com", "demo", "", Some("synthetic-key"))
            .is_err()
    );
    assert!(
        core.save_custom_model("https://example.com/v1", "", "", Some("synthetic-key"))
            .is_err()
    );
    assert!(
        core.save_custom_model("https://example.com/v1", "demo", "", Some("  "))
            .is_err()
    );
    assert!(core.settings().custom.is_none());
    core.save_custom_model(
        "https://example.com/v1",
        "demo",
        "low",
        Some("synthetic-key"),
    )
    .unwrap();
    let saved: serde_json::Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
    core.save_custom_model("https://EXAMPLE.com:443/v2", "new-model", "", None)
        .unwrap();
    let changed: serde_json::Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
    assert_eq!(
        changed["custom"]["protected_api_key"],
        saved["custom"]["protected_api_key"]
    );
    assert_eq!(changed["custom"]["reasoning_effort"], json!(null));
    for address in [
        "https://other.example.com/v2",
        "https://example.com:444/v2",
        "http://localhost/v2",
    ] {
        assert!(
            core.save_custom_model(address, "changed", "", None)
                .is_err()
        );
        assert_eq!(
            core.settings().custom.as_ref().unwrap().model_name,
            "new-model"
        );
        assert_eq!(
            serde_json::from_slice::<serde_json::Value>(&fs::read(&path).unwrap()).unwrap(),
            changed
        );
    }
    core.save_custom_model("https://example.com/v3", "restored", "", None)
        .unwrap();
    let committed = core.settings();
    let bytes = fs::read(&path).unwrap();
    fs::remove_file(&path).unwrap();
    fs::create_dir(&path).unwrap();
    assert!(
        core.save_custom_model("https://example.com/v4", "failed", "", None)
            .is_err()
    );
    assert_eq!(core.settings(), committed);
    fs::remove_dir(&path).unwrap();
    fs::write(&path, bytes).unwrap();
    core.save_custom_model(
        "https://other.example.com/v1",
        "replacement",
        "",
        Some("synthetic-new-key"),
    )
    .unwrap();
    let committed = core.settings();
    assert!(!format!("{committed:?}").contains("synthetic"));
    assert!(!fs::read_to_string(&path).unwrap().contains("synthetic"));
    drop(core);
    let restarted = Core::start(storage, false, || {}).unwrap();
    assert_eq!(restarted.settings(), committed);
}
