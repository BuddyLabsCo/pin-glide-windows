use std::{
    cell::Cell,
    rc::Rc,
    sync::{Arc, Mutex, mpsc},
};

use receiver_core::{
    Command,
    delivery::{ExtractionState, Inbox, PopupClose, PopupSource, PopupUpdate},
};
use slint::{ComponentHandle, LogicalPosition};
use windows_sys::Win32::{
    Foundation::HWND,
    System::DataExchange::{GetClipboardSequenceNumber, GetOpenClipboardWindow},
};

use super::original::{queue, window};
use super::{Duration, Instant, gallery, platform, popup_count, until};
use crate::application;

fn update(source: &PopupSource, state: ExtractionState) -> std::io::Result<()> {
    application::current_core()
        .unwrap()
        .commands
        .submit(Command::PopupUpdate(PopupUpdate {
            source: source.clone(),
            state,
        }))
}

pub(super) async fn check_live_extraction(
    inbox: &Arc<Mutex<Inbox>>,
    settings: &crate::SettingsWindow,
) {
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

    check_racing_result(inbox, sample).await;
    check_owned_cancellation(inbox).await;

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
    check_overlapping_reveal(inbox, sample).await;
}

async fn check_racing_result(inbox: &Arc<Mutex<Inbox>>, sample: &gallery::Sample) {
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
}

fn controlled_result(source: PopupSource) -> (mpsc::Sender<String>, Rc<Cell<Option<PopupClose>>>) {
    let (complete, result) = mpsc::channel();
    let canceled = Rc::new(Cell::new(None));
    let observed = canceled.clone();
    slint::spawn_local(async move {
        update(&source, ExtractionState::Pending).unwrap();
        loop {
            if let Some(reason) = source.closed() {
                observed.set(Some(reason));
                return;
            }
            match result.try_recv() {
                Ok(code) => {
                    update(&source, ExtractionState::Finished(Some(code))).unwrap();
                    return;
                }
                Err(mpsc::TryRecvError::Empty) => super::pause(10).await,
                Err(mpsc::TryRecvError::Disconnected) => return,
            }
        }
    })
    .unwrap();
    (complete, canceled)
}

async fn check_owned_cancellation(inbox: &Arc<Mutex<Inbox>>) {
    let (first, source) = queue(inbox, "Phone", "First synthetic SMS");
    let (second, other) = queue(inbox, "Phone", "Second synthetic SMS");
    let (complete_first, canceled_first) = controlled_result(source);
    let (complete_second, canceled_second) = controlled_result(other);
    until(Duration::from_secs(2), || {
        popup_count() == 2 && window(first).get_extracting() && window(second).get_extracting()
    })
    .await;
    window(first).invoke_dismiss();
    until(Duration::from_secs(2), || canceled_first.get().is_some()).await;
    assert_eq!(canceled_first.get(), Some(PopupClose::Dismissed));
    assert!(
        complete_first.send("1111".into()).is_err(),
        "dismissed work still accepts completion"
    );
    assert_eq!(
        application::current_core()
            .unwrap()
            .popup_close_submissions(first),
        1
    );
    assert_eq!(canceled_second.get(), None);
    assert!(window(second).get_extracting());
    complete_second.send("AB07".into()).unwrap();
    until(Duration::from_secs(2), || {
        window(second).get_otp() == "AB07"
    })
    .await;
    assert_eq!(popup_count(), 1);
    window(second).invoke_dismiss();
}

