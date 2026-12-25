use std::{cell::RefCell, io};

use windows_sys::Win32::{
    Foundation::{ERROR_HOTKEY_ALREADY_REGISTERED, HWND, LPARAM, LRESULT, WPARAM},
    UI::{
        Input::KeyboardAndMouse::{
            GetKeyNameTextW, MAPVK_VK_TO_VSC_EX, MOD_ALT, MOD_CONTROL, MOD_NOREPEAT, MOD_SHIFT,
            MOD_WIN, MapVirtualKeyW, RegisterHotKey, UnregisterHotKey, VK_CONTROL, VK_DELETE,
            VK_DOWN, VK_ESCAPE, VK_F1, VK_F12, VK_F24, VK_INSERT, VK_LCONTROL, VK_LMENU, VK_LSHIFT,
            VK_LWIN, VK_MENU, VK_PRIOR, VK_RCONTROL, VK_RETURN, VK_RMENU, VK_RSHIFT, VK_RWIN,
            VK_SHIFT,
        },
        Shell::{DefSubclassProc, RemoveWindowSubclass, SetWindowSubclass},
        WindowsAndMessaging::{
            GetForegroundWindow, PostMessageW, WM_APP, WM_CHAR, WM_KEYDOWN, WM_KEYUP, WM_SYSCHAR,
            WM_SYSKEYDOWN, WM_SYSKEYUP,
        },
    },
};

use crate::storage::settings::Shortcut;

mod common;

pub(super) const CAPTURE_UPDATED: u32 = WM_APP + 3;
const MODIFIERS: u32 = MOD_CONTROL | MOD_ALT | MOD_SHIFT;
const MODIFIER_LABELS: [(u32, &str); 4] = [
    (MOD_CONTROL, "Ctrl"),
    (MOD_ALT, "Alt"),
    (MOD_SHIFT, "Shift"),
    (MOD_WIN, "Win"),
];

#[derive(Clone, Copy)]
pub(crate) enum ShortcutError {
    Invalid,
    MultipleKeys,
    Conflict,
    Register,
    Save,
}

impl Shortcut {
    fn valid(self) -> bool {
        self.modifiers & !MODIFIERS == 0
            && self.modifiers != 0
            && (0x08..=0xfe).contains(&self.key)
            && modifier_for(self.key as u16) == 0
            && self.key != u32::from(VK_F12)
    }

    pub(crate) fn label(self) -> String {
        let mut label = String::new();
        for (modifier, name) in MODIFIER_LABELS {
            if self.modifiers & MODIFIERS & modifier != 0 {
                label.push_str(name);
                label.push_str(" + ");
            }
        }
        if (u32::from(VK_F1)..=u32::from(VK_F24)).contains(&self.key) {
            label.push_str(&format!("F{}", self.key - u32::from(VK_F1) + 1));
        } else if matches!(self.key, 0x30..=0x39 | 0x41..=0x5a) {
            label.push(char::from(self.key as u8));
        } else {
            let mut name = [0_u16; 64];
            // SAFETY: the key is scalar and the name buffer has the stated capacity.
            let len = unsafe {
                let scan = MapVirtualKeyW(self.key, MAPVK_VK_TO_VSC_EX);
                let extended = u32::from(
                    scan > 0xff
                        || matches!(self.key as u16, VK_PRIOR..=VK_DOWN | VK_INSERT | VK_DELETE),
                );
                GetKeyNameTextW(
                    ((scan & 0xff) << 16 | extended << 24) as i32,
                    name.as_mut_ptr(),
                    name.len() as i32,
                )
            };
            if len > 0 {
                label.push_str(&String::from_utf16_lossy(&name[..len as usize]));
            } else {
                label.push_str(&format!("VK {:02X}", self.key));
            }
        }
        label
    }
}

struct Registration {
    owner: HWND,
    id: i32,
    shortcut: Shortcut,
}

impl Registration {
    fn new(owner: HWND, id: i32, shortcut: Shortcut) -> Result<Self, ShortcutError> {
        if !shortcut.valid() {
            return Err(ShortcutError::Invalid);
        }
        // SAFETY: the live tray window belongs to this thread and the chord was validated.
        let success =
            unsafe { RegisterHotKey(owner, id, shortcut.modifiers | MOD_NOREPEAT, shortcut.key) };
        if success == 0 {
            return Err(
                if io::Error::last_os_error().raw_os_error()
                    == Some(ERROR_HOTKEY_ALREADY_REGISTERED as i32)
                {
                    ShortcutError::Conflict
                } else {
                    ShortcutError::Register
                },
            );
        }
        Ok(Self {
            owner,
            id,
            shortcut,
        })
    }
}

