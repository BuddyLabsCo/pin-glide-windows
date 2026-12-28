use std::{
    sync::{Arc, mpsc},
    thread,
    time::Duration,
};

use receiver_core::{Core, Event, delivery::Sms};
use serde_json::json;
use slint::ComponentHandle;
use windows_sys::Win32::Foundation::HWND;
use windows_sys::Win32::UI::WindowsAndMessaging::{
    PBT_APMRESUMEAUTOMATIC, PBT_APMSUSPEND, SendMessageW, WM_POWERBROADCAST, WM_WTSSESSION_CHANGE,
    WTS_SESSION_LOCK, WTS_SESSION_UNLOCK,
};

use crate::{
    fixture::*,
    platform,
    registration_fixture::register,
    service::{PairingOperation, PairingStart, ReceivedSms},
    startup_tests::{select_test_backend, wait_for},
    ui,
};

#[cfg(debug_assertions)]
#[path = "../../../../../.core/crates/receiver-core/tests/support/retry.rs"]
mod retry;

fn signal_tray(handle: HWND, message: u32, event: u32) {
    // SAFETY: the fixture owns the live tray window on this thread until the test ends.
    unsafe { SendMessageW(handle, message, event as usize, 0) };
}

#[test]
#[ignore = "requires an unlocked interactive Windows desktop"]
fn pending_copy_cannot_write_after_a_lock_and_unlock() {
    use windows_sys::Win32::System::DataExchange::GetClipboardSequenceNumber;

    let tray = platform::Tray::new(&platform::wide("Pin Glide clipboard fixture")).unwrap();
    let window = tray.window();
    let pending_copy = platform::unlocked_epoch().unwrap();
    // SAFETY: only read the clipboard sequence number.
    let clipboard_sequence = unsafe { GetClipboardSequenceNumber() };

    signal_tray(window, WM_WTSSESSION_CHANGE, WTS_SESSION_LOCK);
    signal_tray(window, WM_WTSSESSION_CHANGE, WTS_SESSION_UNLOCK);
    assert!(platform::unlocked_epoch().is_some());
    assert!(matches!(
        super::super::clipboard::write_unicode_clipboard(window, "123456", pending_copy, || true),
        super::super::clipboard::ClipboardWrite::Blocked
    ));
    // SAFETY: the sequence is unchanged when a pending copy is discarded.
    assert_eq!(unsafe { GetClipboardSequenceNumber() }, clipboard_sequence);
}

fn next_original(core: &Core) -> Option<ReceivedSms> {
    std::iter::from_fn(|| core.next_event()).find_map(|event| match event {
        Event::Original(message) => Some(message),
        _ => None,
    })
}

fn receive_original(core: &Core) -> ReceivedSms {
    let mut original = None;
    wait_for(
        || {
            original = next_original(core);
            original.is_some()
        },
        "missing authenticated original",
    );
    original.unwrap()
}

