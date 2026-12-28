use std::{
    cell::RefCell,
    collections::{BTreeMap, BTreeSet},
    io,
    rc::Rc,
    time::{Duration, Instant},
};

use i_slint_core::animations::{EasingCurve, easing_curve};
use slint::{ComponentHandle, PhysicalPosition, Timer, TimerMode};
use windows_sys::Win32::Foundation::{HWND, RECT};

#[cfg(test)]
use receiver_core::Sms;
use receiver_core::{PopupClose, PopupUpdate};
#[cfg(test)]
use slint::winit_030::WinitWindowAccessor;

use crate::{SmsWindow, platform, platform::displays::DisplayId, service::PopupSource};

mod delivery;
pub(super) use delivery::close_invalid;
#[cfg(feature = "test-support")]
pub(crate) use delivery::receive;
#[cfg(any(test, feature = "test-support"))]
pub use delivery::show_sms;
pub(crate) use delivery::{show_original, show_update};
mod expiry;
mod layout;
#[cfg(test)]
mod tests;
#[cfg(test)]
pub(crate) use tests::popup_count;
#[cfg(all(test, debug_assertions))]
pub(super) use tests::{TimedPopup, alpha, bounds, until};

#[cfg(all(test, debug_assertions))]
pub(super) fn sample_motion_at(time: Option<Instant>) {
    tests::TIME.set(time);
    STACK.with_borrow_mut(|stack| stack.tick(true));
}

#[cfg(debug_assertions)]
#[doc(hidden)]
pub fn synthetic_popup_windows() -> Vec<(usize, SmsWindow)> {
    STACK.with_borrow(|stack| {
        stack
            .visible
            .values()
            .map(|popup| (popup.hwnd as usize, popup.window.clone_strong()))
            .collect()
    })
}

thread_local! {
    static STACK: RefCell<Stack> = RefCell::default();
}

const FADE_DURATION: Duration = Duration::from_millis(180);
const SLIDE_DURATION: Duration = Duration::from_millis(220);

#[derive(Clone, Copy)]
enum LayoutMotion {
    None,
    Resize,
    Stack,
}

impl LayoutMotion {
    fn for_stack(animate: bool) -> Self {
        if animate { Self::Stack } else { Self::None }
    }

    fn for_resize(animate: bool) -> Self {
        if animate { Self::Resize } else { Self::None }
    }

    fn exits(self) -> bool {
        !matches!(self, Self::None)
    }
}

#[derive(Default)]
struct Stack {
    visible: BTreeMap<u64, Popup>,
    displaying: BTreeMap<u64, Option<PopupUpdate>>,
    pending: BTreeSet<u64>,
    pending_changed: Rc<tokio::sync::Notify>,
    leaving: Vec<Popup>,
    animation: Timer,
    layout_retry: Timer,
    retry_stack_motion: bool,
    areas: BTreeMap<DisplayId, WorkArea>,
}

#[derive(Clone, Copy, PartialEq)]
struct WorkArea {
    edges: [i32; 4],
    scale: f32,
}

impl WorkArea {
    fn for_display(display: &platform::displays::Display) -> Self {
        Self {
            edges: display.work,
            scale: display.scale,
        }
    }

    fn margin(self) -> i32 {
        (12.0 * self.scale).round() as i32
    }

    fn popup_size(self, window: &SmsWindow) -> [i32; 2] {
        // The HWND can still have its source pixels until its DPI change is processed.
        [window.get_target_width(), window.get_target_height()]
            .map(|length| (length.ceil() * self.scale).round() as i32)
    }

    fn constrain(self, window: &SmsWindow) -> i32 {
        let width = (self.edges[2] - self.edges[0]).max(1);
        let margin = ((width - 1) / 2).min(self.margin());
        window.set_available_width(((width - 2 * margin) as f32 / self.scale).floor().max(1.0));
        let height = (self.edges[3] - self.edges[1]).max(1);
        let one_line = (window.get_one_line_height() * self.scale).ceil() as i32;
        let margin = ((height - one_line) / 2).clamp(0, self.margin());
        // Slint rounds a fractional window height up before scaling to native pixels.
        let available = (height - 2 * margin) as f32 / self.scale;
        window.set_available_height(available.floor().max(1.0));
        margin
    }
}

struct Popup {
    window: SmsWindow,
    source: Option<PopupSource>,
    hwnd: HWND,
    display: DisplayId,
    expiry: Timer,
    motion: Option<Motion>,
    reveal: Option<Instant>,
    finished: bool,
    size: [i32; 2],
}

fn extent(rect: RECT) -> [i32; 2] {
    [rect.right - rect.left, rect.bottom - rect.top]
}

#[derive(Clone, Copy)]
struct Frame {
    position: PhysicalPosition,
    alpha: u8,
}

struct Motion {
    from: Frame,
    to: Frame,
    started: Instant,
    duration: Duration,
}

impl Motion {
    fn retarget(&mut self, to: Frame) {
        self.from.position.x += to.position.x - self.to.position.x;
        self.from.position.y += to.position.y - self.to.position.y;
        self.to = to;
    }

