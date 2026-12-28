use i_slint_core::animations::{EasingCurve, easing_curve};
#[cfg(any(test, feature = "test-support"))]
use receiver_core::Arrival;
use receiver_core::{ExtractionState, PopupUpdate, Sms};
use slint::{
    CloseRequestResponse, ComponentHandle, PlatformError, Timer, winit_030::WinitWindowAccessor,
};
use std::time::Instant;
use windows_sys::Win32::Foundation::HWND;

use crate::{SmsWindow, platform, service::ReceivedSms};

use super::{
    LayoutMotion, Popup, PopupClose, PopupSource, STACK, WorkArea, clear, dismiss, expiry, layout,
    now,
};

#[derive(Clone, Copy)]
struct PopupDisplay {
    order: u64,
    epoch: Option<u64>,
    display_number: i32,
}

#[cfg(feature = "test-support")]
pub(crate) fn receive(message: ReceivedSms) {
    let _ = slint::invoke_from_event_loop(move || show_original(message));
}

pub(crate) fn show_original(message: ReceivedSms) {
    let identity = PopupDisplay {
        order: message.original.arrival.order,
        epoch: message.display_epoch,
        display_number: crate::ui::settings::display::saved_number(),
    };
    let order = identity.order;
    let pending = layout::PendingArrival::new(order);
    let source = message.source.clone();
    STACK.with_borrow_mut(|stack| stack.displaying.insert(order, None));
    let display = async move {
        let result = show_sms_for_session(
            Sms {
                body: message.original.body,
                otp: message.otp,
            },
            message.sender_name,
            platform::chinese(),
            identity,
            Some(message.source),
            pending,
        )
        .await;
        let buffered = STACK.with_borrow_mut(|stack| stack.displaying.remove(&order).flatten());
        let shown = result.as_ref().is_ok_and(Option::is_some);
        #[cfg(test)]
        super::tests::DISPLAYS.with_borrow_mut(|results| results.insert(order, shown));
        if shown {
            if let Some(update) = buffered {
                show_update(update);
            }
        } else if source.is_active() {
            report_undisplayed(identity);
        }
        result
    };
    if slint::spawn_local(display).is_err() {
        STACK.with_borrow_mut(|stack| stack.displaying.remove(&order));
        report_undisplayed(identity);
    }
}

fn report_undisplayed(identity: PopupDisplay) {
    if let Some(core) = crate::application::current_core() {
        let reason = if !platform::without_ui() && platform::popup_epoch() != identity.epoch {
            PopupClose::Locked
        } else {
            PopupClose::Evicted
        };
        let _ = core.commands.submit(receiver_core::Command::PopupClosed {
            order: identity.order,
            reason,
        });
    }
}

pub(super) fn eligible(epoch: u64, source: Option<&PopupSource>) -> bool {
    platform::popup_epoch() == Some(epoch) && source.is_none_or(PopupSource::is_active)
}

pub(crate) fn show_update(update: PopupUpdate) {
    if !update.is_current() || platform::popup_epoch().is_none() {
        return;
    }
    let order = update.source.order();
    STACK.with_borrow_mut(|stack| {
        if let Some(buffered) = stack.displaying.get_mut(&order)
            && !matches!(buffered, Some(update) if matches!(update.state, ExtractionState::Finished(_)))
        {
            *buffered = Some(update);
        } else if let Some(popup) = stack.visible.get_mut(&order)
            && !popup.finished
            && popup.source.as_ref().is_some_and(PopupSource::is_active)
        {
            let animate = platform::animations_enabled();
            let mut row_changed = false;
            match update.state {
                ExtractionState::Pending => popup.window.set_extracting(true),
                ExtractionState::Finished(code) => {
                    popup.finished = true;
                    if let Some(code) = code.filter(|code| !code.is_empty()) {
                        if popup.window.get_extracting() && animate {
                            let started = now();
                            popup.reveal = Some(started);
                            popup.tick_reveal(started, animate);
                        }
                        popup.window.set_otp(code.into());
                        row_changed = true;
                    }
                    popup.window.set_extracting(false);
                }
            }
            if row_changed {
                let _ = stack.layout(LayoutMotion::for_resize(animate), now());
            }
            stack.schedule_frame(animate);
        }
    });
}

impl Popup {
    pub(super) fn tick_reveal(&mut self, now: Instant, animate: bool) {
        let Some(started) = self.reveal else { return };
        let millis = if animate {
            now.saturating_duration_since(started).as_secs_f32() * 1000.0
        } else {
            370.0
        };
        let progress = |delay: f32, duration: f32, curve| {
            easing_curve(&curve, ((millis - delay) / duration).clamp(0.0, 1.0))
        };
        let reveal = EasingCurve::CubicBezier([0.22, 1.0, 0.36, 1.0]);
        self.window.set_status_opacity(
            1.0 - progress(0.0, 110.0, EasingCurve::CubicBezier([0.0, 0.0, 0.58, 1.0])),
        );
        self.window.set_row_progress(progress(40.0, 300.0, reveal));
        self.window.set_code_progress(progress(80.0, 280.0, reveal));
        self.window
            .set_copy_progress(progress(150.0, 220.0, reveal));
        if millis >= 370.0 {
            self.reveal = None;
        }
    }
}