#[cfg(debug_assertions)]
#[test]
fn connectivity_hint_adapter_only_advances_retry_on_improvement() {
    use super::{
        CONSTRAINED_ACCESS, INTERNET_ACCESS, LOCAL_ACCESS, NL_NETWORK_CONNECTIVITY_HINT,
        network_changed,
    };
    use receiver_core::{
        DeliveryStatus,
        service::{SubscriptionError, delivery::ConnectionLoop},
    };
    use std::{cell::Cell, ptr::null};
    use tokio::time::timeout;

    in_test_process(|_| {
        let hint = |level| {
            // SAFETY: the callback ignores its context and the hint is a complete fixture value.
            unsafe {
                network_changed(
                    null(),
                    NL_NETWORK_CONNECTIVITY_HINT {
                        ConnectivityLevel: level,
                        ..Default::default()
                    },
                )
            };
        };
        tokio::runtime::Builder::new_current_thread()
            .enable_time()
            .start_paused(true)
            .build()
            .unwrap()
            .block_on(async {
                let before_retry = Duration::from_millis(100);
                for (initial, unchanged_or_lower, improvement) in [
                    (CONSTRAINED_ACCESS, LOCAL_ACCESS, Some(CONSTRAINED_ACCESS)),
                    (INTERNET_ACCESS, INTERNET_ACCESS, None),
                ] {
                    hint(initial);
                    let mut connection =
                        ConnectionLoop::new(crate::service::connectivity_events_for_test());
                    let attempts = Cell::new(0);
                    let pending = connection.open(
                        false,
                        || std::future::ready(Err(retry::fail_then_deny(&attempts))),
                        |_| {},
                    );
                    tokio::pin!(pending);
                    assert!(timeout(before_retry, &mut pending).await.is_err());
                    hint(unchanged_or_lower);
                    assert!(timeout(before_retry, &mut pending).await.is_err());
                    assert_eq!(attempts.get(), 1);
                    if let Some(level) = improvement {
                        hint(level);
                        let result = timeout(before_retry, &mut pending).await.unwrap();
                        assert!(matches!(
                            result,
                            Err(SubscriptionError::Rejected { status: 403, .. })
                        ));
                        assert_eq!(attempts.get(), 2);
                    }
                }

                crate::service::power_changed(true);
                hint(LOCAL_ACCESS);
                let mut connection =
                    ConnectionLoop::new(crate::service::connectivity_events_for_test());
                let status = Cell::new(None);
                let suspended = connection.open(
                    false,
                    || async { panic!("suspended hint caused an upgrade") },
                    |value| status.set(Some(value)),
                );
                tokio::pin!(suspended);
                assert!(
                    timeout(Duration::from_secs(1), &mut suspended)
                        .await
                        .is_err()
                );
                hint(INTERNET_ACCESS);
                assert!(
                    timeout(Duration::from_secs(60), &mut suspended)
                        .await
                        .is_err()
                );
                assert_eq!(status.get(), Some(DeliveryStatus::Suspended));
                crate::service::power_changed(false);
            });
    });
}

#[cfg(debug_assertions)]
#[test]
fn tray_reports_simulated_resume_recovery_while_logically_locked() {
    use crate::{
        application, platform::tray::TOOLTIP_UPDATES, service::DeliveryStatus,
        storage::settings::Language,
    };
    use std::sync::atomic::Ordering;

    in_test_process(|directory| {
        register(directory, "Phone");
        let (listener, service) = listen();
        let _process = application::Process::start(Some(service.clone())).unwrap();
        platform::set_language(Language::English);
        let tray = platform::Tray::new(&platform::wide("Pin Glide recovery fixture")).unwrap();
        let logical_epoch = || {
            let epoch = super::POPUP_EPOCH.load(Ordering::Acquire);
            (epoch & 1 == 0).then_some(epoch)
        };
        let wait_for_status = |expected| {
            wait_for(
                || {
                    application::dispatch();
                    platform::delivery_status() == expected
                },
                "tray missed the connection state",
            );
        };
        let tooltip_updated = |label| {
            TOOLTIP_UPDATES.with_borrow(|updates| {
                updates
                    .iter()
                    .any(|tip| tip.starts_with(&platform::wide(label)))
            })
        };
        let core = application::current_core().unwrap();
        signal_tray(tray.window(), WM_WTSSESSION_CHANGE, WTS_SESSION_UNLOCK);
        let operation = PairingOperation::start_on(
            &core,
            logical_epoch,
            move || Some(service),
            PairingStart::Registered,
        );
        let mut first = accept_delivery(accept(&acceptor(), &listener));
        wait_for_status(DeliveryStatus::Ready);
        assert!(tooltip_updated("Pin Glide · Ready"));
        TOOLTIP_UPDATES.with_borrow_mut(Vec::clear);

        signal_tray(tray.window(), WM_WTSSESSION_CHANGE, WTS_SESSION_LOCK);
        assert!(logical_epoch().is_none());
        signal_tray(tray.window(), WM_POWERBROADCAST, PBT_APMSUSPEND);
        wait_for_status(DeliveryStatus::Suspended);
        assert!(tooltip_updated("Pin Glide · Not Ready: Windows suspended"));
        signal_tray(tray.window(), WM_POWERBROADCAST, PBT_APMRESUMEAUTOMATIC);
        assert!(first.read().unwrap().is_ping());
        // Leave the probe unanswered; the test never performs a real power transition.
        let mut second = accept_delivery(accept_with_timeout(
            &acceptor(),
            &listener,
            Duration::from_secs(8),
        ));
        wait_for_status(DeliveryStatus::Ready);
        assert!(logical_epoch().is_none());
        assert!(tooltip_updated(
            "Pin Glide · Not Ready: Connection timed out"
        ));
        assert!(tooltip_updated("Pin Glide · Ready"));

        signal_tray(tray.window(), WM_WTSSESSION_CHANGE, WTS_SESSION_UNLOCK);
        assert!(logical_epoch().is_some());
        deliver_sms(&mut second, 3);
        let fresh = receive_original(&core);
        assert_eq!(fresh.original.body, "Synthetic SMS 3");
        assert_eq!(fresh.original.arrival.unlocked_epoch, logical_epoch());
        operation.shutdown();
        assert_peer_left(&mut second);
    });
}

