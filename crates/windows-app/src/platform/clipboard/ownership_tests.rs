use std::{
    cell::RefCell,
    ptr::{null, null_mut},
    sync::{Arc, Mutex},
};

use receiver_core::{
    Core, DeliveryStatus,
    delivery::{Arrival, Inbox, Original},
    service::delivery::DeliveryWorker,
};
use windows_sys::Win32::{
    Foundation::{HWND, LPARAM, LRESULT, WPARAM},
    System::LibraryLoader::GetModuleHandleW,
    UI::WindowsAndMessaging::{
        CreateWindowExW, DefWindowProcW, DestroyWindow, RegisterClassW, SendMessageW,
        UnregisterClassW, WM_DESTROYCLIPBOARD, WM_WTSSESSION_CHANGE, WNDCLASSW, WS_POPUP,
        WTS_SESSION_LOCK, WTS_SESSION_UNLOCK,
    },
};

use super::{ClipboardWrite, read_unicode_clipboard, write_latest_otp, write_unicode_clipboard};
use crate::{platform, platform_storage, registration_fixture::register};

thread_local! {
    static ON_TRANSFER: RefCell<Option<Box<dyn FnOnce()>>> = RefCell::new(None);
}

struct ClipboardOwner(HWND);

impl ClipboardOwner {
    fn new() -> Self {
        let class = windows_sys::w!("Pin Glide clipboard ownership fixture");
        // SAFETY: The fixture registers its window procedure and creates a window on this thread.
        unsafe {
            let module = GetModuleHandleW(null());
            assert_ne!(
                RegisterClassW(&WNDCLASSW {
                    hInstance: module,
                    lpszClassName: class,
                    lpfnWndProc: Some(owner_message),
                    ..Default::default()
                }),
                0
            );
            let window = CreateWindowExW(
                0,
                class,
                class,
                WS_POPUP,
                0,
                0,
                0,
                0,
                null_mut(),
                null_mut(),
                module,
                null(),
            );
            assert!(!window.is_null());
            Self(window)
        }
    }
}

impl Drop for ClipboardOwner {
    fn drop(&mut self) {
        ON_TRANSFER.take();
        // SAFETY: The fixture owns the window and class on this thread.
        unsafe {
            DestroyWindow(self.0);
            UnregisterClassW(
                windows_sys::w!("Pin Glide clipboard ownership fixture"),
                GetModuleHandleW(null()),
            );
        }
    }
}

unsafe extern "system" fn owner_message(
    window: HWND,
    message: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    if message == WM_DESTROYCLIPBOARD {
        if let Some(on_transfer) = ON_TRANSFER.take() {
            on_transfer();
        }
        return 0;
    }
    // SAFETY: Unhandled messages go to the default window procedure.
    unsafe { DefWindowProcW(window, message, wparam, lparam) }
}

#[derive(Clone, Copy)]
enum Invalidation {
    Lock,
    PairingRemoval,
    Revocation,
}

#[test]
#[ignore = "requires an unlocked Windows desktop and writes synthetic clipboard text"]
fn clipboard_ownership_transfer_rechecks_lock_removal_and_revocation() {
    use Invalidation::*;

    let tray =
        platform::Tray::new(&platform::wide("Pin Glide clipboard transfer fixture")).unwrap();
    let owner = ClipboardOwner::new();
    let window = tray.window();
    for invalidation in [Lock, PairingRemoval, Revocation] {
        let directory = tempfile::tempdir().unwrap();
        register(directory.path(), "Phone");
        let core = Core::start(platform_storage(directory.path().into()), true, || {}).unwrap();
        let inbox = Arc::new(Mutex::new(Inbox::default()));
        core.commands.begin_delivery().unwrap().attach_inbox(&inbox);
        let arrival = Arrival::capture(Some(0));
        inbox.lock().unwrap().record_code(
            &Original {
                arrival,
                source_time: arrival.time.into(),
                pairing_id: "pairing-1".into(),
                body: String::new(),
            },
            "123456",
        );

        let epoch = platform::unlocked_epoch().unwrap();
        assert!(matches!(
            write_unicode_clipboard(owner.0, "Previous content", epoch, || true),
            ClipboardWrite::Written
        ));
        let pending = core.latest_otp().unwrap();
        let store = core.registration().clone();
        let senders = store.watch_pairing_senders("receiver-1", &inbox).unwrap();
        let (report, result) = std::sync::mpsc::channel();
        ON_TRANSFER.set(Some(Box::new(move || {
            let outcome = match invalidation {
                Lock => {
                    // SAFETY: Deliver a simulated lock to the live tray on this thread.
                    unsafe { SendMessageW(window, WM_WTSSESSION_CHANGE, WTS_SESSION_LOCK as usize, 0) };
                    Ok(false)
                }
                PairingRemoval => DeliveryWorker::default().apply_control(
                    &store, "receiver-1", Some(&senders), &inbox, "pairing_removed",
                    r#"{"type":"pairing_removed","version":2,"pairingId":"pairing-1","senderId":"sender-1"}"#,
                ),
                Revocation => DeliveryWorker::default().apply_control(
                    &store, "receiver-1", Some(&senders), &inbox, "device_revoked",
                    r#"{"type":"device_revoked","version":2,"receiverId":"receiver-1"}"#,
                ),
            };
            let _ = report.send(outcome);
        })));

        let outcome = write_latest_otp(window, &pending, epoch);
        assert_eq!(
            result.try_recv().unwrap(),
            match invalidation {
                Lock => Ok(false),
                PairingRemoval => Ok(true),
                Revocation => Err(DeliveryStatus::Revoked),
            }
        );
        assert!(matches!(outcome, ClipboardWrite::Blocked), "{outcome:?}");
        assert_eq!(read_unicode_clipboard(), Ok(None));
        match invalidation {
            Lock => {
                assert!(platform::unlocked_epoch().is_none());
                assert!(pending.is_current());
                // SAFETY: Simulate unlock on the live tray before the next case.
                unsafe {
                    SendMessageW(window, WM_WTSSESSION_CHANGE, WTS_SESSION_UNLOCK as usize, 0)
                };
            }
            PairingRemoval | Revocation => {
                assert!(!pending.is_current());
                assert!(core.latest_otp().is_none());
            }
        }
    }
}