impl Drop for Registration {
    fn drop(&mut self) {
        // SAFETY: this thread owns the registration and its HWND is still live.
        unsafe { UnregisterHotKey(self.owner, self.id) };
    }
}

#[derive(Clone, Copy)]
pub(crate) enum CaptureUpdate {
    Draft,
    Submit(Shortcut),
    Confirm(Shortcut),
    Finish(Result<Option<Shortcut>, ShortcutError>),
}

struct Capture {
    window: HWND,
    tray: HWND,
    keys: Vec<u16>,
    update: CaptureUpdate,
}

impl Drop for Capture {
    fn drop(&mut self) {
        // SAFETY: capture owns this subclass on the window's thread.
        unsafe { RemoveWindowSubclass(self.window, Some(capture_window_key), 0) };
    }
}

thread_local! {
    static REGISTRATION: RefCell<Option<Registration>> = const { RefCell::new(None) };
    static CAPTURE: RefCell<Option<Capture>> = const { RefCell::new(None) };
}

pub(crate) fn effective() -> Option<Shortcut> {
    REGISTRATION.with_borrow(|current| current.as_ref().map(|entry| entry.shortcut))
}

pub(super) fn replace(
    owner: HWND,
    shortcut: Option<Shortcut>,
    save: impl FnOnce() -> io::Result<()>,
) -> Result<(), ShortcutError> {
    if owner.is_null() {
        return Err(ShortcutError::Register);
    }
    if effective() == shortcut {
        return save().map_err(|_| ShortcutError::Save);
    }
    let next = shortcut
        .map(|chord| Registration::new(owner, next_registration_id(), chord))
        .transpose()?;
    save().map_err(|_| ShortcutError::Save)?;
    drop(REGISTRATION.replace(next));
    Ok(())
}

fn next_registration_id() -> i32 {
    REGISTRATION.with_borrow(|current| {
        if current.as_ref().is_some_and(|entry| entry.id == 1) {
            2
        } else {
            1
        }
    })
}

pub(super) fn triggered(id: WPARAM, chord: LPARAM) -> bool {
    REGISTRATION.with_borrow(|current| {
        current.as_ref().is_some_and(|entry| {
            id == entry.id as usize
                && (chord as u32 & 0xffff & !MOD_NOREPEAT) == entry.shortcut.modifiers
                && (chord as u32 >> 16) == entry.shortcut.key
        })
    })
}

pub(super) fn start_capture(window: HWND, tray: HWND) -> Result<(), ShortcutError> {
    cancel_capture();
    // SAFETY: Settings supplies its live window on the owning thread.
    if tray.is_null() || unsafe { SetWindowSubclass(window, Some(capture_window_key), 0, 0) } == 0 {
        return Err(ShortcutError::Register);
    }
    CAPTURE.replace(Some(Capture {
        window,
        tray,
        keys: Vec::new(),
        update: CaptureUpdate::Draft,
    }));
    Ok(())
}

pub(crate) fn cancel_capture() {
    drop(CAPTURE.take());
}

pub(crate) fn capture_update() -> Option<CaptureUpdate> {
    CAPTURE.with_borrow(|capture| capture.as_ref().map(|entry| entry.update))
}

pub(crate) fn capture_draft() -> Option<(String, bool)> {
    CAPTURE.with_borrow(|capture| {
        let draft = capture.as_ref()?;
        let (chord, key_count) = draft.combination();
        let labels: Vec<_> = draft
            .keys
            .iter()
            .map(|&key| {
                let modifier = modifier_for(key);
                if let Some((_, label)) =
                    MODIFIER_LABELS.iter().find(|&&(mask, _)| mask == modifier)
                {
                    (*label).into()
                } else {
                    Shortcut {
                        modifiers: 0,
                        key: key.into(),
                    }
                    .label()
                }
            })
            .collect();
        Some((labels.join(" + "), chord.modifiers != 0 && key_count != 0))
    })
}

pub(crate) fn confirm_if_common(chord: Shortcut) -> Result<bool, ShortcutError> {
    if !common::requires_confirmation(chord) {
        return Ok(false);
    }
    let tray = CAPTURE
        .with_borrow(|capture| capture.as_ref().map(|entry| entry.tray))
        .ok_or(ShortcutError::Register)?;
    if effective() != Some(chord) {
        drop(Registration::new(tray, next_registration_id(), chord)?);
    }
    CAPTURE.with_borrow_mut(|capture| {
        if let Some(entry) = capture.as_mut() {
            entry.update = CaptureUpdate::Confirm(chord);
        }
    });
    Ok(true)
}

