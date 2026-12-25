use std::ptr::null_mut;

use super::*;
use windows_sys::Win32::UI::{
    Input::KeyboardAndMouse::{VK_F22, VK_F23, VK_NEXT},
    WindowsAndMessaging::{CreateWindowExW, DestroyWindow},
};

#[test]
fn allows_windows_navigation_keys_and_excludes_incomplete_and_reserved_chords() {
    let page_down = Shortcut {
        key: VK_NEXT.into(),
        modifiers: MOD_CONTROL,
    };
    assert!(page_down.valid());
    assert!(page_down.label().starts_with("Ctrl + "));
    assert!(!page_down.label().ends_with("VK 22"));
    for invalid in [
        Shortcut {
            modifiers: 0,
            ..page_down
        },
        Shortcut {
            modifiers: MOD_WIN,
            ..page_down
        },
        Shortcut {
            key: VK_CONTROL.into(),
            ..page_down
        },
        Shortcut {
            key: VK_F12.into(),
            ..page_down
        },
    ] {
        assert!(!invalid.valid());
    }
}

#[test]
fn failed_save_keeps_the_previous_windows_registration() {
    // SAFETY: the built-in class name is terminated and the hidden window is owned by this thread.
    let owner = unsafe {
        CreateWindowExW(
            0,
            windows_sys::w!("STATIC"),
            std::ptr::null(),
            0,
            0,
            0,
            0,
            0,
            null_mut(),
            null_mut(),
            null_mut(),
            std::ptr::null(),
        )
    };
    assert!(!owner.is_null());
    let old = Shortcut {
        modifiers: MOD_CONTROL | MOD_ALT | MOD_SHIFT,
        key: VK_F23.into(),
    };
    let candidate = Shortcut {
        key: VK_F22.into(),
        ..old
    };
    let outcome = (|| {
        replace(owner, Some(old), || Ok(()))?;
        let rejected = replace(owner, Some(candidate), || {
            Err(io::ErrorKind::PermissionDenied.into())
        });
        Ok::<_, ShortcutError>((
            rejected,
            Registration::new(owner, 3, old).err(),
            Registration::new(owner, 3, candidate).is_ok(),
        ))
    })();
    close();
    // SAFETY: the test created this window on the current thread and has released the chords.
    unsafe { DestroyWindow(owner) };
    assert!(matches!(
        outcome,
        Ok((
            Err(ShortcutError::Save),
            Some(ShortcutError::Conflict),
            true
        ))
    ));
}
