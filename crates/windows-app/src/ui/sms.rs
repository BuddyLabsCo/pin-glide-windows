use std::{
    cell::RefCell,
    collections::BTreeMap,
    io,
    time::{Duration, Instant},
};

use i_slint_core::animations::{EasingCurve, easing_curve};
use slint::{
    ComponentHandle, PhysicalPosition, PlatformError, Timer, TimerMode,
    winit_030::WinitWindowAccessor,
};
use windows_sys::Win32::Foundation::{HWND, RECT};

use receiver_core::delivery::{Arrival, PopupClose, Sms};

use crate::{SmsWindow, platform, service::PopupSource};

mod delivery;
pub(super) use delivery::close_invalid;
pub(crate) use delivery::{receive, show_original};
mod expiry;
#[cfg(test)]
mod tests;
#[cfg(test)]
pub(crate) use tests::popup_count;

thread_local! {
    static STACK: RefCell<Stack> = RefCell::default();
}

const FADE_DURATION: Duration = Duration::from_millis(180);
const SLIDE_DURATION: Duration = Duration::from_millis(220);

#[derive(Clone, Copy)]
enum LayoutMotion {
    None,
    Exit,
    Stack,
}

impl LayoutMotion {
    fn for_stack(animate: bool) -> Self {
        if animate { Self::Stack } else { Self::None }
    }

    fn exits(self) -> bool {
        !matches!(self, Self::None)
    }
}

#[derive(Default)]
struct Stack {
    visible: BTreeMap<u64, Popup>,
    leaving: Vec<Popup>,
    animation: Timer,
    area: Option<WorkArea>,
}

#[derive(Clone, Copy, PartialEq)]
struct WorkArea {
    edges: [i32; 4],
    scale: f32,
}

impl WorkArea {
    fn read(hwnd: HWND, window: &SmsWindow) -> io::Result<Self> {
        #[cfg(test)]
        if let Some(area) = tests::WORK_AREA.get() {
            return Ok(area);
        }
        let bounds = platform::popup_work_area(hwnd)?;
        Ok(Self {
            edges: [bounds.left, bounds.top, bounds.right, bounds.bottom],
            scale: window.window().scale_factor(),
        })
    }

    fn margin(self) -> i32 {
        (12.0 * self.scale).round() as i32
    }