async fn check_live_scroll(inbox: &Arc<Mutex<Inbox>>, long: &gallery::Sample) {
    let (id, source) = queue(inbox, "我的设备", &long.sms);
    until(Duration::from_secs(2), || popup_count() == 1).await;
    let popup = window(id);
    update(&source, ExtractionState::Pending).unwrap();
    application::dispatch();
    let bounds = super::bounds(&popup);
    let initial = popup.window().take_snapshot().unwrap();
    popup
        .window()
        .dispatch_event(slint::platform::WindowEvent::PointerScrolled {
            position: slint::LogicalPosition::new(150.0, 70.0),
            delta_x: 0.0,
            delta_y: -160.0,
        });
    let before = popup.window().take_snapshot().unwrap();
    let scale = popup.window().scale_factor();
    let pixel = |n: f32| (n * scale).round() as usize;
    let width = before.width() as usize;
    assert!(
        gallery::text_region_changed(&initial, &before, scale, pixel(50.0)..pixel(140.0)),
        "pending SMS did not scroll"
    );
    update(&source, ExtractionState::Finished(Some(long.otp.clone()))).unwrap();
    application::dispatch();
    let after = popup.window().take_snapshot().unwrap();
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

pub(super) async fn check_live_one_line(
    inbox: &Arc<Mutex<Inbox>>,
    long: &gallery::Sample,
    scale: f32,
) {
    let area = super::fixture_area(156.0, scale);
    super::WORK_AREA.set(Some(area));
    for animate in [false, true] {
        let (id, source) = queue(inbox, "我的设备", &long.sms);
        until(Duration::from_secs(2), || popup_count() == 1).await;
        let popup = window(id);
        gallery::check_popup(popup.window(), "sms-live-short-original", 132);
        platform::set_animation_preference_override(Some(animate));
        crate::ui::update_motion();
        super::TIME.set(Some(Instant::now()));
        update(&source, ExtractionState::Pending).unwrap();
        application::dispatch();
        update(&source, ExtractionState::Finished(Some(long.otp.clone()))).unwrap();
        application::dispatch();
        if animate {
            super::advance(100);
            until(Duration::from_secs(2), || {
                popup.window().size().to_logical(scale).height + 1.0 >= popup.get_one_line_height()
            })
            .await;
            super::advance(270);
        }
        until(Duration::from_secs(2), || {
            let bounds = super::bounds(&popup);
            (popup.window().size().to_logical(scale).height - 154.0).abs() <= 1.0
                && ((bounds.top - area.edges[1]) - (area.edges[3] - bounds.bottom)).abs() <= 1
        })
        .await;
        gallery::check_popup(popup.window(), "sms-live-one-line-code", 154);
        gallery::check_body_only_scroll(
            popup.window(),
            94.0,
            if animate {
                "sms-live-one-line-animated-scrolled"
            } else {
                "sms-live-one-line-immediate-scrolled"
            },
        );
        platform::set_animation_preference_override(Some(false));
        crate::ui::update_motion();
        popup.invoke_dismiss();
        super::TIME.set(None);
    }
    super::WORK_AREA.set(None);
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

async fn check_overlapping_reveal(inbox: &Arc<Mutex<Inbox>>, sample: &gallery::Sample) {
    let (id, source) = queue(inbox, "Phone", &sample.sms);
    until(Duration::from_secs(2), || popup_count() == 1).await;
    let lower = window(id);
    platform::set_animation_preference_override(Some(true));
    crate::ui::update_motion();
    super::TIME.set(Some(Instant::now()));
    update(&source, ExtractionState::Pending).unwrap();
    application::dispatch();
    update(&source, ExtractionState::Finished(Some(sample.otp.clone()))).unwrap();
    application::dispatch();
    super::advance(100);
    super::pause(30).await;
    let lower_top = super::bounds(&lower).top;
    let (incoming, _) = queue(inbox, "Phone", "Entering during reveal");
    until(Duration::from_secs(2), || popup_count() == 2).await;
    let upper = window(incoming);
    let area = super::STACK.with_borrow(|stack| stack.area.unwrap());
    let gap = (8.0 * area.scale).round() as i32;
    assert_eq!(super::alpha(&upper), 0);
    let entrance = super::bounds(&upper);
    let draws = super::DRAWS.get();
    super::advance(super::SAMPLE_TIME);
    assert_eq!(super::DRAWS.get() - draws, 2, "one draw per visible popup");
    until(Duration::from_secs(2), || {
        super::bounds(&lower).top < lower_top
            && super::bounds(&upper).bottom == super::bounds(&lower).top - gap
    })
    .await;
    assert_eq!(super::alpha(&upper), 133);
    assert_eq!(
        super::bounds(&upper).right,
        entrance.right - (area.margin() as f32 * super::FADE_AT_SAMPLE).round() as i32
    );
    super::advance(115);
    assert_eq!(super::alpha(&upper), 255);
    assert_eq!(super::bounds(&upper).right, area.edges[2] - area.margin());
    platform::set_animation_preference_override(Some(false));
    crate::ui::update_motion();
    upper.invoke_dismiss();
    lower.invoke_dismiss();
    super::TIME.set(None);
    check_overflowing_reveal(inbox, sample, area.scale).await;
}

async fn check_overflowing_reveal(inbox: &Arc<Mutex<Inbox>>, sample: &gallery::Sample, scale: f32) {
    let area = super::fixture_area(300.0, scale);
    super::WORK_AREA.set(Some(area));
    let (id, source) = queue(inbox, "Phone", &sample.sms);
    until(Duration::from_secs(2), || popup_count() == 1).await;
    let lower = window(id);
    gallery::check_popup(lower.window(), "sms-overflow-reveal-original", 132);
    platform::set_animation_preference_override(Some(true));
    crate::ui::update_motion();
    super::TIME.set(Some(Instant::now()));
    update(&source, ExtractionState::Pending).unwrap();
    application::dispatch();
    update(&source, ExtractionState::Finished(Some(sample.otp.clone()))).unwrap();
    application::dispatch();
    let (incoming, _) = queue(inbox, "Phone", "Entering during reveal");
    until(Duration::from_secs(2), || popup_count() == 2).await;
    let upper = window(incoming);
    gallery::check_popup(upper.window(), "sms-overflow-reveal-incoming", 110);
    super::advance(40);
    assert_eq!(lower.get_row_progress(), 0.0);
    assert!(super::alpha(&upper) > 0 && super::alpha(&upper) < 255);
    let before = super::bounds(&upper);
    super::advance(60);
    until(Duration::from_secs(2), || source.closed().is_some()).await;
    assert_eq!(source.closed(), Some(PopupClose::Evicted));
    assert_eq!(popup_count(), 1);
    assert_eq!(super::bounds(&upper).top, before.top);
    let final_top = area.edges[3] - area.margin() - super::extent(before)[1];
    let distance = final_top - before.top;
    assert!(distance > 0);
    assert_eq!(super::alpha(&upper), 255);
    super::advance(super::SAMPLE_TIME);
    assert_eq!(
        super::bounds(&upper).top,
        before.top + (distance as f32 * super::SLIDE_AT_SAMPLE).round() as i32
    );
    super::advance(155);
    assert_eq!(super::bounds(&upper).top, final_top);
    assert_eq!(super::bounds(&upper).bottom, area.edges[3] - area.margin());
    assert!(!lower.window().is_visible());
    platform::set_animation_preference_override(Some(false));
    crate::ui::update_motion();
    upper.invoke_dismiss();
    super::TIME.set(None);
    super::WORK_AREA.set(None);
}

pub(super) async fn check_live_copy(inbox: &Arc<Mutex<Inbox>>, tray: HWND) {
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
    // SAFETY: querying the sequence number does not modify the clipboard.
    let sequence = unsafe { GetClipboardSequenceNumber() };
    gallery::click(popup.window(), LogicalPosition::new(318.0, 60.0));
    // SAFETY: same read-only query after the click.
    assert_ne!(unsafe { GetClipboardSequenceNumber() }, sequence);
    assert_eq!(
        platform::read_unicode_clipboard().unwrap().as_deref(),
        Some(long.otp.as_str())
    );
    assert_eq!(source.closed(), Some(PopupClose::Dismissed));
    assert!(!popup.window().is_visible() && popup.get_otp().is_empty());
    let survivor = window(other_id);
    assert!(survivor.window().is_visible());
    let (opened, ready) = std::sync::mpsc::channel();
    let busy_owner = tray as usize;
    // SAFETY: this only queries the current clipboard sequence.
    let sequence = unsafe { GetClipboardSequenceNumber() };
    std::thread::scope(|scope| {
        let (release, released) = std::sync::mpsc::channel();
        scope.spawn(move || {
            use windows_sys::Win32::System::DataExchange::{CloseClipboard, OpenClipboard};
            // SAFETY: the fixture owns the live tray HWND throughout this scope.
            unsafe {
                let busy = OpenClipboard(busy_owner as HWND) != 0;
                opened.send(busy).unwrap();
                if busy {
                    let _ = released.recv();
                    CloseClipboard();
                }
            }
        });
        assert!(ready.recv().unwrap());
        // SAFETY: these read-only queries verify the tray still holds the clipboard.
        assert_eq!(unsafe { GetOpenClipboardWindow() }, tray);
        gallery::click(survivor.window(), LogicalPosition::new(318.0, 60.0));
        assert_eq!(other.closed(), Some(PopupClose::Dismissed));
        // SAFETY: the sequence query is read-only while the tray holds the clipboard.
        assert_eq!(unsafe { GetClipboardSequenceNumber() }, sequence);
        release.send(()).unwrap();
    });
    assert!(!survivor.window().is_visible());
    assert_eq!(
        platform::read_unicode_clipboard().unwrap().as_deref(),
        Some(long.otp.as_str())
    );
}
