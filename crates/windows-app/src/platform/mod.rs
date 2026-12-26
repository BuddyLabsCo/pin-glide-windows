mod clipboard;
pub(crate) mod displays;
mod instance;
pub(crate) mod launch_at_login;
mod popup;
mod session;
mod shell_metadata;
pub(crate) mod shortcut;
mod tray;
pub(crate) mod window_geometry;

pub(crate) use clipboard::write_unicode_clipboard;
#[cfg(test)]
pub(crate) use clipboard::{CAPTURED_WRITES, copy_latest_otp};
pub(crate) use clipboard::{ClipboardError, read_unicode_clipboard};
pub use instance::{ActivationListener, Instance};
#[cfg(test)]
pub(crate) use popup::SESSION_QUERY_OVERRIDE;
pub(crate) use popup::{
    fade_popup, new_popup, order_popup, popup_attributes, position_popup, prepare_popup,
    prepare_popup_exit, round_popup,
};
pub(crate) use session::{popup_epoch, synchronize_session, unlocked_epoch};
pub(crate) use shell_metadata::configure_taskbar;
pub use tray::Tray;
pub(crate) use tray::{capture_shortcut, replace_shortcut, wake_fallback, without_ui};
pub(crate) use tray::{delivery_status, refresh_tooltip, set_delivery_status};
pub(crate) use window_geometry::window_bounds;

use std::{cell::Cell, io};

use crate::storage::settings::Language;
use slint::{
    Window,
    winit_030::{WinitWindowAccessor, winit::window::WindowButtons},
};
use windows_sys::Win32::Globalization::GetUserDefaultUILanguage;
use windows_sys::Win32::UI::HiDpi::{
    DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2, SetProcessDpiAwarenessContext,
};
use windows_sys::Win32::UI::WindowsAndMessaging::{
    SPI_GETCLIENTAREAANIMATION, SystemParametersInfoW,
};

thread_local! {
    static ANIMATION_PREFERENCE_OVERRIDE: Cell<Option<bool>> = const { Cell::new(None) };
    static LANGUAGE: Cell<Language> = const { Cell::new(Language::System) };
    #[cfg(test)]
    pub(crate) static NATIVE_WORK_AREA_READS: Cell<usize> = const { Cell::new(0) };
}

pub fn set_animation_preference_override(enabled: Option<bool>) {
    ANIMATION_PREFERENCE_OVERRIDE.set(enabled);
}

pub fn enable_per_monitor_dpi() -> io::Result<()> {
    // SAFETY: called before either Win32 or Slint creates a window.
    if unsafe { SetProcessDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2) } == 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

pub fn animations_enabled() -> bool {
    if let Some(enabled) = ANIMATION_PREFERENCE_OVERRIDE.get() {
        return enabled;
    }
    let mut enabled = 0i32;
    // SAFETY: SPI_GETCLIENTAREAANIMATION writes a BOOL to the supplied pointer.
    let result = unsafe {
        SystemParametersInfoW(SPI_GETCLIENTAREAANIMATION, 0, (&raw mut enabled).cast(), 0)
    };
    result != 0 && enabled != 0
}

pub fn chinese() -> bool {
    match LANGUAGE.get() {
        Language::Chinese => true,
        Language::English => false,
        Language::System => {
            // SAFETY: this query requires no input and has no side effects.
            unsafe { GetUserDefaultUILanguage() & 0x03ff == 0x04 }
        }
    }
}

pub(crate) fn set_language(language: Language) {
    LANGUAGE.set(language);
}

pub fn wide(value: &str) -> Vec<u16> {
    value.encode_utf16().chain([0]).collect()
}

pub(crate) fn configure_host_chrome(window: &Window, minimize: bool) {
    window.with_winit_window(|native| {
        let mut buttons = WindowButtons::CLOSE;
        buttons.set(WindowButtons::MINIMIZE, minimize);
        if native.enabled_buttons() != buttons {
            native.set_enabled_buttons(buttons);
        }
    });
}

fn win32_result(result: i32) -> io::Result<()> {
    if result == 0 {
        Err(io::Error::last_os_error())
    } else {
        Ok(())
    }
}
