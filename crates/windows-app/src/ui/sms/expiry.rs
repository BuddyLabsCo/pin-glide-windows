use std::time::{Duration, Instant};

use slint::{Timer, TimerMode};

use super::{PopupClose, STACK, dismiss};

const MAX_INTERVAL: Duration = Duration::from_secs(30 * 24 * 60 * 60);

pub(super) fn start(timer: &Timer, id: u64) {
    if let Some(seconds) = crate::ui::settings::popup_duration_seconds() {
        arm(timer, id, Instant::now(), Duration::from_secs(seconds));
    }
}

fn arm(timer: &Timer, id: u64, started: Instant, duration: Duration) {
    let remaining = duration.saturating_sub(started.elapsed());
    let cap = MAX_INTERVAL;
    #[cfg(test)]
    let cap = super::tests::EXPIRY_INTERVAL.get().unwrap_or(cap);
    timer.start(TimerMode::SingleShot, remaining.min(cap), move || {
        if started.elapsed() >= duration {
            dismiss(id, PopupClose::Expired);
        } else {
            STACK.with_borrow(|stack| {
                if let Some(popup) = stack.visible.get(&id) {
                    arm(&popup.expiry, id, started, duration);
                }
            });
        }
    });
}
