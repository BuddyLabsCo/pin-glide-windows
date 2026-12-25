use std::cell::RefCell;

use slint::{ComponentHandle, Weak, winit_030::WinitWindowAccessor};
use windows_sys::Win32::{
    Foundation::{HWND, LPARAM, LRESULT, WPARAM},
    UI::{
        Shell::{DefSubclassProc, RemoveWindowSubclass, SetWindowSubclass},
        WindowsAndMessaging::WM_SIZE,
    },
};

use super::{ReceiverWindow, platform, ui};

struct Observation {
    window: Weak<ReceiverWindow>,
    size: (u32, u32),
    hidden_at_resize: Option<bool>,
}

thread_local! {
    static OBSERVATION: RefCell<Option<Observation>> = const { RefCell::new(None) };
}

pub(super) fn disable_motion(window: &ReceiverWindow, hwnd: HWND) {
    let size = window
        .window()
        .with_winit_window(|native| native.inner_size())
        .unwrap();
    OBSERVATION.replace(Some(Observation {
        window: window.as_weak(),
        size: (size.width, size.height),
        hidden_at_resize: None,
    }));
    // SAFETY: the test owns the live window on this thread and the observer uses thread-local state.
    unsafe { assert_ne!(SetWindowSubclass(hwnd, Some(observe_resize), 0, 0), 0) };
    platform::set_animation_preference_override(Some(false));
    ui::update_motion();
    // SAFETY: remove the observer installed above from the same live window.
    unsafe { assert_ne!(RemoveWindowSubclass(hwnd, Some(observe_resize), 0), 0) };
    assert_eq!(
        OBSERVATION.take().unwrap().hidden_at_resize,
        Some(true),
        "the native client must resize after the outgoing content is hidden"
    );
}

unsafe extern "system" fn observe_resize(
    hwnd: HWND,
    message: u32,
    wparam: WPARAM,
    lparam: LPARAM,
    _: usize,
    _: usize,
) -> LRESULT {
    if message == WM_SIZE {
        let dimensions = lparam as u32;
        let size = (dimensions & 0xffff, dimensions >> 16);
        OBSERVATION.with_borrow_mut(|observation| {
            if let Some(observation) = observation
                && observation.size != size
            {
                observation.size = size;
                let hidden = observation.window.upgrade().is_some_and(|window| {
                    !window.get_show_outgoing() && window.get_content_opacity() == 0.
                });
                observation.hidden_at_resize =
                    Some(observation.hidden_at_resize != Some(false) && hidden);
            }
        });
    }
    // SAFETY: this callback forwards the live window and unmodified message to the subclass chain.
    unsafe { DefSubclassProc(hwnd, message, wparam, lparam) }
}
