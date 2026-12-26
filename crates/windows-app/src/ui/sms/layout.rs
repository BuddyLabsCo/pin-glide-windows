use super::*;
use crate::platform::displays::{self, Display};

pub(super) fn active() -> io::Result<Vec<Display>> {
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
        let _ = stack.layout_displays(None, motion, started, true, resized);
        stack.schedule_frame(animate);
    });
}

impl Stack {
    pub(super) fn layout(
        &mut self,
        incoming: Option<u64>,
        motion: LayoutMotion,
        started: Instant,
    ) -> io::Result<()> {
        if self.visible.len() > 5 {
            let (&oldest, popup) = self.visible.first_key_value().unwrap();
            let same_display = incoming
                .and_then(|id| self.visible.get(&id))
                .is_some_and(|arrival| arrival.display == popup.display);
            self.remove(
                oldest,
                PopupClose::Evicted,
                same_display && motion.exits() && incoming != Some(oldest),
                started,
            );
        }
        self.layout_displays(incoming, motion, started, false, false)
    }

    fn layout_displays(
        &mut self,
        incoming: Option<u64>,
        motion: LayoutMotion,
        started: Instant,
        refresh: bool,
        resized: bool,
    ) -> io::Result<()> {
        if self.visible.is_empty() && self.leaving.is_empty() {
            self.areas.clear();
            return Ok(());
        }
        let active = active()?;
        let Some(primary) = active.first() else {
            return Ok(());
        };
        let migrated = self.restore_displays(&active, primary.id);
        self.areas
            .retain(|id, _| active.iter().any(|display| display.id == *id));
        for display in &active {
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
            let unchanged = self.areas.get(&display.id) == Some(&area)
                && !(display.id == primary.id && migrated);
            if unchanged && refresh && !(resized && self.size_changed(&ids)) {
                continue;
            }
            let motion = if matches!(motion, LayoutMotion::Stack)
                && ((!unchanged && self.areas.contains_key(&display.id))
                    || (display.primary && migrated)
                    || incoming.is_some_and(|id| !ids.contains(&id)))
            {
                LayoutMotion::Resize
            } else {
                motion
            };
            self.layout_in(area, ids, unchanged, incoming, motion, started)?;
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
        unchanged: bool,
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
            bounds.push((id, platform::window_bounds(popup.hwnd)?));
        }
        let mut available = work_bottom - top - 2 * vertical_margin + gap;
        let fitting = bounds
            .iter()
            .rev()
            .take_while(|(_, rect)| {
                available -= rect.bottom - rect.top + gap;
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
