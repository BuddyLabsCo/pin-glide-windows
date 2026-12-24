use std::ptr;

use receiver_core::LatestOtp;
use windows_sys::Win32::{
    Foundation::{GlobalFree, HWND},
    System::{
        DataExchange::{
            CloseClipboard, EmptyClipboard, GetClipboardData, IsClipboardFormatAvailable,
            OpenClipboard, SetClipboardData,
        },
        Diagnostics::Debug::ReadProcessMemory,
        Memory::{GMEM_MOVEABLE, GlobalAlloc, GlobalLock, GlobalSize, GlobalUnlock},
        Ole::CF_UNICODETEXT,
        Threading::GetCurrentProcess,
    },
};

#[derive(Debug)]
pub(crate) enum ClipboardWrite {
    Written,
    Busy,
    Failed,
    Blocked,
}

#[cfg(test)]
thread_local! {
    pub(crate) static CAPTURED_WRITES: std::cell::RefCell<Option<Vec<String>>> = const { std::cell::RefCell::new(None) };
}

pub(crate) fn write_unicode_clipboard(
    owner: HWND,
    text: &str,
    epoch: u64,
    is_current: impl Fn() -> bool,
) -> ClipboardWrite {
    write_clipboard(owner, text, epoch, &is_current, |publish| {
        is_current().then(publish)
    })
}

pub(super) fn write_latest_otp(owner: HWND, otp: &LatestOtp, epoch: u64) -> ClipboardWrite {
    // Serialize only the final write with Delivery cleanup.
    write_clipboard(
        owner,
        otp.code(),
        epoch,
        || otp.is_current(),
        |publish| otp.with_current(publish),
    )
}

pub(crate) fn copy_latest_otp(owner: HWND) -> Option<ClipboardWrite> {
    let epoch = super::unlocked_epoch()?;
    let otp = crate::application::current_core()?.latest_otp()?;
    Some(write_latest_otp(owner, &otp, epoch))
}

fn write_clipboard(
    owner: HWND,
    text: &str,
    epoch: u64,
    is_current: impl Fn() -> bool,
    publish_if_current: impl FnOnce(&mut dyn FnMut() -> ClipboardWrite) -> Option<ClipboardWrite>,
) -> ClipboardWrite {
    #[cfg(test)]
    if CAPTURED_WRITES.with_borrow(Option::is_some) {
        if super::unlocked_epoch() != Some(epoch) || !is_current() {
            return ClipboardWrite::Blocked;
        }
        return publish_if_current(&mut || {
            CAPTURED_WRITES.with_borrow_mut(|writes| writes.as_mut().unwrap().push(text.into()));
            ClipboardWrite::Written
        })
        .unwrap_or(ClipboardWrite::Blocked);
    }
    let text = zeroize::Zeroizing::new(super::wide(text));
    // SAFETY: transfer the movable allocation to Windows only if SetClipboardData succeeds.
    unsafe {
        let handle = GlobalAlloc(GMEM_MOVEABLE, size_of_val(text.as_slice()));
        if handle.is_null() {
            return ClipboardWrite::Failed;
        }
        if OpenClipboard(owner) == 0 {
            GlobalFree(handle);
            return ClipboardWrite::Busy;
        }
        let data = GlobalLock(handle).cast::<u16>();
        if data.is_null() {
            CloseClipboard();
            GlobalFree(handle);
            return ClipboardWrite::Failed;
        }
        ptr::copy_nonoverlapping(text.as_ptr(), data, text.len());
        GlobalUnlock(handle);
        // EmptyClipboard can run the previous owner's window procedure before returning.
        let outcome = if super::unlocked_epoch() != Some(epoch) || !is_current() {
            ClipboardWrite::Blocked
        } else if EmptyClipboard() == 0 {
            ClipboardWrite::Failed
        } else {
            publish_if_current(&mut || {
                if super::unlocked_epoch() != Some(epoch) {
                    ClipboardWrite::Blocked
                } else if SetClipboardData(u32::from(CF_UNICODETEXT), handle).is_null() {
                    ClipboardWrite::Failed
                } else {
                    ClipboardWrite::Written
                }
            })
            .unwrap_or(ClipboardWrite::Blocked)
        };
        CloseClipboard();
        if !matches!(outcome, ClipboardWrite::Written) {
            GlobalFree(handle);
        }
        outcome
    }
}

#[derive(Debug, PartialEq, Eq)]
pub(crate) enum ClipboardError {
    Unavailable,
    InvalidText,
}

pub(crate) fn read_unicode_clipboard() -> Result<Option<String>, ClipboardError> {
    let format = u32::from(CF_UNICODETEXT);
    // SAFETY: keep the clipboard open and its memory locked through the bounded copy.
    unsafe {
        if OpenClipboard(ptr::null_mut()) == 0 {
            return Err(ClipboardError::Unavailable);
        }
        let result = if IsClipboardFormatAvailable(format) == 0 {
            Ok(None)
        } else {
            let handle = GetClipboardData(format);
            let data = GlobalLock(handle).cast::<u16>();
            if data.is_null() {
                Err(ClipboardError::Unavailable)
            } else {
                let result = copy_text(data, GlobalSize(handle)).map(Some);
                GlobalUnlock(handle);
                result
            }
        };
        CloseClipboard();
        result
    }
}

fn copy_text(data: *const u16, bytes: usize) -> Result<String, ClipboardError> {
    let mut units = Vec::new();
    let capacity = bytes / size_of::<u16>();
    if capacity == 0 {
        return Err(ClipboardError::InvalidText);
    }
    units
        .try_reserve_exact(capacity)
        .map_err(|_| ClipboardError::Unavailable)?;
    units.resize(capacity, 0_u16);
    let bytes = size_of_val(units.as_slice());
    let mut copied = 0;
    // SAFETY: Windows checks the source address and copies into the initialized destination.
    let success = unsafe {
        ReadProcessMemory(
            GetCurrentProcess(),
            data.cast(),
            units.as_mut_ptr().cast(),
            bytes,
            &mut copied,
        )
    };
    if success == 0 || copied != bytes {
        return Err(ClipboardError::Unavailable);
    }
    let end = units
        .iter()
        .position(|&unit| unit == 0)
        .ok_or(ClipboardError::InvalidText)?;
    String::from_utf16(&units[..end]).map_err(|_| ClipboardError::InvalidText)
}

#[cfg(test)]
mod tests {
    use super::{ClipboardError, copy_text};

    #[test]
    fn copies_and_validates_bounded_unicode_text() {
        let valid = [0x529e, 0xd83d, 0xde80, 0, 0xd800];
        assert_eq!(
            copy_text(valid.as_ptr(), size_of_val(&valid)).as_deref(),
            Ok("办🚀")
        );
        assert_eq!(
            copy_text(valid.as_ptr(), size_of_val(&valid[..3])),
            Err(ClipboardError::InvalidText)
        );
        let invalid = [0xd800, 0];
        assert_eq!(
            copy_text(invalid.as_ptr(), size_of_val(&invalid)),
            Err(ClipboardError::InvalidText)
        );
    }
}

#[cfg(test)]
mod ownership_tests;