#[cfg(debug_assertions)]
#[test]
fn locked_arrivals_are_authenticated_but_only_the_fresh_original_reaches_the_host() {
    use std::sync::atomic::{AtomicBool, Ordering};
    static LOCKED: AtomicBool = AtomicBool::new(true);
    in_test_process(|directory| {
        register(directory, "我的设备");
        let storage = crate::platform_storage(directory.to_owned());
        let core = Arc::new(Core::start(storage, true, || {}).unwrap());
        let (listener, service) = listen();
        let operation = PairingOperation::start_on(
            &core,
            || (!LOCKED.load(Ordering::Acquire)).then_some(3),
            move || Some(service),
            PairingStart::Registered,
        );
        let mut socket = accept_delivery(accept(&acceptor(), &listener));
        crate::set_next_test_code("654321");
        deliver_sms(&mut socket, 1);
        wait_for(
            || operation.latest_otp().as_deref().map(String::as_str) == Some("654321"),
            "locked delivery did not authenticate",
        );
        assert!(next_original(&core).is_none());
        LOCKED.store(false, Ordering::Release);
        deliver_sms(&mut socket, 2);
        let fresh = receive_original(&core);
        assert_eq!(fresh.original.arrival.unlocked_epoch, Some(3));
        assert_eq!(fresh.original.body, "Synthetic SMS 2");
        assert!(next_original(&core).is_none());
        operation.shutdown();
    });
}

