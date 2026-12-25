use std::{fs, os::windows::fs::OpenOptionsExt};

use super::{LaunchAtLogin, Preferences, SettingsStore, StartupError};
use crate::storage::settings::Language;

#[test]
#[ignore = "requires an interactive Windows desktop"]
fn ai_entry_hover_uses_the_approved_fill_and_clears_on_exit() {
    use slint::{ComponentHandle, LogicalPosition, LogicalSize, platform::WindowEvent};
    use std::{io::Write, process::Command};

    const CHILD: &str = "PINGLIDE_AI_ENTRY_HOVER_TEST_CHILD";
    if std::env::var_os(CHILD).is_none() {
        let child = Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "ui::settings::tests::ai_entry_hover_uses_the_approved_fill_and_clears_on_exit",
                "--ignored",
            ])
            .env(CHILD, "1")
            .status()
            .unwrap();
        assert!(
            child.success(),
            "AI entry hover test failed in its child process"
        );
        return;
    }

    crate::startup_tests::select_test_backend().unwrap();
    let settings = crate::ReceiverWindow::new().unwrap();
    settings.set_page(crate::ReceiverPage::Settings);
    settings.set_chinese(true);
    settings.set_startup(true);
    settings.set_popup_duration("30".into());
    let window = settings.window();
    if let Some(scale_factor) = std::env::var("SLINT_SCALE_FACTOR")
        .ok()
        .and_then(|value| value.parse::<f32>().ok())
    {
        window.dispatch_event(WindowEvent::ScaleFactorChanged { scale_factor });
        window.set_size(LogicalSize::new(420., 392.).to_physical(scale_factor));
    }
    settings.show().unwrap();
    let pixel = |frame: &slint::SharedPixelBuffer<slint::Rgba8Pixel>| {
        let point = LogicalPosition::new(25., 330.).to_physical(window.scale_factor());
        let pixel = frame.as_slice()[(point.y as u32 * frame.width() + point.x as u32) as usize];
        [pixel.r, pixel.g, pixel.b]
    };
    assert_eq!(pixel(&window.take_snapshot().unwrap()), [255, 255, 255]);
    window.dispatch_event(WindowEvent::PointerMoved {
        position: LogicalPosition::new(200., 330.),
    });
    let hovered = window.take_snapshot().unwrap();
    assert_eq!(pixel(&hovered), [249, 252, 251]);
    if let Some(directory) = std::env::var_os("PIN_GLIDE_SETTINGS_EVIDENCE") {
        let path = std::path::PathBuf::from(directory).join("settings-ai-entry-hover.ppm");
        let mut file = fs::File::create(path).unwrap();
        write!(file, "P6\n{} {}\n255\n", hovered.width(), hovered.height()).unwrap();
        let rgb: Vec<_> = hovered
            .as_slice()
            .iter()
            .flat_map(|pixel| [pixel.r, pixel.g, pixel.b])
            .collect();
        file.write_all(&rgb).unwrap();
    }
    window.dispatch_event(WindowEvent::PointerExited);
    assert_eq!(pixel(&window.take_snapshot().unwrap()), [255, 255, 255]);
}

#[test]
#[ignore = "requires an interactive Windows desktop"]
fn shortcut_tooltip_shows_the_full_value_and_dismisses_on_pointer_exit() {
    use i_slint_core::{
        accessibility::AccessibleStringProperty, item_tree::ItemRc, window::WindowInner,
    };
    use slint::{
        ComponentHandle, LogicalPosition,
        platform::{WindowEvent, update_timers_and_animations},
    };
    use std::{ops::ControlFlow, time::Duration};

    crate::startup_tests::select_test_backend().unwrap();
    let settings = crate::ReceiverWindow::new().unwrap();
    settings.set_page(crate::ReceiverPage::Settings);
    settings.set_chinese(true);
    let chord = "Ctrl + Alt + Shift + Page Down";
    settings.set_shortcut(chord.into());
    settings.show().unwrap();
    let window = settings.window();
    let root = ItemRc::new_root(WindowInner::from_pub(window).try_component().unwrap());
    let tooltip = || {
        root.visit_descendants(|item| {
            if item
                .accessible_string_property(AccessibleStringProperty::Label)
                .as_deref()
                == Some(chord)
            {
                ControlFlow::Break(item.clone())
            } else {
                ControlFlow::Continue(())
            }
        })
    };
    assert!(tooltip().is_none());
    update_timers_and_animations();
    window.dispatch_event(WindowEvent::PointerMoved {
        position: LogicalPosition::new(228., 210.),
    });
    std::thread::sleep(Duration::from_millis(750));
    update_timers_and_animations();

    assert!(tooltip().is_some());
    window.dispatch_event(WindowEvent::PointerExited);
    assert!(tooltip().is_none());
}