pub(super) fn close() {
    cancel_capture();
    drop(REGISTRATION.take());
}

pub(super) fn recording_in_foreground() -> bool {
    // SAFETY: this query returns the active window without modifying it.
    let foreground = unsafe { GetForegroundWindow() };
    CAPTURE.with_borrow(|capture| {
        capture
            .as_ref()
            .is_some_and(|entry| entry.window == foreground)
    })
}

unsafe extern "system" fn capture_window_key(
    window: HWND,
    message: u32,
    wparam: WPARAM,
    lparam: LPARAM,
    _: usize,
    _: usize,
) -> LRESULT {
    // SAFETY: the subclass callback is only installed on the Settings host.
    if unsafe { GetForegroundWindow() == window } {
        if matches!(message, WM_CHAR | WM_SYSCHAR) {
            return 0;
        }
        if matches!(message, WM_KEYDOWN | WM_KEYUP | WM_SYSKEYDOWN | WM_SYSKEYUP) {
            let consumed = CAPTURE.with_borrow_mut(|capture| {
                let Some(capture) = capture.as_mut() else {
                    return false;
                };
                if matches!(message, WM_KEYDOWN | WM_SYSKEYDOWN) && lparam & (1 << 30) == 0 {
                    capture.key_down(wparam as u16);
                }
                true
            });
            if consumed {
                return 0;
            }
        }
    }
    // SAFETY: forward unchanged arguments in the current subclass callback.
    unsafe { DefSubclassProc(window, message, wparam, lparam) }
}

impl Capture {
    fn key_down(&mut self, key: u16) {
        match (self.update, key) {
            (CaptureUpdate::Draft | CaptureUpdate::Confirm(_), VK_ESCAPE) => {
                self.notify(CaptureUpdate::Finish(Ok(None)));
            }
            (CaptureUpdate::Draft, VK_RETURN) => {
                let update = match self.chord() {
                    Ok(chord) => CaptureUpdate::Submit(chord),
                    Err(error) => CaptureUpdate::Finish(Err(error)),
                };
                self.notify(update);
            }
            (CaptureUpdate::Confirm(chord), VK_RETURN) => {
                self.notify(CaptureUpdate::Finish(Ok(Some(chord))));
            }
            (CaptureUpdate::Draft, _) => {
                let modifier = modifier_for(key);
                if modifier == 0
                    || !self
                        .keys
                        .iter()
                        .any(|&entered| modifier_for(entered) == modifier)
                {
                    self.keys.push(key);
                    self.notify(CaptureUpdate::Draft);
                }
            }
            _ => {}
        }
    }

    fn combination(&self) -> (Shortcut, usize) {
        let mut chord = Shortcut {
            modifiers: 0,
            key: 0,
        };
        let mut key_count = 0;
        for &key in &self.keys {
            let modifier = modifier_for(key);
            if modifier == 0 {
                chord.key = key.into();
                key_count += 1;
            } else {
                chord.modifiers |= modifier;
            }
        }
        (chord, key_count)
    }

    fn chord(&self) -> Result<Shortcut, ShortcutError> {
        let (chord, key_count) = self.combination();
        match key_count {
            0 => Err(ShortcutError::Invalid),
            1 => chord.valid().then_some(chord).ok_or(ShortcutError::Invalid),
            _ => Err(ShortcutError::MultipleKeys),
        }
    }

    fn notify(&mut self, update: CaptureUpdate) {
        // SAFETY: the tray HWND belongs to this thread and processes the result after this callback.
        if unsafe { PostMessageW(self.tray, CAPTURE_UPDATED, 0, 0) } != 0 {
            self.update = update;
        }
    }
}

fn modifier_for(key: u16) -> u32 {
    match key {
        VK_CONTROL | VK_LCONTROL | VK_RCONTROL => MOD_CONTROL,
        VK_MENU | VK_LMENU | VK_RMENU => MOD_ALT,
        VK_SHIFT | VK_LSHIFT | VK_RSHIFT => MOD_SHIFT,
        VK_LWIN | VK_RWIN => MOD_WIN,
        _ => 0,
    }
}

#[cfg(test)]
mod tests;