    fn frame(&self, now: Instant) -> Option<Frame> {
        let fraction = now.duration_since(self.started).as_secs_f32() / self.duration.as_secs_f32();
        if fraction >= 1.0 {
            return None;
        }
        let progress = easing_curve(&EasingCurve::CubicBezier([0.0, 0.0, 0.58, 1.0]), fraction);
        let mix = |from: f32, to: f32| (from + (to - from) * progress).round();
        Some(Frame {
            position: PhysicalPosition::new(
                mix(self.from.position.x as f32, self.to.position.x as f32) as i32,
                mix(self.from.position.y as f32, self.to.position.y as f32) as i32,
            ),
            alpha: mix(f32::from(self.from.alpha), f32::from(self.to.alpha)) as u8,
        })
    }
}

fn now() -> Instant {
    #[cfg(test)]
    if let Some(time) = tests::TIME.get() {
        return time;
    }
    Instant::now()
}

impl Popup {
    fn draw(&self, frame: Frame) -> io::Result<()> {
        #[cfg(test)]
        if tests::FAIL_DRAW.get() == Some(self.hwnd) {
            return Err(io::Error::other("injected window update failure"));
        }
        #[cfg(test)]
        tests::DRAWS.set(tests::DRAWS.get() + 1);
        platform::position_popup(self.hwnd, frame.position)?;
        platform::fade_popup(self.hwnd, frame.alpha)
    }

    fn start_motion(&mut self, motion: Motion) -> io::Result<()> {
        self.draw(motion.from)?;
        self.motion = Some(motion);
        Ok(())
    }
}

impl Stack {
    fn remove(&mut self, id: u64, reason: PopupClose, animate: bool, started: Instant) -> bool {
        let Some(mut popup) = self.visible.remove(&id) else {
            return false;
        };
        #[cfg(test)]
        tests::REMOVALS.with_borrow_mut(|times| times.insert(id, Instant::now()));
        popup.expiry.stop();
        if popup.source.is_some()
            && let Some(core) = crate::application::current_core()
        {
            let _ = core
                .commands
                .submit(receiver_core::Command::PopupClosed { order: id, reason });
        }
        if animate && start_exit(&mut popup, started).is_ok() {
            self.leaving.push(popup);
        } else {
            clear(&popup.window);
        }
        true
    }

    fn tick(&mut self, animate: bool) {
        let now = now();
        let revealing = self.visible.values().any(|popup| popup.reveal.is_some());
        for popup in self.visible.values_mut() {
            popup.window.set_motion_enabled(animate);
            popup.tick_reveal(now, animate);
            if !revealing && let Some(motion) = popup.motion.take() {
                if let Some(frame) = animate.then(|| motion.frame(now)).flatten() {
                    let _ = popup.draw(frame);
                    popup.motion = Some(motion);
                } else {
                    let _ = popup.draw(motion.to);
                }
            }
        }
        self.leaving.retain(|popup| {
            if let Some(frame) = animate.then(|| popup.motion.as_ref()?.frame(now)).flatten()
                && popup.draw(frame).is_ok()
            {
                return true;
            }
            clear(&popup.window);
            false
        });
        if revealing {
            let _ = self.layout(LayoutMotion::for_resize(animate), now);
        }
        if !self.needs_frames() {
            self.animation.stop();
        }
    }

    fn needs_frames(&self) -> bool {
        !self.leaving.is_empty()
            || self
                .visible
                .values()
                .any(|popup| popup.motion.is_some() || popup.reveal.is_some())
    }

    fn schedule_frame(&mut self, animate: bool) {
        if !animate {
            self.tick(false);
        } else if !self.animation.running() && self.needs_frames() {
            self.animation
                .start(TimerMode::Repeated, Duration::from_millis(16), || {
                    STACK.with_borrow_mut(|stack| stack.tick(true));
                });
        }
    }
}

fn start_exit(popup: &mut Popup, started: Instant) -> io::Result<()> {
    let bounds = platform::window_bounds(popup.hwnd)?;
    let offset = (12.0 * popup.window.window().scale_factor()).round() as i32;
    platform::prepare_popup_exit(popup.hwnd)?;
    let from = Frame {
        position: PhysicalPosition::new(bounds.left, bounds.top),
        alpha: 255,
    };
    let to = Frame {
        position: PhysicalPosition::new(bounds.left + offset, bounds.top),
        alpha: 0,
    };
    popup.start_motion(Motion {
        from,
        to,
        started,
        duration: FADE_DURATION,
    })
}

fn dismiss(id: u64, reason: PopupClose) {
    let animate = platform::animations_enabled();
    STACK.with_borrow_mut(|stack| {
        let started = now();
        if stack.remove(id, reason, animate, started) {
            let motion = LayoutMotion::for_stack(animate);
            let _ = stack.layout(motion, started);
            stack.schedule_frame(animate);
        }
    });
}

pub(super) use layout::refresh_layout;

pub(super) fn update_language(chinese: bool) {
    STACK.with_borrow(|stack| {
        for popup in stack.visible.values().chain(&stack.leaving) {
            popup.window.set_chinese(chinese);
        }
    });
}

pub(super) fn close_all() {
    let stack = STACK.take();
    stack.pending_changed.notify_waiters();
    for popup in stack.visible.into_values().chain(stack.leaving) {
        clear(&popup.window);
    }
}

fn clear(window: &SmsWindow) {
    let _ = window.hide();
    window.set_sms(Default::default());
    window.set_extracting(false);
    window.set_status_opacity(0.0);
    window.set_otp(Default::default());
    window.set_sender_name(Default::default());
}