#[test]
#[ignore = "requires an interactive Windows desktop"]
fn settings_keyboard_navigation_skips_the_page_focus_target() {
    use i_slint_core::{
        accessibility::AccessibleStringProperty, item_tree::ParentItemTraversalMode,
        window::WindowInner,
    };
    use slint::{
        ComponentHandle,
        platform::{Key, WindowEvent},
    };

    crate::startup_tests::select_test_backend().unwrap();
    let settings = crate::ReceiverWindow::new().unwrap();
    settings.set_page(crate::ReceiverPage::Settings);
    settings.show().unwrap();
    let window = settings.window();
    settings.invoke_focus_page();
    for (key, label) in [
        (Key::Tab, "Back to Main"),
        (Key::Tab, "Interface language"),
        (Key::Tab, "Launch at login"),
        (Key::Tab, "Copy code shortcut"),
        (Key::Tab, "Change copy code shortcut"),
        (Key::Backtab, "Copy code shortcut"),
        (Key::Backtab, "Launch at login"),
        (Key::Backtab, "Interface language"),
        (Key::Backtab, "Back to Main"),
        (Key::Backtab, "AI code extraction"),
        (Key::Backtab, "Popup duration (seconds)"),
        (Key::Tab, "AI code extraction"),
        (Key::Tab, "Back to Main"),
    ] {
        window.dispatch_event(WindowEvent::KeyPressed { text: key.into() });
        window.dispatch_event(WindowEvent::KeyReleased { text: key.into() });
        let focused = WindowInner::from_pub(window).focus_item.borrow().upgrade();
        let actual = std::iter::successors(focused, |item| {
            item.parent_item(ParentItemTraversalMode::StopAtPopups)
        })
        .find_map(|item| item.accessible_string_property(AccessibleStringProperty::Label));
        assert_eq!(actual.as_deref(), Some(label));
    }
}

#[test]
fn launch_at_login_keeps_the_working_registration_when_settings_cannot_be_saved() {
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("settings.json");
    let name = directory.path().file_name().unwrap().to_str().unwrap();
    let cleanup = RegistryCleanup(LaunchAtLogin::for_test(name));
    let mut preferences = Preferences::load(
        SettingsStore::new(path.clone()),
        Ok(LaunchAtLogin::for_test(name)),
    );
    assert!(preferences.is_startup_enabled().unwrap());
    let locked = fs::OpenOptions::new()
        .read(true)
        .share_mode(1)
        .open(&path)
        .unwrap();
    assert!(matches!(
        preferences.save_startup(false),
        Err(StartupError::Change(false, _))
    ));
    assert!(preferences.is_startup_enabled().unwrap());
    assert!(preferences.save_language(Language::Chinese).is_err());
    assert_eq!(
        preferences.store.read().unwrap().unwrap().language,
        Language::System
    );
    drop(locked);
    fs::write(&path, br#"{"version":4}"#).unwrap();
    assert!(preferences.save_startup(false).is_err());
    assert!(preferences.is_startup_enabled().unwrap());
    assert_eq!(fs::read(&path).unwrap(), br#"{"version":4}"#);
    fs::write(&path, br#"{"version":1}"#).unwrap();
    preferences.save_startup(false).unwrap();
    assert!(!preferences.is_startup_enabled().unwrap());
    preferences.save_language(Language::Chinese).unwrap();
    let restarted = Preferences::load(SettingsStore::new(path), Ok(LaunchAtLogin::for_test(name)));
    assert_eq!(restarted.settings.language, Language::Chinese);
    assert!(!restarted.is_startup_enabled().unwrap());
    cleanup.0.set(true).unwrap();
    assert!(restarted.is_startup_enabled().unwrap());
    assert!(!restarted.settings.launch_at_login);
}

#[test]
fn launch_at_login_respects_the_windows_override_and_recovers_after_it_is_cleared() {
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("settings.json");
    let name = directory.path().file_name().unwrap().to_str().unwrap();
    let startup = RegistryCleanup(LaunchAtLogin::for_test(name));
    startup.0.set(true).unwrap();
    let store = SettingsStore::new(path.clone());
    store.save(&Default::default()).unwrap();
    let committed = fs::read(&path).unwrap();
    let mut preferences = Preferences::load(store, Ok(LaunchAtLogin::for_test(name)));
    startup.0.set_test_approval(false);
    assert!(!startup.0.enabled().unwrap());
    let entry = startup.0.read().unwrap();
    assert!(matches!(
        preferences.save_startup(true),
        Err(StartupError::WindowsOverride)
    ));
    assert_eq!(startup.0.read().unwrap(), entry);
    assert_eq!(fs::read(&path).unwrap(), committed);
    let other_installation: Vec<_> =
        r#""C:\Other Pin Glide\Pin Glide.exe" --startup"#.encode_utf16().chain([0]).collect();
    for prior in [None, Some(other_installation.as_slice())] {
        startup.0.replace(prior).unwrap();
        assert!(matches!(
            preferences.save_startup(true),
            Err(StartupError::WindowsOverride)
        ));
        assert_eq!(startup.0.read().unwrap().as_deref(), prior);
        assert!(!startup.0.enabled().unwrap());
        assert_eq!(fs::read(&path).unwrap(), committed);
    }
    startup.0.set_test_approval(true);
    preferences.save_startup(true).unwrap();
    assert!(startup.0.enabled().unwrap());
}

struct RegistryCleanup(LaunchAtLogin);

impl Drop for RegistryCleanup {
    fn drop(&mut self) {
        self.0.set_test_approval(true);
        let _ = self.0.set(false);
    }
}
