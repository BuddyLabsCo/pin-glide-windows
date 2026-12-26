use super::{Language, PopupDuration, Settings, SettingsStore};
use std::{fs, io};

#[test]
fn settings_read_defaults_and_migrate_supported_partial_files_on_save() {
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("settings.json");
    let store = SettingsStore::new(path.clone());
    assert!(store.read().unwrap().is_none());
    fs::write(&path, r#"{"version":1}"#).unwrap();

    let mut settings = store.read().unwrap().unwrap();
    assert_eq!(settings.language, Language::System);
    assert!(settings.launch_at_login);
    assert_eq!(settings.popup_duration_seconds.seconds(), Some(30));
    settings.language = Language::Chinese;
    settings.launch_at_login = false;
    settings.popup_duration_seconds = PopupDuration::parse("4294967296").unwrap();
    store.save(&settings).unwrap();

    let saved: serde_json::Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
    assert_eq!(saved["version"], 3);
    let reopened = SettingsStore::new(path).read().unwrap().unwrap();
    assert_eq!(reopened, settings);
}

#[test]
fn migrates_version_two_without_changing_existing_preferences() {
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("settings.json");
    let store = SettingsStore::new(path.clone());
    let original = br#"{"version":2,"language":"english","launch_at_login":false,"popup_duration_seconds":75}"#;
    fs::write(&path, original).unwrap();
    let settings = store.read().unwrap().unwrap();
    assert_eq!(settings.language, Language::English);
    assert!(!settings.launch_at_login);
    assert_eq!(settings.popup_duration_seconds.seconds(), Some(75));
    assert!(settings.shortcut.is_none());
    assert_eq!(fs::read(&path).unwrap(), original);
    store.save(&settings).unwrap();
    let saved: serde_json::Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
    assert_eq!(saved["version"], 3);
    assert_eq!(store.read().unwrap(), Some(settings));
}

#[test]
fn arbitrarily_large_popup_durations_round_trip_without_rounding() {
    let directory = tempfile::tempdir().unwrap();
    let store = SettingsStore::new(directory.path().join("settings.json"));
    let digits = "1844674407370955161600000000001";
    let settings = super::Settings {
        popup_duration_seconds: PopupDuration::parse(digits).unwrap(),
        ..Default::default()
    };
    store.save(&settings).unwrap();
    let duration = store.read().unwrap().unwrap().popup_duration_seconds;
    assert_eq!(duration.to_string(), digits);
    assert_eq!(duration.seconds(), None);
}

#[test]
fn invalid_or_future_settings_survive_every_save_attempt() {
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("settings.json");
    let store = SettingsStore::new(path.clone());
    for bytes in [
        b"broken JSON".as_slice(),
        br#"{"version":4,"language":"english"}"#,
        br#"{"version":1,"language":"unknown"}"#,
        br#"{"version":1,"popup_duration_seconds":45}"#,
        br#"{"version":1,"popup_duration_seconds":null}"#,
        br#"{"version":2,"popup_duration_seconds":0}"#,
        br#"{"version":2,"popup_duration_seconds":{"$serde_json::private::Number":"45"}}"#,
        br#"{"version":2,"popup_duration_seconds":"45"}"#,
        br#"{"version":2,"popup_duration_seconds":45.0}"#,
        br#"{"version":2,"popup_duration_seconds":45e0}"#,
        br#"{"version":2,"shortcut":{"modifiers":3,"key":86}}"#,
        br#"{"version":2,"shortcut":null}"#,
    ] {
        fs::write(&path, bytes).unwrap();
        assert_eq!(store.read().unwrap_err().kind(), io::ErrorKind::InvalidData);
        assert!(store.save(&Default::default()).is_err());
        assert_eq!(fs::read(&path).unwrap(), bytes);
    }
}

#[test]
fn settings_keep_the_previous_commit_when_replacement_is_denied() {
    use std::os::windows::fs::OpenOptionsExt;

    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("settings.json");
    let store = SettingsStore::new(path.clone());
    store.save(&Default::default()).unwrap();
    let previous = store.read().unwrap().unwrap();
    let locked = fs::OpenOptions::new()
        .read(true)
        .share_mode(1)
        .open(path)
        .unwrap();
    let mut next = previous.clone();
    next.language = Language::English;
    assert!(store.save(&next).is_err());
    assert_eq!(store.read().unwrap(), Some(previous));
    drop(locked);
    store.save(&next).unwrap();
    assert_eq!(store.read().unwrap(), Some(next));
}
#[test]
fn popup_display_defaults_for_new_and_upgraded_settings_and_survives_reload() {
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("settings.json");
    let store = SettingsStore::new(path.clone());
    assert_eq!(Settings::default().popup_display, 1);
    for version in 1..=3 {
        fs::write(&path, format!(r#"{{"version":{version}}}"#)).unwrap();
        assert_eq!(store.read().unwrap().unwrap().popup_display, 1);
    }
    let mut settings = store.read().unwrap().unwrap();
    settings.popup_display = 3;
    store.save(&settings).unwrap();
    assert_eq!(
        SettingsStore::new(path)
            .read()
            .unwrap()
            .unwrap()
            .popup_display,
        3
    );
}
