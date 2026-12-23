use std::{
    fs,
    sync::{Arc, Mutex},
};

use receiver_core::{
    Command,
    delivery::{Arrival, ExtractionState, Inbox, PopupClose, PopupSource, PopupUpdate},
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

#[path = "../../../../../receiver-core/tests/support/original.rs"]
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
                check_live_extraction(&inbox, &settings).await;
                // SAFETY: this only queries the clipboard sequence.
                assert_eq!(unsafe { GetClipboardSequenceNumber() }, clipboard);
                check_live_copy(&inbox).await;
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

fn queue(inbox: &Arc<Mutex<Inbox>>, sender: &str, body: &str) -> (u64, PopupSource) {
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

fn window(order: u64) -> SmsWindow {
    STACK.with_borrow(|stack| stack.visible[&order].window.clone_strong())
}

fn update(source: &PopupSource, state: ExtractionState) -> std::io::Result<()> {
    application::current_core()
        .unwrap()
        .commands
        .submit(Command::PopupUpdate(PopupUpdate {
            source: source.clone(),
            state,
        }))
}

async fn check_live_extraction(inbox: &Arc<Mutex<Inbox>>, settings: &crate::SettingsWindow) {
    let samples = gallery::samples();
    let sample = &samples[0];
    let (id, source) = queue(inbox, "我的设备", &sample.sms);
    until(Duration::from_secs(2), || popup_count() == 1).await;
    let popup = window(id);
    gallery::check_popup(popup.window(), "sms-extraction-original", 132);
    update(&source, ExtractionState::Pending).unwrap();
    application::dispatch();
    assert!(popup.get_extracting());
    gallery::check_popup(popup.window(), "sms-loading", 132);
    let static_dots = popup.window().take_snapshot().unwrap();
    super::pause(400).await;
    assert!(static_dots.as_slice() == popup.window().take_snapshot().unwrap().as_slice());
    let before = super::bounds(&popup);
    update(&source, ExtractionState::Finished(Some(sample.otp.clone()))).unwrap();
    application::dispatch();
    assert_eq!(popup.get_otp(), sample.otp);
    assert!(!popup.get_extracting());
    until(Duration::from_secs(2), || {
        super::bounds(&popup).top < before.top
    })
    .await;
    assert_eq!(super::bounds(&popup).bottom, before.bottom);
    gallery::check_popup(popup.window(), "sms-extraction-success", 176);
    update(&source, ExtractionState::Finished(Some("AB07".into()))).unwrap();
    application::dispatch();
    assert_eq!(popup.get_otp(), sample.otp);
    popup.invoke_dismiss();
    assert!(update(&source, ExtractionState::Pending).is_err());

    let (first, source) = queue(inbox, "我的设备", &sample.sms);
    let (second, other) = queue(inbox, "备用设备", "【鹊信】订单 12345678 已送达前台。");
    update(&source, ExtractionState::Pending).unwrap();
    update(&source, ExtractionState::Finished(Some(sample.otp.clone()))).unwrap();
    update(&other, ExtractionState::Pending).unwrap();
    application::dispatch();
    until(Duration::from_secs(2), || popup_count() == 2).await;
    assert_eq!(window(first).get_otp(), sample.otp);
    let other_popup = window(second);
    assert!(other_popup.get_extracting() && other_popup.get_otp().is_empty());
    update(&other, ExtractionState::Finished(None)).unwrap();
    application::dispatch();
    assert!(!other_popup.get_extracting() && other_popup.get_otp().is_empty());
    update(&other, ExtractionState::Pending).unwrap();
    application::dispatch();
    assert!(!other_popup.get_extracting());
    window(first).invoke_dismiss();
    gallery::check_popup(other_popup.window(), "sms-no-result", 110);
    other_popup.invoke_dismiss();

    let long = samples
        .iter()
        .find(|sample| sample.key == "sms-long")
        .unwrap();
    check_live_scroll(inbox, long).await;

    settings.invoke_apply_popup_duration("1".into());
    let (id, source) = queue(inbox, "我的设备", &sample.sms);
    until(Duration::from_secs(2), || popup_count() == 1).await;
    let start = Instant::now();
    let popup = window(id);
    update(&source, ExtractionState::Pending).unwrap();
    super::pause(500).await;
    update(&source, ExtractionState::Finished(Some(sample.otp.clone()))).unwrap();
    application::dispatch();
    until(Duration::from_millis(850), || source.closed().is_some()).await;
    assert_eq!(source.closed(), Some(PopupClose::Expired));
    assert!(start.elapsed() < Duration::from_millis(1350));
    assert!(!popup.window().is_visible());
    settings.invoke_apply_popup_duration("5".into());
    check_reveal_motion(inbox, sample).await;
}

async fn check_live_scroll(inbox: &Arc<Mutex<Inbox>>, long: &gallery::Sample) {
    let (id, source) = queue(inbox, "我的设备", &long.sms);
    until(Duration::from_secs(2), || popup_count() == 1).await;
    let popup = window(id);
    update(&source, ExtractionState::Pending).unwrap();
    application::dispatch();
    let bounds = super::bounds(&popup);
    popup
        .window()
        .dispatch_event(slint::platform::WindowEvent::PointerScrolled {
            position: slint::LogicalPosition::new(150.0, 70.0),
            delta_x: 0.0,
            delta_y: -160.0,
        });
    let before = popup.window().take_snapshot().unwrap();
    update(&source, ExtractionState::Finished(Some(long.otp.clone()))).unwrap();
    application::dispatch();
    let after = popup.window().take_snapshot().unwrap();
    let scale = popup.window().scale_factor();
    let pixel = |n: f32| (n * scale).round() as usize;
    let width = before.width() as usize;
    let before_row = pixel(50.0) * width;
    let after_row = pixel(94.0) * width;
    let comparison = pixel(90.0) * width;
    assert_eq!(
        before.as_slice()[before_row..before_row + comparison],
        after.as_slice()[after_row..after_row + comparison]
    );
    assert_eq!(super::extent(super::bounds(&popup)), super::extent(bounds));
    popup
        .window()
        .dispatch_event(slint::platform::WindowEvent::PointerScrolled {
            position: slint::LogicalPosition::new(150.0, 110.0),
            delta_x: 0.0,
            delta_y: 3000.0,
        });
    gallery::check_popup(popup.window(), "sms-long", 240);
    gallery::check_body_only_scroll(popup.window(), 94.0, "sms-long-body-scrolled");
    popup.invoke_dismiss();
}

async fn check_reveal_motion(inbox: &Arc<Mutex<Inbox>>, sample: &gallery::Sample) {
    let (id, source) = queue(inbox, "我的设备", &sample.sms);
    until(Duration::from_secs(2), || popup_count() == 1).await;
    let popup = window(id);
    platform::set_animation_preference_override(Some(true));
    crate::ui::update_motion();
    update(&source, ExtractionState::Pending).unwrap();
    application::dispatch();
    let pulsing_dots = popup.window().take_snapshot().unwrap();
    super::pause(400).await;
    assert!(pulsing_dots.as_slice() != popup.window().take_snapshot().unwrap().as_slice());
    super::TIME.set(Some(Instant::now()));
    let before = super::bounds(&popup);
    update(&source, ExtractionState::Finished(Some(sample.otp.clone()))).unwrap();
    application::dispatch();
    assert_eq!(popup.get_row_progress(), 0.0);
    super::advance(40);
    assert_eq!(popup.get_row_progress(), 0.0);
    super::advance(60);
    assert!(popup.get_row_progress() > 0.0 && popup.get_row_progress() < 1.0);
    assert!(popup.get_status_opacity() > 0.0 && popup.get_code_progress() > 0.0);
    assert_eq!(popup.get_copy_progress(), 0.0);
    super::pause(30).await;
    assert_eq!(super::bounds(&popup).bottom, before.bottom);
    gallery::capture(popup.window(), "sms-motion-100");
    super::advance(150);
    assert_eq!(popup.get_status_opacity(), 0.0);
    assert!(popup.get_copy_progress() > 0.0 && popup.get_copy_progress() < 1.0);
    super::pause(30).await;
    assert_eq!(super::bounds(&popup).bottom, before.bottom);
    gallery::capture(popup.window(), "sms-motion-250");
    super::advance(90);
    assert_eq!(popup.get_row_progress(), 1.0);
    super::advance(20);
    assert_eq!(popup.get_code_progress(), 1.0);
    super::advance(10);
    assert_eq!(popup.get_copy_progress(), 1.0);
    until(Duration::from_secs(2), || {
        super::bounds(&popup).top < before.top
    })
    .await;
    assert_eq!(super::bounds(&popup).bottom, before.bottom);
    gallery::check_popup(popup.window(), "sms-motion-final", 176);
    platform::set_animation_preference_override(Some(false));
    crate::ui::update_motion();
    popup.invoke_dismiss();
    super::TIME.set(None);
}

async fn check_live_copy(inbox: &Arc<Mutex<Inbox>>) {
    let samples = gallery::samples();
    let long = samples
        .iter()
        .find(|sample| sample.key == "sms-long-code")
        .unwrap();
    let (id, source) = queue(inbox, "我的设备", &long.sms);
    let (other_id, other) = queue(inbox, "Phone", "Other SMS");
    until(Duration::from_secs(2), || popup_count() == 2).await;
    let popup = window(id);
    update(&source, ExtractionState::Finished(Some(long.otp.clone()))).unwrap();
    update(&other, ExtractionState::Finished(Some("AB07".into()))).unwrap();
    application::dispatch();
    until(Duration::from_secs(2), || {
        popup
            .window()
            .size()
            .to_logical(popup.window().scale_factor())
            .height
            >= 175.0
    })
    .await;
    gallery::check_popup(popup.window(), "sms-long-code", 176);
    popup.invoke_copy_code();
    assert_eq!(
        platform::read_unicode_clipboard().unwrap().as_deref(),
        Some(long.otp.as_str())
    );
    assert_eq!(source.closed(), Some(PopupClose::Dismissed));
    assert!(!popup.window().is_visible() && popup.get_otp().is_empty());
    let survivor = window(other_id);
    assert!(survivor.window().is_visible());
    let (opened, ready) = std::sync::mpsc::channel();
    let (release, released) = std::sync::mpsc::channel();
    std::thread::scope(|scope| {
        scope.spawn(move || {
            use windows_sys::Win32::System::DataExchange::{CloseClipboard, OpenClipboard};
            // SAFETY: this thread holds the clipboard without modifying its contents.
            unsafe {
                let busy = OpenClipboard(std::ptr::null_mut()) != 0;
                opened.send(busy).unwrap();
                if busy {
                    let _ = released.recv();
                    CloseClipboard();
                }
            }
        });
        assert!(ready.recv().unwrap());
        survivor.invoke_copy_code();
        release.send(()).unwrap();
    });
    assert_eq!(other.closed(), Some(PopupClose::Dismissed));
    assert!(!survivor.window().is_visible());
    assert_eq!(
        platform::read_unicode_clipboard().unwrap().as_deref(),
        Some(long.otp.as_str())
    );
}
