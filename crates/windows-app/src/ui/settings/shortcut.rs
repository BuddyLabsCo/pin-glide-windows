use std::{cell::Cell, io};

use slint::{
    ComponentHandle,
    winit_030::{
        EventResult, WinitWindowAccessor,
        winit::{
            event::WindowEvent,
            raw_window_handle::{HasWindowHandle, RawWindowHandle},
        },
    },
};

use crate::{
    ReceiverWindow,
    platform::{
        self,
        shortcut::{self, CaptureUpdate, ShortcutError},
    },
    storage::settings::Shortcut,
};

use super::{super::HOST, PREFERENCES};

thread_local! {
    static ERROR: Cell<Option<ShortcutError>> = const { Cell::new(None) };
    static RESTORE_CONFLICT: Cell<bool> = const { Cell::new(false) };
}

pub(crate) fn restore_shortcut() {
    let saved = PREFERENCES.with_borrow(|preferences| preferences.as_ref()?.settings.shortcut);
    let error = platform::replace_shortcut(saved, || Ok(())).err();
    let conflict = matches!(error, Some(ShortcutError::Conflict));
    RESTORE_CONFLICT.set(conflict);
    ERROR.set(error.filter(|_| !conflict));
}

pub(super) fn connect(window: &ReceiverWindow) {
    let weak = window.as_weak();
    window.on_change_shortcut(move || {
        if let Some(window) = weak.upgrade() {
            let result = start(&window);
            window.set_capturing_shortcut(result.is_ok());
            ERROR.set(result.err());
            render(&window);
        }
    });
    let weak = window.as_weak();
    window.on_clear_shortcut(move || {
        if let Some(window) = weak.upgrade() {
            cancel(&window);
            save(&window, None);
        }
    });
    let weak = window.as_weak();
    window.window().on_winit_window_event(move |_, event| {
        if matches!(event, WindowEvent::Focused(false))
            && let Some(window) = weak.upgrade()
            && window.get_capturing_shortcut()
        {
            cancel(&window);
        }
        EventResult::Propagate
    });
    render(window);
}

fn start(window: &ReceiverWindow) -> Result<(), ShortcutError> {
    let result = window.window().with_winit_window(|native| {
        let handle = native
            .window_handle()
            .map_err(|_| ShortcutError::Register)?;
        let RawWindowHandle::Win32(handle) = handle.as_raw() else {
            return Err(ShortcutError::Register);
        };
        platform::capture_shortcut(handle.hwnd.get() as _)
    });
    result.unwrap_or(Err(ShortcutError::Register))
}

pub(super) fn cancel(window: &ReceiverWindow) {
    if window.get_capturing_shortcut() {
        shortcut::cancel_capture();
        window.set_capturing_shortcut(false);
        render(window);
    }
}

pub(crate) fn update_shortcut_capture() {
    HOST.with_borrow(|window| {
        let Some(window) = window
            .as_ref()
            .filter(|window| window.get_capturing_shortcut())
        else {
            return;
        };
        let result = match shortcut::capture_update() {
            Some(CaptureUpdate::Draft | CaptureUpdate::Confirm(_)) => return render(window),
            Some(CaptureUpdate::Submit(chord)) => match shortcut::confirm_if_common(chord) {
                Ok(true) => return render(window),
                Ok(false) => Ok(Some(chord)),
                Err(error) => Err(error),
            },
            Some(CaptureUpdate::Finish(result)) => result,
            None => return,
        };
        shortcut::cancel_capture();
        window.set_capturing_shortcut(false);
        match result {
            Ok(Some(chord)) => save(window, Some(chord)),
            Ok(None) => render(window),
            Err(error) => {
                ERROR.set(Some(error));
                render(window);
            }
        }
    });
}

fn save(window: &ReceiverWindow, chord: Option<Shortcut>) {
    let result = platform::replace_shortcut(chord, || {
        PREFERENCES.with_borrow_mut(|preferences| {
            let state = preferences.as_mut().ok_or(io::ErrorKind::NotFound)?;
            if state.settings.shortcut != chord {
                let mut next = state.settings.clone();
                next.shortcut = chord;
                state.store.save(&next)?;
                state.settings = next;
            }
            Ok(())
        })
    });
    if result.is_ok() {
        RESTORE_CONFLICT.set(false);
    }
    ERROR.set(result.err());
    render(window);
}

pub(super) fn render(window: &ReceiverWindow) {
    let effective = shortcut::effective();
    let pending = match shortcut::capture_update() {
        Some(CaptureUpdate::Confirm(chord)) => Some(chord),
        _ => None,
    };
    let displayed = if let Some(chord) = pending {
        chord.label()
    } else if window.get_capturing_shortcut() {
        let (keys, ready) = shortcut::capture_draft().unwrap_or_default();
        match (keys.is_empty(), ready, window.get_chinese()) {
            (true, _, true) => "请依次输入单个按键，按Enter提交，按Esc取消。".into(),
            (true, _, false) => "Press one key at a time. Enter to submit, Esc to cancel.".into(),
            (false, true, true) => format!("{keys}，按Enter提交，按Esc取消。"),
            (false, true, false) => format!("{keys}. Enter to submit, Esc to cancel."),
            (false, false, true) => format!("{keys}，请继续输入"),
            (false, false, false) => format!("{keys}. Enter another key."),
        }
    } else {
        effective.map_or_else(String::new, Shortcut::label)
    };
    window.set_shortcut(displayed.into());
    window.set_can_clear_shortcut(
        effective.is_some()
            || PREFERENCES.with_borrow(|preferences| {
                preferences
                    .as_ref()
                    .is_some_and(|state| state.settings.shortcut.is_some())
            }),
    );
    window.set_shortcut_error(
        match (ERROR.get(), window.get_chinese()) {
            (_, true) if pending.is_some() => "这是 Windows 常用快捷键，按 Enter 确定。",
            (_, false) if pending.is_some() => {
                "This is a common Windows shortcut. Press Enter to confirm."
            }
            (Some(ShortcutError::Invalid), true) => "请输入完整且受支持的快捷键组合。",
            (Some(ShortcutError::Invalid), false) => "Enter a complete, supported shortcut.",
            (Some(ShortcutError::MultipleKeys), true) => {
                "全局快捷键只能包含一个普通键。请重新录入。"
            }
            (Some(ShortcutError::MultipleKeys), false) => {
                "A global shortcut can contain only one non-modifier key. Try another combination."
            }
            (Some(ShortcutError::Conflict), true) if effective.is_some() => {
                "此快捷键已被占用，原有快捷键保持不变。"
            }
            (Some(ShortcutError::Conflict), false) if effective.is_some() => {
                "This shortcut is already in use. The previous shortcut is unchanged."
            }
            (Some(ShortcutError::Conflict), true) => "此快捷键已被占用。",
            (Some(ShortcutError::Conflict), false) => "This shortcut is already in use.",
            (Some(ShortcutError::Register), true) => "无法在 Windows 中注册快捷键，请重试。",
            (Some(ShortcutError::Register), false) => {
                "Could not register the shortcut with Windows. Try again."
            }
            (Some(ShortcutError::Save), true) => "无法保存快捷键，请重试。",
            (Some(ShortcutError::Save), false) => "Could not save the shortcut. Try again.",
            (None, chinese) if RESTORE_CONFLICT.get() && !window.get_capturing_shortcut() => {
                if chinese {
                    "已保存的快捷键被占用，当前没有生效的快捷键。"
                } else {
                    "The saved shortcut is already in use. No shortcut is active."
                }
            }
            (None, _) => "",
        }
        .into(),
    );
}