    fn constrain(self, window: &SmsWindow) -> i32 {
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
    expiry: Timer,
    motion: Option<Motion>,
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
    fn layout(
        &mut self,
        incoming: Option<u64>,
        motion: LayoutMotion,
        started: Instant,
    ) -> io::Result<()> {
        let Some(anchor) = self.visible.first_key_value().map(|(_, popup)| popup) else {
            self.area = None;
            return Ok(());
        };
        let area = WorkArea::read(anchor.hwnd, &anchor.window)?;
        self.layout_in(area, incoming, motion, started)?;
        self.area = Some(area);
        Ok(())
    }

    fn layout_in(
        &mut self,
        area: WorkArea,
        incoming: Option<u64>,
        motion: LayoutMotion,
        started: Instant,
    ) -> io::Result<()> {
        let [_, top, right, work_bottom] = area.edges;
        let margin = area.margin();
        let gap = (8.0 * area.scale).round() as i32;
        let mut bounds = Vec::with_capacity(self.visible.len());
        let mut vertical_margin = margin;
        for (&id, popup) in &self.visible {
            // The newest popup determines the margins when only one can fit.
            vertical_margin = area.constrain(&popup.window);
            bounds.push((id, platform::popup_bounds(popup.hwnd)?));
        }
        let mut available = work_bottom - top - 2 * vertical_margin + gap;
        let fitting = bounds
            .iter()
            .rev()
            .take(5)
            .take_while(|(_, rect)| {
                available -= rect.bottom - rect.top + gap;
                available >= 0
            })
            .count()
            .max(1);
        let (evicted, retained) = bounds.split_at(bounds.len() - fitting);
        for &(id, _) in evicted {
            self.remove(
                id,
                PopupClose::Evicted,
                motion.exits() && Some(id) != incoming,
                started,
            );
        }

        let mut bottom = work_bottom - vertical_margin;
        for &(id, bounds) in retained {
            let popup = self.visible.get_mut(&id).unwrap();
            let [width, height] = extent(bounds);
            if popup.size != [width, height] {
                platform::round_popup(popup.hwnd, width, height, area.scale)?;
                popup.size = [width, height];
            }
            bottom -= height;
            let to = Frame {
                position: PhysicalPosition::new(right - margin - width, bottom),
                alpha: 255,
            };
            bottom -= gap;
            popup.motion = None;
            if matches!(motion, LayoutMotion::Stack) && Some(id) == incoming {
                popup.start_motion(Motion {
                    from: Frame {
                        position: PhysicalPosition::new(to.position.x + margin, to.position.y),
                        alpha: 0,
                    },
                    to,
                    started,
                    duration: FADE_DURATION,
                })?;
            } else if matches!(motion, LayoutMotion::Stack) && bounds.top != to.position.y {
                popup.start_motion(Motion {
                    from: Frame {
                        position: PhysicalPosition::new(to.position.x, bounds.top),
                        alpha: 255,
                    },
                    to,
                    started,
                    duration: SLIDE_DURATION,
                })?;
            } else {
                popup.draw(to)?;
            }
        }
        Ok(())
    }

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
        for popup in self.visible.values_mut() {
            if let Some(motion) = popup.motion.take() {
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
        if self.leaving.is_empty() && self.visible.values().all(|popup| popup.motion.is_none()) {
            self.animation.stop();
        }
    }

    fn schedule_frame(&mut self, animate: bool) {
        if !animate {
            self.tick(false);
        } else if !self.animation.running()
            && (!self.leaving.is_empty()
                || self.visible.values().any(|popup| popup.motion.is_some()))
        {
            self.animation
                .start(TimerMode::Repeated, Duration::from_millis(16), || {
                    STACK.with_borrow_mut(|stack| stack.tick(true));
                });
        }
    }
}

fn start_exit(popup: &mut Popup, started: Instant) -> io::Result<()> {
    let bounds = platform::popup_bounds(popup.hwnd)?;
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

pub async fn show_sms(
    sms: Sms,
    sender_name: String,
    chinese: bool,
) -> Result<Option<SmsWindow>, PlatformError> {
    let arrival = Arrival::capture(platform::popup_epoch());
    show_sms_for_session(sms, sender_name, chinese, arrival, None).await
}

async fn show_sms_for_session(
    sms: Sms,
    sender_name: String,
    chinese: bool,
    arrival: Arrival,
    source: Option<PopupSource>,
) -> Result<Option<SmsWindow>, PlatformError> {
    let Some(epoch) = arrival.unlocked_epoch else {
        return Ok(None);
    };
    let id = arrival.order;
    let eligible = || delivery::eligible(epoch, source.as_ref());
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
    if let Some(position) = STACK.with_borrow(|stack| {
        stack
            .visible
            .first_key_value()
            .map(|(_, popup)| popup.window.window().position())
    }) {
        platform::position_popup(owner, position).map_err(native_error)?;
    }
    WorkArea::read(owner, &window)
        .map_err(native_error)?
        .constrain(&window);
    window.show()?;
    if !eligible() {
        clear(&window);
        return Ok(None);
    }

    delivery::bind_actions(&window, owner, id);
    let animate = platform::animations_enabled();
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
                expiry: Timer::default(),
                motion: None,
                size: [0; 2],
            },
        );
        let started = now();
        let motion = LayoutMotion::for_stack(animate);
        let result = stack.layout(Some(id), motion, started);
        if result.is_err() {
            stack.remove(id, PopupClose::Evicted, false, started);
            let _ = stack.layout(None, LayoutMotion::None, started);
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

fn dismiss(id: u64, reason: PopupClose) {
    let animate = platform::animations_enabled();
    STACK.with_borrow_mut(|stack| {
        let started = now();
        if stack.remove(id, reason, animate, started) {
            let motion = LayoutMotion::for_stack(animate);
            let _ = stack.layout(None, motion, started);
            stack.schedule_frame(animate);
        }
    });
}

pub(super) fn refresh_layout(resized: bool) {
    let animate = platform::animations_enabled();
    STACK.with_borrow_mut(|stack| {
        let area = stack
            .visible
            .first_key_value()
            .and_then(|(_, anchor)| WorkArea::read(anchor.hwnd, &anchor.window).ok());
        let size_changed = resized
            && stack.visible.values().any(|popup| {
                platform::popup_bounds(popup.hwnd).is_ok_and(|bounds| extent(bounds) != popup.size)
            });
        if let Some(area) = area
            && (size_changed || stack.area != Some(area))
        {
            let motion = if animate {
                LayoutMotion::Exit
            } else {
                LayoutMotion::None
            };
            if stack.layout_in(area, None, motion, now()).is_ok() {
                stack.area = Some(area);
            }
        }
        stack.schedule_frame(animate);
    });
}

pub(super) fn update_language(chinese: bool) {
    STACK.with_borrow(|stack| {
        for popup in stack.visible.values().chain(&stack.leaving) {
            popup.window.set_chinese(chinese);
        }
    });
}

pub(super) fn close_all() {
    let stack = STACK.take();
    for popup in stack.visible.into_values().chain(stack.leaving) {
        clear(&popup.window);
    }
}

fn clear(window: &SmsWindow) {
    let _ = window.hide();
    window.set_sms(Default::default());
    window.set_otp(Default::default());
    window.set_sender_name(Default::default());
}