pub(super) fn bind_actions(window: &SmsWindow, owner: HWND, id: u64) {
    window.on_dismiss(move || dismiss(id, PopupClose::Dismissed));
    window.window().on_close_requested(move || {
        let _ = slint::invoke_from_event_loop(move || dismiss(id, PopupClose::Dismissed));
        CloseRequestResponse::KeepWindowShown
    });
    window.on_copy_code(move || {
        if let Some(epoch) = platform::unlocked_epoch() {
            let popup_code = || {
                STACK.with_borrow(|stack| {
                    let popup = stack.visible.get(&id)?;
                    popup
                        .source
                        .as_ref()
                        .is_none_or(PopupSource::is_active)
                        .then(|| popup.window.get_otp())
                })
            };
            if let Some(otp) = popup_code().filter(|otp| !otp.is_empty()) {
                platform::write_unicode_clipboard(owner, &otp, epoch, || {
                    popup_code().as_ref() == Some(&otp)
                });
            }
        }
        dismiss(id, PopupClose::Dismissed);
    });
}

pub(in crate::ui) fn close_invalid() {
    STACK.with_borrow_mut(|stack| {
        stack.pending_changed.notify_waiters();
        let before = stack.visible.len();
        let retain = |popup: &Popup| {
            if popup.source.as_ref().is_none_or(PopupSource::is_paired) {
                return true;
            }
            popup.expiry.stop();
            clear(&popup.window);
            false
        };
        stack.visible.retain(|_, popup| retain(popup));
        stack.leaving.retain(retain);
        let animate = platform::animations_enabled();
        if before != stack.visible.len() {
            let _ = stack.layout(LayoutMotion::for_stack(animate), now());
        }
        stack.schedule_frame(animate);
    });
}

#[cfg(any(test, feature = "test-support"))]
pub async fn show_sms(
    sms: Sms,
    sender_name: String,
    chinese: bool,
) -> Result<Option<SmsWindow>, PlatformError> {
    let arrival = Arrival::capture(platform::popup_epoch());
    show_sms_for_session(
        sms,
        sender_name,
        chinese,
        PopupDisplay {
            order: arrival.order,
            epoch: arrival.unlocked_epoch,
            display_number: crate::ui::settings::display::saved_number(),
        },
        None,
        layout::PendingArrival::new(arrival.order),
    )
    .await
}

async fn show_sms_for_session(
    sms: Sms,
    sender_name: String,
    chinese: bool,
    identity: PopupDisplay,
    source: Option<PopupSource>,
    pending: layout::PendingArrival,
) -> Result<Option<SmsWindow>, PlatformError> {
    let Some(epoch) = identity.epoch else {
        return Ok(None);
    };
    let id = identity.order;
    let eligible = || pending.is_current() && eligible(epoch, source.as_ref());
    if !eligible() {
        return Ok(None);
    }
    let window = platform::new_popup()?;
    window.set_chinese(chinese);
    let native = window.window().winit_window().await?;
    if !eligible() {
        return Ok(None);
    }
    window.set_otp(sms.otp.into());
    window.set_sms(sms.body.into());
    window.set_sender_name(sender_name.into());
    let native_error = |error| {
        PlatformError::OtherError(format!("Could not configure the SMS popup: {error}").into())
    };
    let owner = platform::prepare_popup(&native).map_err(native_error)?;
    let Some(active) = pending.layout(eligible).await else {
        return Ok(None);
    };
    let display = platform::displays::resolve(&active, identity.display_number)
        .ok_or_else(|| native_error(std::io::Error::other("No active work area")))?;
    WorkArea::for_display(display).constrain(&window);
    platform::position_popup(owner, layout::entry_position(display)).map_err(native_error)?;
    window.show()?;
    if !eligible() {
        clear(&window);
        return Ok(None);
    }

    bind_actions(&window, owner, id);
    let animate = platform::animations_enabled();
    window.set_motion_enabled(animate);
    let visible = STACK.with_borrow_mut(|stack| {
        if let Some((_, previous)) = stack.visible.range(..id).next_back()
            && let Err(error) = platform::order_popup(owner, previous.hwnd)
        {
            clear(&window);
            return Err(native_error(error));
        }
        stack.visible.insert(
            id,
            Popup {
                window: window.clone_strong(),
                source,
                hwnd: owner,
                display: display.id,
                expiry: Timer::default(),
                motion: None,
                reveal: None,
                finished: !window.get_otp().is_empty(),
                size: [0; 2],
            },
        );
        let started = now();
        let motion = LayoutMotion::for_stack(animate);
        let result = stack.layout_arrival(&active, id, motion, started);
        if result.is_err() {
            stack.remove(id, PopupClose::Evicted, false, started);
            let _ = stack.layout(LayoutMotion::None, started);
        }
        stack.schedule_frame(animate);
        result.map_err(native_error)?;
        let Some(popup) = stack.visible.get(&id) else {
            return Ok(false);
        };
        expiry::start(&popup.expiry, id);
        Ok(true)
    })?;
    if visible {
        native.request_redraw();
    }
    Ok(visible.then_some(window))
}
