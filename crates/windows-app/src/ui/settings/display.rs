use std::{cell::RefCell, io};

use i_slint_core::window::WindowInner;
use slint::ComponentHandle;

use crate::{
    ReceiverWindow,
    platform::displays::{self, Display, DisplayNumber},
};

use super::{PREFERENCES, Preferences};

#[cfg(all(test, debug_assertions))]
mod tests;

struct Identification {
    layout: Vec<Display>,
    _numbers: Vec<DisplayNumber>,
}

thread_local! {
    static IDENTIFICATION: RefCell<Option<Identification>> = const { RefCell::new(None) };
}

pub(in crate::ui) fn saved_number() -> i32 {
    PREFERENCES
        .with_borrow(|state| state.as_ref().map(|state| state.settings.popup_display))
        .unwrap_or(1)
}

impl Preferences {
    fn save_popup_display(&mut self, number: i32) -> io::Result<()> {
        if self.settings.popup_display != number {
            let mut next = self.settings.clone();
            next.popup_display = number;
            self.save(next)?;
        }
        Ok(())
    }
}

pub(super) fn connect(window: &ReceiverWindow) {
    window.set_popup_display(saved_number());
    refresh(window, false);
    let weak = window.as_weak();
    window.on_begin_popup_display(move || {
        let Some(window) = weak.upgrade() else {
            return false;
        };
        super::shortcut::cancel(&window);
        let result = identify(&window)
            .inspect_err(|error| eprintln!("Could not identify active displays: {error}"));
        let opened = result.is_ok();
        window.set_popup_display_open_failed(!opened);
        IDENTIFICATION.replace(result.ok());
        opened
    });
    window.on_end_popup_display(|| {
        IDENTIFICATION.take();
    });
    let weak = window.as_weak();
    window.on_choose_popup_display(move |number| {
        let Some(window) = weak.upgrade() else { return };
        let opened = IDENTIFICATION.take();
        let current = displays::active();
        if !matches!((opened, current), (Some(opened), Ok(current))
            if opened.layout == current && (1..=current.len() as i32).contains(&number))
        {
            refresh(&window, false);
            return;
        }
        let saved = PREFERENCES.with_borrow_mut(|state| {
            state
                .as_mut()
                .is_some_and(|state| state.save_popup_display(number).is_ok())
        });
        window.set_popup_display(saved_number());
        window.set_popup_display_save_failed(!saved);
    });
}

fn identify(window: &ReceiverWindow) -> io::Result<Identification> {
    let layout = displays::active()?;
    window.set_popup_display_count(layout.len() as i32);
    let numbers = layout
        .iter()
        .enumerate()
        .map(|(index, display)| DisplayNumber::show(*display, index + 1))
        .collect::<io::Result<_>>()?;
    Ok(Identification {
        layout,
        _numbers: numbers,
    })
}

pub(in crate::ui) fn refresh(window: &ReceiverWindow, display_changed: bool) {
    let Ok(layout) = displays::active() else {
        close(window);
        return;
    };
    if display_changed
        || IDENTIFICATION.with_borrow(|opened| {
            opened
                .as_ref()
                .is_some_and(|opened| opened.layout != layout)
        })
    {
        close(window);
    }
    window.set_popup_display_count(layout.len() as i32);
}

pub(super) fn close(window: &ReceiverWindow) {
    if IDENTIFICATION.take().is_some() {
        WindowInner::from_pub(window.window()).close_all_popups();
    }
}
