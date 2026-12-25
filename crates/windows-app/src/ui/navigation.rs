use std::{
    cell::RefCell,
    time::{Duration, Instant},
};

use i_slint_core::window::WindowInner;
use slint::{ComponentHandle, PlatformError, Timer, TimerMode, winit_030::WinitWindowAccessor};
use windows_sys::Win32::Foundation::RECT;

use super::{ReceiverPage, ReceiverWindow, platform, settings};
use platform::window_geometry::{place, resize_target};

#[cfg(all(test, debug_assertions))]
mod tests;

const FRAME: Duration = Duration::from_millis(16);
const FADE: Duration = Duration::from_millis(64);
const RESIZE: Duration = Duration::from_millis(144);

thread_local! {
    static TIMER: Timer = Timer::default();
    static TRANSITION: RefCell<Option<Transition>> = const { RefCell::new(None) };
}

enum Phase {
    Out(f32),
    Resize,
    In,
}

struct Transition {
    from: RECT,
    to: RECT,
    phase: Phase,
    started: Instant,
}

pub(super) fn show_page(window: &ReceiverWindow, page: ReceiverPage) -> Result<(), PlatformError> {
    window.window().with_winit_window(|native| {
        if native.is_minimized() == Some(true) {
            native.set_minimized(false);
        }
    });
    if window.get_page() != page {
        navigate(window, page);
    }
    if !window.window().is_visible() {
        window.show()?;
    }
    platform::configure_host_chrome(window.window(), page == ReceiverPage::Devices);
    platform::configure_taskbar(window.window());
    window
        .window()
        .with_winit_window(|native| native.focus_window());
    Ok(())
}

fn navigate(window: &ReceiverWindow, page: ReceiverPage) {
    let previous = window.get_page();
    let inner = WindowInner::from_pub(window.window());
    inner.close_all_popups();
    let previous_size = window.invoke_page_size(previous);
    let size = window.invoke_page_size(page);
    let interrupted = TRANSITION.take().is_some();
    let placement = (interrupted || previous_size != size)
        .then(|| resize_target(window.window(), size.width, size.height))
        .flatten();
    let animation = placement.filter(|&(from, to)| {
        window.window().is_visible()
            && platform::animations_enabled()
            && rect_coordinates(from) != rect_coordinates(to)
    });
    let show_outgoing = !window.get_hold_size() || window.get_show_outgoing();
    if placement.is_some() {
        if !window.get_hold_size() {
            window.set_outgoing_page(previous);
            window.set_outgoing_ai_page(window.get_ai_page());
        }
        window.set_hold_size(true);
    }
    window.set_show_outgoing(animation.is_some() && show_outgoing);
    if previous == ReceiverPage::Settings {
        settings::leave(window);
    }
    window.set_page(page);
    window.invoke_reset_focus();
    if let Some((from, to)) = animation {
        let phase = if show_outgoing {
            Phase::Out(window.get_content_opacity())
        } else {
            Phase::Resize
        };
        start(window, from, to, phase);
        return;
    }
    if let Some((_, to)) = placement {
        place(window.window(), to);
    }
    settle(window);
}

fn start(window: &ReceiverWindow, from: RECT, to: RECT, phase: Phase) {
    TRANSITION.replace(Some(Transition {
        from,
        to,
        phase,
        started: Instant::now(),
    }));
    let weak = window.as_weak();
    TIMER.with(|timer| {
        timer.start(TimerMode::Repeated, FRAME, move || {
            let Some(window) = weak.upgrade() else {
                TRANSITION.take();
                TIMER.with(Timer::stop);
                return;
            };
            let Some(mut motion) = TRANSITION.take() else {
                return;
            };
            if motion.tick(&window) {
                TRANSITION.replace(Some(motion));
            } else {
                settle(&window);
            }
        });
    });
}

pub(super) fn finish(window: &ReceiverWindow) {
    if let Some(motion) = TRANSITION.take() {
        if window.get_hold_size() {
            window.set_content_opacity(0.);
            window.set_show_outgoing(false);
            place(window.window(), motion.to);
        }
        settle(window);
    }
}

fn settle(window: &ReceiverWindow) {
    TIMER.with(Timer::stop);
    window.set_show_outgoing(false);
    window.set_hold_size(false);
    window.set_content_opacity(1.);
    WindowInner::from_pub(window.window()).update_window_properties();
}

impl Transition {
    fn tick(&mut self, window: &ReceiverWindow) -> bool {
        let now = Instant::now();
        let duration = match self.phase {
            Phase::Resize => RESIZE,
            Phase::Out(_) | Phase::In => FADE,
        };
        let progress =
            (now.duration_since(self.started).as_secs_f32() / duration.as_secs_f32()).min(1.);
        match self.phase {
            Phase::Out(opacity) => {
                window.set_content_opacity(opacity * (1. - progress));
                if progress == 1. {
                    window.set_show_outgoing(false);
                    self.phase = Phase::Resize;
                    self.started = now;
                }
            }
            Phase::Resize => {
                // All four edges use the same eased progress, including any work-area correction.
                let eased = 1. - (1. - progress).powi(3);
                let frame = interpolate(self.from, self.to, eased);
                if !place(window.window(), frame) {
                    return false;
                }
                if rect_coordinates(frame) == rect_coordinates(self.to) {
                    window.set_hold_size(false);
                    self.phase = Phase::In;
                    self.started = now;
                }
            }
            Phase::In => {
                window.set_content_opacity(progress);
                return progress < 1.;
            }
        }
        true
    }
}

fn rect_coordinates(rect: RECT) -> [i32; 4] {
    [rect.left, rect.top, rect.right, rect.bottom]
}

fn interpolate(from: RECT, to: RECT, progress: f32) -> RECT {
    let lerp = |start, end| start + ((end - start) as f32 * progress).round() as i32;
    RECT {
        left: lerp(from.left, to.left),
        top: lerp(from.top, to.top),
        right: lerp(from.right, to.right),
        bottom: lerp(from.bottom, to.bottom),
    }
}
