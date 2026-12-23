use std::{cell::RefCell, rc::Rc};

use receiver_core::{CustomModel, ModelSource, SettingsSnapshot};
use slint::ComponentHandle;

use crate::{SettingsWindow, application::current_core};

#[derive(Default)]
struct Draft {
    address: String,
    touched: [bool; 3],
}

pub(super) fn connect(window: &SettingsWindow) {
    let draft = Rc::new(RefCell::new(Draft::default()));
    let weak = window.as_weak();
    window.on_open_ai(move || {
        if let Some(window) = weak.upgrade() {
            super::shortcut::cancel(&window);
            window.invoke_focus_page();
            window.invoke_leave_ai();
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
            window.invoke_leave_ai();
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
            window.invoke_leave_ai();
        }
    });
    let weak = window.as_weak();
    let reset_draft = draft.clone();
    window.on_leave_ai(move || {
        if let Some(window) = weak.upgrade() {
            reset(&window, &mut reset_draft.borrow_mut());
        }
    });
    let weak = window.as_weak();
    window.on_edit_ai_custom(move |field| {
        if let Some(window) = weak.upgrade() {
            edit(&window, &mut draft.borrow_mut(), field);
        }
    });
    let weak = window.as_weak();
    window.on_reveal_ai_key(move || {
        if let Some(window) = weak.upgrade() {
            reveal(&window);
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
}

fn reset(window: &SettingsWindow, draft: &mut Draft) {
    render(window);
    let custom = current_core().and_then(|core| core.settings().custom);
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
    *draft = Draft {
        address: window.get_ai_base_url().to_string(),
        ..Draft::default()
    };
    window.set_ai_saved_key(
        custom
            .as_ref()
            .is_some_and(|model| model.can_reuse_key(&draft.address)),
    );
    window.set_ai_api_key("".into());
    window.set_ai_key_revealed(false);
    window.set_ai_key_focused(false);
    window.set_ai_url_invalid(false);
    window.set_ai_model_invalid(false);
    window.set_ai_key_invalid(false);
    feedback(
        window,
        if window.get_ai_configured() {
            ""
        } else {
            "missing"
        },
    );
}

fn feedback(window: &SettingsWindow, kind: &str) {
    let chinese = window.get_chinese();
    let message = match (kind, chinese) {
        ("missing", true) => "请填写兼容 OpenAI 的接口信息。",
        ("missing", false) => "Enter OpenAI-compatible API details.",
        ("url", true) => "请用 HTTPS 地址，本机回环地址可用 HTTP。",
        ("url", false) => "Use HTTPS. HTTP is allowed for loopback addresses.",
        ("model", true) => "请输入模型名称。",
        ("model", false) => "Enter a model name.",
        ("key", true) => "请输入 API Key。",
        ("key", false) => "Enter an API Key.",
        ("reveal", true) => "无法读取密钥，请重新输入。",
        ("reveal", false) => "Could not read the key. Enter it again.",
        _ => "",
    };
    window.set_ai_feedback(message.into());
    window.set_ai_feedback_error(kind != "missing" && !kind.is_empty());
    window.set_ai_save_failed(kind == "save");
}

fn edit(window: &SettingsWindow, draft: &mut Draft, field: i32) {
    let Some(core) = current_core() else {
        feedback(window, "save");
        return;
    };
    let saved = core.settings().custom;
    let base_url = window.get_ai_base_url();
    let model = window.get_ai_model_name();
    let effort = window.get_ai_effort();
    if let Some(touched) = draft.touched.get_mut(field as usize) {
        *touched = true;
    }
    if field == 0 {
        if !CustomModel::same_origin(&draft.address, &base_url)
            && (CustomModel::valid_base_url(&draft.address) || saved.is_some())
        {
            window.set_ai_api_key("".into());
            window.set_ai_key_revealed(false);
            window.set_ai_saved_key(
                saved
                    .as_ref()
                    .is_some_and(|model| model.can_reuse_key(&base_url)),
            );
        }
        draft.address = base_url.to_string();
    }
    if field == 2 {
        window.set_ai_saved_key(false);
    }

    let key = window.get_ai_api_key();
    let reuse = window.get_ai_saved_key();
    let valid = [
        CustomModel::valid_base_url(&base_url),
        !model.trim().is_empty(),
        reuse || !key.trim().is_empty(),
    ];
    let invalid: [bool; 3] =
        std::array::from_fn(|index| !valid[index] && (saved.is_some() || draft.touched[index]));
    window.set_ai_url_invalid(invalid[0]);
    window.set_ai_model_invalid(invalid[1]);
    window.set_ai_key_invalid(invalid[2]);
    if let Some(index) = invalid.iter().position(|invalid| *invalid) {
        feedback(window, ["url", "model", "key"][index]);
        return;
    }
    if !valid.iter().all(|valid| *valid) {
        feedback(window, "missing");
        return;
    }

    let unchanged = reuse
        && saved.as_ref().is_some_and(|saved| {
            saved.base_url == base_url.trim()
                && saved.model_name == model.trim()
                && saved.reasoning_effort.as_deref().unwrap_or_default()
                    == if effort.trim().is_empty() {
                        ""
                    } else {
                        effort.as_str()
                    }
        });
    if unchanged {
        feedback(window, "");
        return;
    }
    if core
        .save_custom_model(&base_url, &model, &effort, (!reuse).then_some(key.as_str()))
        .is_err()
    {
        feedback(window, "save");
        return;
    }
    // Retain actively typed text so rapid consecutive key edits append normally.
    if !window.get_ai_key_focused() || (reuse && window.get_ai_key_revealed()) {
        window.set_ai_api_key("".into());
    }
    window.set_ai_saved_key(true);
    window.set_ai_key_revealed(false);
    feedback(window, "");
    render(window);
}

fn reveal(window: &SettingsWindow) {
    if window.get_ai_key_revealed() {
        window.set_ai_key_revealed(false);
        if window.get_ai_saved_key() {
            window.set_ai_api_key("".into());
        }
        return;
    }
    if window.get_ai_saved_key() && window.get_ai_api_key().is_empty() {
        let Some(key) =
            current_core().and_then(|core| core.reveal_custom_key(&window.get_ai_base_url()).ok())
        else {
            feedback(window, "reveal");
            return;
        };
        window.set_ai_api_key(key.as_str().into());
    }
    window.set_ai_key_revealed(true);
}
