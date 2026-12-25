use windows_sys::Win32::UI::Input::KeyboardAndMouse::{
    MOD_ALT, MOD_CONTROL, MOD_SHIFT, VK_ADD, VK_BACK, VK_DELETE, VK_DOWN, VK_END, VK_ESCAPE, VK_F4,
    VK_F5, VK_F6, VK_F8, VK_F10, VK_HOME, VK_INSERT, VK_LEFT, VK_NEXT, VK_OEM_MINUS, VK_OEM_PLUS,
    VK_PRIOR, VK_RETURN, VK_RIGHT, VK_SNAPSHOT, VK_SPACE, VK_SUBTRACT, VK_TAB, VK_UP,
};

use crate::storage::settings::Shortcut;

const ALT_SHIFT: u32 = MOD_ALT | MOD_SHIFT;
const CTRL_ALT: u32 = MOD_CONTROL | MOD_ALT;
const CTRL_SHIFT: u32 = MOD_CONTROL | MOD_SHIFT;

// Microsoft Support's Windows 10/11 shortcut tables and Microsoft Learn's Common Keyboard Accelerators.
pub(super) fn requires_confirmation(shortcut: Shortcut) -> bool {
    let key = shortcut.key as u16;
    let arrows = matches!(key, VK_LEFT | VK_RIGHT | VK_UP | VK_DOWN);
    let letter = |letters: &[u8]| u8::try_from(key).is_ok_and(|key| letters.contains(&key));
    let digit = (u16::from(b'0')..=u16::from(b'9')).contains(&key);
    match shortcut.modifiers {
        MOD_CONTROL => {
            arrows
                || digit
                || letter(b"ABCDEFHILMNPRSTUVWXYZ")
                || matches!(
                    key,
                    VK_ADD
                        | VK_BACK
                        | VK_DELETE
                        | VK_END
                        | VK_ESCAPE
                        | VK_F4
                        | VK_F5
                        | VK_HOME
                        | VK_INSERT
                        | VK_OEM_MINUS
                        | VK_OEM_PLUS
                        | VK_SPACE
                        | VK_SUBTRACT
                        | VK_TAB
                )
        }
        MOD_ALT => {
            arrows
                || (u16::from(b'A')..=u16::from(b'Z')).contains(&key)
                || matches!(
                    key,
                    VK_ESCAPE
                        | VK_F4
                        | VK_F8
                        | VK_NEXT
                        | VK_PRIOR
                        | VK_RETURN
                        | VK_SNAPSHOT
                        | VK_SPACE
                        | VK_TAB
                )
        }
        MOD_SHIFT => {
            arrows
                || matches!(
                    key,
                    VK_DELETE
                        | VK_END
                        | VK_F6
                        | VK_F10
                        | VK_HOME
                        | VK_INSERT
                        | VK_NEXT
                        | VK_PRIOR
                        | VK_TAB
                )
        }
        CTRL_SHIFT => {
            arrows
                || (digit && key != u16::from(b'0'))
                || letter(b"ENV")
                || matches!(key, VK_END | VK_ESCAPE | VK_HOME | VK_OEM_PLUS | VK_TAB)
        }
        CTRL_ALT => letter(b"V") || matches!(key, VK_DELETE | VK_INSERT | VK_TAB),
        ALT_SHIFT => arrows || letter(b"P"),
        _ => false,
    }
}
