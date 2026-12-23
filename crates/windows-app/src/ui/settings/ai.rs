use receiver_core::{ModelSource, SettingsSnapshot};
use slint::ComponentHandle;

use crate::{SettingsWindow, application::current_core};

pub(super) fn connect(window: &SettingsWindow) {
    let weak = window.as_weak();
    window.on_open_ai(move || {
        if let Some(window) = weak.upgrade() {
            super::shortcut::cancel(&window);
            window.invoke_focus_page();
            render(&window);
            window.set_ai_page(true);
        }
    });
    let weak = window.as_weak();
    window.on_toggle_ai(move |enabled| {
        if let Some(window) = weak.upgrade() {
            window.set_ai_enabled(enabled);
            let saved =
                current_core().is_some_and(|core| core.set_extraction_enabled(enabled).is_ok());
            window.set_ai_switch_failed(!saved);
            render(&window);
        }
    });
    let weak = window.as_weak();
    window.on_choose_ai_source(move |custom| {
        if let Some(window) = weak.upgrade() {
            window.set_ai_custom(custom);
            let source = if custom {
                ModelSource::Custom
            } else {
                ModelSource::BuiltIn
            };
            let saved = current_core().is_some_and(|core| core.set_model_source(source).is_ok());
            window.set_ai_source_failed(!saved);
            render(&window);
        }
    });
    render(window);
}

pub(super) fn render(window: &SettingsWindow) {
    let SettingsSnapshot {
        enabled,
        source,
        custom,
    } = current_core()
        .map(|core| core.settings())
        .unwrap_or_default();
    let is_custom = source == ModelSource::Custom;
    window.set_ai_committed_enabled(enabled);
    window.set_ai_committed_custom(is_custom);
    if !window.get_ai_switch_failed() {
        window.set_ai_enabled(enabled);
    }
    if !window.get_ai_source_failed() {
        window.set_ai_custom(is_custom);
    }
    window.set_ai_configured(
        custom
            .as_ref()
            .is_some_and(receiver_core::CustomModel::is_configured),
    );
    window.set_ai_saved_key(custom.as_ref().is_some_and(|model| model.has_saved_key));
    window.set_ai_base_url(
        custom
            .as_ref()
            .map(|model| model.base_url.as_str())
            .unwrap_or_default()
            .into(),
    );
    window.set_ai_model_name(
        custom
            .as_ref()
            .map(|model| model.model_name.as_str())
            .unwrap_or_default()
            .into(),
    );
    window.set_ai_effort(
        custom
            .as_ref()
            .and_then(|model| model.reasoning_effort.as_deref())
            .unwrap_or_default()
            .into(),
    );
}
