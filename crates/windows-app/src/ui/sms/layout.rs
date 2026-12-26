use super::*;
use crate::platform::displays::{self, Display};

const LAYOUT_RETRY: Duration = Duration::from_millis(100);

fn active() -> io::Result<Vec<Display>> {
    let displays = displays::active()?;
    #[cfg(test)]
    if let Some(area) = tests::WORK_AREA.get()
        && let Some(primary) = displays.first()
    {
        return Ok(vec![Display {
            work: area.edges,
            scale: area.scale,
            ..*primary
        }]);
    }
    Ok(displays)
}

pub(super) struct PendingArrival(u64);

impl PendingArrival {
    pub(super) fn new(id: u64) -> Self {
        STACK.with_borrow_mut(|stack| stack.pending.insert(id));
        Self(id)
    }

    pub(super) fn is_current(&self) -> bool {
        STACK.with_borrow(|stack| stack.pending.contains(&self.0))
    }

    pub(super) async fn layout(&self, eligible: impl Fn() -> bool) -> Option<Vec<Display>> {
        let changed = STACK.with_borrow(|stack| stack.pending_changed.clone());
        while eligible() {
            if STACK.with_borrow(|stack| stack.pending.first() == Some(&self.0))
                && let Ok(layout) = active()
            {
                return Some(layout);
            }
            let (send, receive) = tokio::sync::oneshot::channel();
            Timer::single_shot(LAYOUT_RETRY, move || {
                let _ = send.send(());
            });
            tokio::select! {
                _ = changed.notified() => {}
                _ = receive => {}
            }
        }
        None
    }
}

impl Drop for PendingArrival {
    fn drop(&mut self) {
        let _ = STACK.try_with(|stack| {
            let mut stack = stack.borrow_mut();
            if stack.pending.remove(&self.0) {
                stack.pending_changed.notify_waiters();
            }
        });
    }
}

pub(super) fn entry_position(display: &Display) -> PhysicalPosition {
    let [left, top, right, bottom] = display.work;
    PhysicalPosition::new(
        (right - (392.0 * display.scale).round() as i32).max(left),
        (bottom - (252.0 * display.scale).round() as i32).max(top),
    )
}

pub(in crate::ui) fn refresh_layout(resized: bool) {
    let animate = platform::animations_enabled();
    STACK.with_borrow_mut(|stack| {
        for popup in stack.visible.values() {
            popup.window.set_motion_enabled(animate);
        }
        let started = now();
        let motion = LayoutMotion::for_resize(animate);
        let update = (!stack.layout_retry.running()).then_some(resized);
        let _ = stack.read_and_layout(motion, started, update);
        stack.schedule_frame(animate);
    });
}

struct ArrivalLayout {
    id: u64,
    evicted_from: Option<DisplayId>,
}

impl Stack {
    pub(super) fn layout(&mut self, motion: LayoutMotion, started: Instant) -> io::Result<()> {
        self.read_and_layout(motion, started, None)
    }

    pub(super) fn layout_arrival(
        &mut self,
        active: &[Display],
        id: u64,
        motion: LayoutMotion,
        started: Instant,
    ) -> io::Result<()> {
        let evicted_from = if self.visible.len() > 5 {
            let (&oldest, popup) = self.visible.first_key_value().unwrap();
            let display = popup.display;
            self.remove(
                oldest,
                PopupClose::Evicted,
                motion.exits() && id != oldest,
                started,
            );
            Some(display)
        } else {
            None
        };
        self.layout_displays(
            active,
            Some(ArrivalLayout { id, evicted_from }),
            motion,
            started,
            None,
        )
    }

    fn read_and_layout(
        &mut self,
        motion: LayoutMotion,
        started: Instant,
        update: Option<bool>,
    ) -> io::Result<()> {
        if self.visible.is_empty() && self.leaving.is_empty() {
            self.areas.clear();
            self.layout_retry.stop();
            self.retry_stack_motion = false;
            return Ok(());
        }
        match active() {
            Ok(active) => self.layout_displays(&active, None, motion, started, update),
            Err(error) => {
                self.retry_stack_motion |= matches!(motion, LayoutMotion::Stack);
                if !self.layout_retry.running() {
                    self.layout_retry
                        .start(TimerMode::SingleShot, LAYOUT_RETRY, || {
                            let animate = platform::animations_enabled();
                            STACK.with_borrow_mut(|stack| {
                                let _ = stack.layout(LayoutMotion::for_resize(animate), now());
                                stack.schedule_frame(animate);
                            });
                        });
                }
                Err(error)
            }
        }
    }

