use std::{
    fs,
    sync::{Arc, Mutex},
};

use receiver_core::{
    Command,
    delivery::{Arrival, Inbox, Original, PopupClose, PopupSource},
};
use slint::ComponentHandle;
use windows_sys::Win32::{
    Foundation::HWND,
    System::DataExchange::GetClipboardSequenceNumber,
    UI::WindowsAndMessaging::{
        GetForegroundWindow, SendMessageW, WM_WTSSESSION_CHANGE, WTS_SESSION_LOCK,
        WTS_SESSION_UNLOCK,
    },
};

use super::{Duration, Instant, STACK, SmsWindow, gallery, platform, popup_count, until};
use crate::{application, ui::settings};

#[test]
#[ignore = "requires an unlocked interactive Windows desktop"]
fn original_popups_follow_their_core_arrivals() {
    crate::fixture::run_isolated(
        |command| command.arg("--ignored").status().unwrap(),
        |directory| {
            platform::enable_per_monitor_dpi().unwrap();
            crate::select_backend().unwrap();
            let tray = platform::Tray::new(&platform::wide("Pin Glide original fixture")).unwrap();
            let handle = tray.window();
            let _process = application::Process::start(None).unwrap();
            let path = directory.join("settings.json");
            fs::write(&path, br#"{"version":1,"language":"chinese"}"#).unwrap();
            let settings = settings::test_window(&path);
            platform::set_animation_preference_override(Some(false));
            slint::spawn_local(async move {
                let inbox = Arc::new(Mutex::new(Inbox::default()));
                // SAFETY: reading the sequence number does not open or change the clipboard.
                let clipboard = unsafe { GetClipboardSequenceNumber() };
                check_independent_deadlines(&inbox, &settings).await;
                check_stale_callbacks(&inbox, handle).await;
                check_eviction(&inbox).await;
                check_original_layout(&inbox).await;
                // SAFETY: this only queries the clipboard sequence.
                assert_eq!(unsafe { GetClipboardSequenceNumber() }, clipboard);
                slint::quit_event_loop().unwrap();
            })
            .unwrap();
            slint::run_event_loop_until_quit().unwrap();
        },
    );
}

async fn check_independent_deadlines(inbox: &Arc<Mutex<Inbox>>, settings: &crate::SettingsWindow) {
    // SAFETY: GetForegroundWindow has no preconditions.
    let foreground = unsafe { GetForegroundWindow() };
    settings.invoke_apply_popup_duration("1".into());
    let (first, dismissed) = queue(inbox, "Phone", "Same SMS");
    // A locked arrival consumes an identity without creating a window.
    Arrival::capture(None);
    let (second, expired) = queue(inbox, "Tablet", "Same SMS");
    settings.invoke_apply_popup_duration("2".into());
    let start = Instant::now();
    until(Duration::from_secs(3), || popup_count() == 2).await;
    let displayed = Instant::now();
    let phone = window(first);
    let tablet = window(second);
    assert_eq!(phone.get_sms(), "Same SMS");
    assert_eq!(tablet.get_sms(), phone.get_sms());
    assert_eq!(phone.get_sender_name(), "Phone");
    assert_eq!(tablet.get_sender_name(), "Tablet");
    assert!(phone.get_otp().is_empty() && tablet.get_otp().is_empty());
    // SAFETY: GetForegroundWindow has no preconditions.
    assert_eq!(unsafe { GetForegroundWindow() }, foreground);
    settings.invoke_apply_popup_duration("5".into());
    super::pause(450).await;
    phone.invoke_dismiss();
    phone.invoke_dismiss();
    assert_eq!(dismissed.closed(), Some(PopupClose::Dismissed));
    assert!(!phone.window().is_visible() && phone.get_sms().is_empty());
    assert!(tablet.window().is_visible() && expired.closed().is_none());
    until(Duration::from_secs(2), || expired.closed().is_some()).await;
    assert_eq!(expired.closed(), Some(PopupClose::Expired));
    assert!(start.elapsed() >= Duration::from_secs(2));
    assert!(displayed.elapsed() < Duration::from_millis(2300));
    assert!(!tablet.window().is_visible() && tablet.get_sms().is_empty());
}

async fn check_stale_callbacks(inbox: &Arc<Mutex<Inbox>>, tray: HWND) {
    let (first, visible) = queue(inbox, "Phone", "Before lock");
    until(Duration::from_secs(2), || popup_count() == 1).await;
    let phone = window(first);
    let (_, delayed) = queue(inbox, "Phone", "Delayed");
    application::dispatch();
    // SAFETY: this test owns the tray and sends session events on its window thread.
    unsafe {
        SendMessageW(tray, WM_WTSSESSION_CHANGE, WTS_SESSION_LOCK as usize, 0);
        assert!(!phone.window().is_visible() && phone.get_sms().is_empty());
        SendMessageW(tray, WM_WTSSESSION_CHANGE, WTS_SESSION_UNLOCK as usize, 0);
    }
    super::pause(60).await;
    assert_eq!(visible.closed(), Some(PopupClose::Locked));
    assert_eq!(delayed.closed(), Some(PopupClose::Locked));
    assert_eq!(popup_count(), 0);

    let (fresh, _) = queue(inbox, "Phone", "After unlock");
    let (other, _) = queue(inbox, "Tablet", "Before removal");
    until(Duration::from_secs(2), || popup_count() == 2).await;
    let tablet = window(other);
    queue(inbox, "Tablet", "Removed before display");
    application::dispatch();
    inbox.lock().unwrap().remove_pairing("Tablet".into());
    application::current_core()
        .unwrap()
        .commands
        .submit(Command::Refresh)
        .unwrap();
    until(Duration::from_secs(2), || popup_count() == 1).await;
    assert!(!tablet.window().is_visible() && tablet.get_sms().is_empty());
    let survivor = window(fresh);
    assert_eq!(survivor.get_sms(), "After unlock");
    survivor.invoke_dismiss();
}

async fn check_eviction(inbox: &Arc<Mutex<Inbox>>) {
    let (first, evicted) = queue(inbox, "Phone", "Oldest");
    until(Duration::from_secs(2), || popup_count() == 1).await;
    let oldest = window(first);
    super::WORK_AREA.set(Some(super::fixture_area(
        900.0,
        oldest.window().scale_factor(),
    )));
    for _ in 0..5 {
        queue(inbox, "Phone", "Next");
    }
    until(Duration::from_secs(2), || evicted.closed().is_some()).await;
    assert_eq!(evicted.closed(), Some(PopupClose::Evicted));
    assert_eq!(popup_count(), 5);
    assert!(!oldest.window().is_visible() && oldest.get_sms().is_empty());
    super::close_all();
    super::WORK_AREA.set(None);
}

async fn check_original_layout(inbox: &Arc<Mutex<Inbox>>) {
    let samples = gallery::samples();
    for (key, name, height) in [
        ("sms-no-otp", "sms-no-otp", 132),
        ("sms-long", "sms-long-original", 240),
    ] {
        let sample = samples.iter().find(|sample| sample.key == key).unwrap();
        let (id, _) = queue(inbox, "我的设备", &sample.sms);
        until(Duration::from_secs(2), || popup_count() == 1).await;
        let popup = window(id);
        assert!(popup.get_chinese());
        assert_eq!(popup.get_sms(), sample.sms);
        assert!(popup.get_otp().is_empty());
        gallery::check_popup(popup.window(), name, height);
        if height == 240 {
            gallery::check_body_only_scroll(popup.window(), 50.0, "sms-long-original-scrolled");
        }
        popup.invoke_dismiss();
    }
}

fn queue(inbox: &Arc<Mutex<Inbox>>, sender: &str, body: &str) -> (u64, PopupSource) {
    let arrival = Arrival::capture(platform::popup_epoch());
    let message = Original {
        arrival,
        source_time: arrival.time,
        pairing_id: sender.into(),
        body: body.into(),
    }
    .from_sender(sender.into(), inbox);
    let source = message.source.clone();
    application::current_core()
        .unwrap()
        .commands
        .submit(Command::Received(message))
        .unwrap();
    (arrival.order, source)
}

fn window(order: u64) -> SmsWindow {
    STACK.with_borrow(|stack| stack.visible[&order].window.clone_strong())
}