#[test]
#[ignore = "requires an unlocked interactive Windows desktop"]
fn lock_immediately_closes_every_sms_and_unlock_only_shows_new_sms() {
    platform::enable_per_monitor_dpi().unwrap();
    select_test_backend().unwrap();
    let name: Vec<_> = "Pin Glide session fixture"
        .encode_utf16()
        .chain([0])
        .collect();
    let tray = platform::Tray::new(&name).unwrap();
    let handle = tray.window();
    let (listener, service) = listen();
    let fixture_dir = tempfile::tempdir().unwrap();
    register(fixture_dir.path(), "我的设备");
    let storage = crate::platform_storage(fixture_dir.path().to_owned());
    let core = Arc::new(Core::start(storage, true, || {}).unwrap());
    let (deliver, messages) = mpsc::channel();
    let (ack, receipts) = mpsc::channel();
    let server = thread::spawn(move || {
        let mut socket = accept_delivery(accept(&acceptor(), &listener));
        while let Ok(sequence) = messages.recv() {
            deliver_sms(&mut socket, sequence);
            if sequence == 2 {
                send_authenticated_delivery(
                    &mut socket,
                    "pairing-1",
                    "sender-1",
                    &[b'K'; 32],
                    ("marker", 4),
                    json!({"type":"verification_message"}),
                );
                assert_receipt(&mut socket, "sender-1", "marker");
            }
            ack.send(sequence).unwrap();
        }
    });
    let operation = PairingOperation::start_on(
        &core,
        platform::popup_epoch,
        move || Some(service),
        PairingStart::Registered,
    );
    slint::spawn_local(async move {
        let first = show_sample(
            "【鹊信】这是一条测试短信，验证码 482913。请勿用于真实登录。",
            "482913",
        )
        .await
        .unwrap();
        let second = show_sample("【鹊信】您的包裹已送达前台。\n请于 20:00 前领取。", "")
            .await
            .unwrap();
        assert!(first.window().is_visible() && second.window().is_visible());
        deliver.send(1).unwrap();
        assert_eq!(receipts.recv_timeout(Duration::from_secs(5)).unwrap(), 1);
        ui::receive_sms(receive_original(&core));
        signal_tray(handle, WM_WTSSESSION_CHANGE, WTS_SESSION_LOCK);
        for popup in [&first, &second] {
            assert!(!popup.window().is_visible());
            assert!(popup.get_sms().is_empty() && popup.get_otp().is_empty());
        }
        deliver.send(2).unwrap();
        assert_eq!(receipts.recv_timeout(Duration::from_secs(5)).unwrap(), 2);
        let log = fixture_dir.path().join("diagnostics.log");
        wait_for(
            || has_single_invalid_plaintext(&log),
            "the authentication queue did not pass the locked arrival",
        );
        assert!(operation.latest_otp().is_none());
        assert!(next_original(&core).is_none());
        signal_tray(handle, WM_POWERBROADCAST, PBT_APMSUSPEND);
        signal_tray(handle, WM_POWERBROADCAST, PBT_APMRESUMEAUTOMATIC);
        assert!(show("SMS received on resume while locked").await.is_none());
        signal_tray(handle, WM_WTSSESSION_CHANGE, WTS_SESSION_UNLOCK);
        assert!(!first.window().is_visible() && !second.window().is_visible());
        next_gui_turn().await;
        assert_eq!(ui::popup_count(), 0, "queued SMS reappeared after unlock");
        deliver.send(3).unwrap();
        assert_eq!(receipts.recv_timeout(Duration::from_secs(5)).unwrap(), 3);
        ui::receive_sms(receive_original(&core));
        next_gui_turn().await;
        assert_eq!(ui::popup_count(), 1);
        ui::close_sms();
        drop(deliver);
        operation.shutdown();
        slint::quit_event_loop().unwrap();
    })
    .unwrap();
    slint::run_event_loop_until_quit().unwrap();
    server.join().unwrap();
    drop(tray);
}

fn deliver_sms(socket: &mut Socket, sequence: u8) {
    let id = sequence.to_string();
    send_authenticated_delivery(
        socket,
        "pairing-1",
        "sender-1",
        &[b'K'; 32],
        (&id, sequence),
        json!({"type":"verification_message","smsText":format!("Synthetic SMS {sequence}")}),
    );
    assert_receipt(socket, "sender-1", &id);
}

async fn next_gui_turn() {
    let (send, mut ready) = tokio::sync::oneshot::channel();
    slint::Timer::single_shot(Duration::from_millis(60), move || {
        let _ = send.send(());
    });
    (&mut ready).await.unwrap();
}

async fn show(body: &str) -> Option<crate::SmsWindow> {
    show_sample(body, "123456").await
}

async fn show_sample(body: &str, otp: &str) -> Option<crate::SmsWindow> {
    ui::show_sms(
        Sms {
            body: body.into(),
            otp: otp.into(),
        },
        "我的设备".into(),
        true,
    )
    .await
    .unwrap()
}
