use std::{
    fs,
    sync::{Arc, Mutex},
};

use receiver_core::{
    Command,
    delivery::{Arrival, Inbox, PopupClose, PopupSource},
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

#[path = "../../../../../../.core/crates/receiver-core/tests/support/original.rs"]
mod fixture;

#[test]
#[ignore = "requires an unlocked interactive Windows desktop and writes a synthetic code to the clipboard"]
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
                super::extraction::check_live_extraction(&inbox, &settings).await;
                super::concurrent::check_growth_eviction(&inbox, handle).await;
                // SAFETY: this only queries the clipboard sequence.
                assert_eq!(unsafe { GetClipboardSequenceNumber() }, clipboard);
                for newest_first in [false, true] {
                    super::concurrent::check_live_copy(&inbox, newest_first).await;
                }
                slint::quit_event_loop().unwrap();
            })
            .unwrap();
            slint::run_event_loop_until_quit().unwrap();
        },
    );
}

async fn check_independent_deadlines(inbox: &Arc<Mutex<Inbox>>, settings: &crate::ReceiverWindow) {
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
    let core = application::current_core().unwrap();
    assert_eq!(core.popup_close_submissions(first), 1);
    assert_eq!(dismissed.closed(), Some(PopupClose::Dismissed));
    assert!(!phone.window().is_visible() && phone.get_sms().is_empty());
    assert!(tablet.window().is_visible() && expired.closed().is_none());
    until(Duration::from_secs(2), || expired.closed().is_some()).await;
    assert_eq!(expired.closed(), Some(PopupClose::Expired));
    assert_eq!(core.popup_close_submissions(second), 1);
    assert!(start.elapsed() >= Duration::from_secs(2));
    assert!(displayed.elapsed() < Duration::from_millis(2300));
    assert!(!tablet.window().is_visible() && tablet.get_sms().is_empty());
}

async fn check_stale_callbacks(inbox: &Arc<Mutex<Inbox>>, tray: HWND) {
    let core = application::current_core().unwrap();
    let (first, visible) = queue(inbox, "Phone", "Before lock");
    until(Duration::from_secs(2), || popup_count() == 1).await;
    let phone = window(first);
    let (locked_id, delayed) = queue(inbox, "Phone", "Delayed");
    application::dispatch();
    // SAFETY: this test owns the tray and sends session events on its window thread.
    unsafe {
        SendMessageW(tray, WM_WTSSESSION_CHANGE, WTS_SESSION_LOCK as usize, 0);
        assert!(!phone.window().is_visible() && phone.get_sms().is_empty());
        SendMessageW(tray, WM_WTSSESSION_CHANGE, WTS_SESSION_UNLOCK as usize, 0);
    }
    assert_skipped(locked_id).await;
    assert_eq!(core.popup_close_submissions(first), 0);
    assert_eq!(visible.closed(), Some(PopupClose::Locked));
    assert_eq!(delayed.closed(), Some(PopupClose::Locked));
    assert_eq!(popup_count(), 0);

    let (fresh, _) = queue(inbox, "Phone", "After unlock");
    let (other, _) = queue(inbox, "Tablet", "Before removal");
    until(Duration::from_secs(2), || popup_count() == 2).await;
    let tablet = window(other);
    let (removed_id, _) = queue(inbox, "Tablet", "Removed before display");
    application::dispatch();
    inbox.lock().unwrap().remove_pairing("Tablet".into());
    core.commands.submit(Command::Refresh).unwrap();
    assert_skipped(removed_id).await;
    assert!(super::DISPLAYS.with_borrow(|results| results[&other]));
    until(Duration::from_secs(2), || popup_count() == 1).await;
    assert!(!tablet.window().is_visible() && tablet.get_sms().is_empty());
    let survivor = window(fresh);
    assert_eq!(survivor.get_sms(), "After unlock");
    survivor.invoke_dismiss();
}

async fn assert_skipped(id: u64) {
    until(Duration::from_secs(2), || {
        super::DISPLAYS.with_borrow(|results| results.contains_key(&id))
    })
    .await;
    assert!(
        !super::DISPLAYS.with_borrow(|results| results[&id]),
        "stale arrival {id} was displayed"
    );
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
    assert_eq!(
        application::current_core()
            .unwrap()
            .popup_close_submissions(first),
        1
    );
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
        if key == "sms-long" {
            let scale = popup.window().scale_factor();
            check_short_work_area(inbox, &sample.sms, scale).await;
            check_one_line_popups(sample, scale).await;
            super::extraction::check_live_one_line(inbox, sample, scale).await;
        }
    }
}

async fn check_one_line_popups(sample: &gallery::Sample, scale: f32) {
    for (height, otp, body_top, name) in [
        (112.0, "", 50.0, "sms-one-line-original"),
        (156.0, sample.otp.as_str(), 94.0, "sms-one-line-code"),
    ] {
        let area = super::fixture_area(height, scale);
        super::WORK_AREA.set(Some(area));
        let sms = super::Sms {
            body: sample.sms.clone(),
            otp: otp.into(),
        };
        let popup = super::show_sms(sms, "我的设备".into(), true)
            .await
            .unwrap()
            .unwrap();
        let bounds = super::bounds(&popup);
        let top = bounds.top - area.edges[1];
        let bottom = area.edges[3] - bounds.bottom;
        assert!(top >= 0 && bottom >= 0 && (top - bottom).abs() <= 1);
        assert_eq!(bounds.right, area.edges[2] - area.margin());
        gallery::check_popup(popup.window(), name, height as u32 - 2);
        gallery::check_body_only_scroll(popup.window(), body_top, &format!("{name}-scrolled"));
        popup.invoke_dismiss();
    }
    super::WORK_AREA.set(None);
}

async fn check_short_work_area(inbox: &Arc<Mutex<Inbox>>, body: &str, scale: f32) {
    let area = super::fixture_area(252.0, scale);
    super::WORK_AREA.set(Some(area));
    let (id, source) = queue(inbox, "我的设备", body);
    until(Duration::from_secs(2), || {
        popup_count() == 1 || source.closed().is_some()
    })
    .await;
    assert_eq!(source.closed(), None, "the only original was evicted");
    let popup = window(id);
    let bounds = super::bounds(&popup);
    assert_eq!(bounds.top, area.edges[1] + area.margin());
    assert_eq!(bounds.bottom, area.edges[3] - area.margin());
    gallery::check_popup(popup.window(), "sms-short-work-area", 228);
    gallery::check_body_only_scroll(popup.window(), 50.0, "sms-short-work-area-scrolled");
    super::WORK_AREA.set(Some(super::fixture_area(900.0, scale)));
    super::refresh_layout(false);
    until(Duration::from_secs(2), || {
        super::extent(super::bounds(&popup))[1] == (240.0 * scale).round() as i32
    })
    .await;
    assert_eq!(source.closed(), None);
    popup.invoke_dismiss();
    super::WORK_AREA.set(None);
}

pub(super) fn queue(inbox: &Arc<Mutex<Inbox>>, sender: &str, body: &str) -> (u64, PopupSource) {
    fixture::queue_original(
        &application::current_core().unwrap(),
        inbox,
        Arrival::capture(platform::popup_epoch()),
        sender,
        sender,
        body,
    )
    .unwrap()
}

pub(super) fn window(order: u64) -> SmsWindow {
    STACK.with_borrow(|stack| stack.visible[&order].window.clone_strong())
}