    fn layout_displays(
        &mut self,
        active: &[Display],
        arrival: Option<ArrivalLayout>,
        motion: LayoutMotion,
        started: Instant,
        update: Option<bool>,
    ) -> io::Result<()> {
        self.layout_retry.stop();
        let pending_gap = std::mem::take(&mut self.retry_stack_motion);
        let motion = if pending_gap && motion.exits() {
            LayoutMotion::Stack
        } else {
            motion
        };
        let migrated = self.restore_displays(active, active[0].id);
        let incoming = arrival.as_ref().map(|arrival| arrival.id);
        self.areas
            .retain(|id, _| active.iter().any(|display| display.id == *id));
        for display in active {
            let ids: Vec<_> = self
                .visible
                .iter()
                .filter_map(|(&id, popup)| (popup.display == display.id).then_some(id))
                .collect();
            if ids.is_empty() {
                self.areas.remove(&display.id);
                continue;
            }
            let area = WorkArea::for_display(display);
            let previous = self.areas.get(&display.id);
            let moved = display.primary && migrated;
            let unchanged = previous == Some(&area) && !moved;
            if unchanged
                && !pending_gap
                && update.is_some_and(|resized| !(resized && self.size_changed(&ids)))
            {
                continue;
            }
            let prepares_dpi =
                moved || previous.is_some_and(|previous| previous.scale != area.scale);
            let affected = pending_gap
                || arrival.as_ref().is_none_or(|arrival| {
                    ids.contains(&arrival.id) || arrival.evicted_from == Some(display.id)
                });
            let motion = if matches!(motion, LayoutMotion::Stack)
                && ((!unchanged && previous.is_some()) || moved || !affected)
            {
                LayoutMotion::Resize
            } else {
                motion
            };
            self.layout_in(
                area,
                ids,
                (unchanged, prepares_dpi),
                incoming,
                motion,
                started,
            )?;
            self.areas.insert(display.id, area);
        }
        Ok(())
    }

    fn restore_displays(&mut self, active: &[Display], primary: DisplayId) -> bool {
        let present = |id| active.iter().any(|display| display.id == id);
        let mut migrated = false;
        for popup in self.visible.values_mut() {
            if !present(popup.display) {
                popup.display = primary;
                popup.motion = None;
                migrated = true;
            }
        }
        self.leaving.retain(|popup| {
            if present(popup.display) {
                return true;
            }
            clear(&popup.window);
            false
        });
        migrated
    }

    fn size_changed(&self, ids: &[u64]) -> bool {
        ids.iter().any(|id| {
            let popup = &self.visible[id];
            platform::window_bounds(popup.hwnd).is_ok_and(|bounds| extent(bounds) != popup.size)
        })
    }

    fn layout_in(
        &mut self,
        area: WorkArea,
        ids: Vec<u64>,
        (unchanged, prepares_dpi): (bool, bool),
        incoming: Option<u64>,
        motion: LayoutMotion,
        started: Instant,
    ) -> io::Result<()> {
        let [left, top, right, work_bottom] = area.edges;
        let margin = ((right - left - 1) / 2).max(0).min(area.margin());
        let gap = (8.0 * area.scale).round() as i32;
        let mut bounds = Vec::with_capacity(ids.len());
        let mut vertical_margin = margin;
        for id in ids {
            let popup = &self.visible[&id];
            // The newest popup determines the margins when only one can fit.
            vertical_margin = area.constrain(&popup.window);
            let rect = platform::window_bounds(popup.hwnd)?;
            let size = if prepares_dpi || popup.window.window().scale_factor() != area.scale {
                area.popup_size(&popup.window)
            } else {
                extent(rect)
            };
            bounds.push((id, rect, size));
        }
        let mut available = work_bottom - top - 2 * vertical_margin + gap;
        let fitting = bounds
            .iter()
            .rev()
            .take_while(|(_, _, [_, height])| {
                available -= height + gap;
                available >= 0
            })
            .count()
            .max(1);
        let (evicted, retained) = bounds.split_at(bounds.len() - fitting);
        let motion = if matches!(motion, LayoutMotion::Resize) && unchanged && !evicted.is_empty() {
            LayoutMotion::Stack
        } else {
            motion
        };
        for &(id, _, _) in evicted {
            self.remove(
                id,
                PopupClose::Evicted,
                motion.exits() && Some(id) != incoming,
                started,
            );
        }

        let mut bottom = work_bottom - vertical_margin;
        for &(id, bounds, [width, height]) in retained {
            let popup = self.visible.get_mut(&id).unwrap();
            if popup.size != [width, height] {
                let [native_width, native_height] = extent(bounds);
                platform::round_popup(popup.hwnd, native_width, native_height, area.scale)?;
                popup.size = [width, height];
            }
            bottom -= height;
            let to = Frame {
                position: PhysicalPosition::new(right - margin - width, bottom),
                alpha: 255,
            };
            bottom -= gap;
            if unchanged
                && Some(id) != incoming
                && popup.motion.is_none()
                && bounds.left == to.position.x
                && bounds.top == to.position.y
            {
                continue;
            }
            if matches!(motion, LayoutMotion::Resize)
                && unchanged
                && let Some(mut active) = popup.motion.take()
            {
                active.retarget(to);
                if let Some(frame) = active.frame(started) {
                    popup.draw(frame)?;
                    popup.motion = Some(active);
                    continue;
                }
            }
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
}
