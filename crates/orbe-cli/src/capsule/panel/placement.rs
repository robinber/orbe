//! Keep the bottom center in global `AppKit` points as the capsule changes size.

use std::time::{Duration, Instant};

use objc2::{MainThreadMarker, MainThreadOnly};
use objc2_app_kit::{NSEvent, NSEventType, NSPanel, NSScreen};
use objc2_foundation::{NSNumber, NSPoint, NSRect, NSSize, NSUserDefaults, ns_string};

use super::contains;

const KEY_X: &str = "OrbeCapsuleX";
const KEY_Y: &str = "OrbeCapsuleY";

pub(super) struct Placement {
    pub(super) attached: bool,
    pub(super) visible: NSRect,
    pub(super) pending: Option<NSPoint>,
    anchor: NSPoint,
    checked: Instant,
    drag: Option<Drag>,
}

struct Drag {
    offset: NSPoint,
    pointer: Option<NSPoint>,
}

fn saved_anchor() -> Option<NSPoint> {
    let defaults = NSUserDefaults::standardUserDefaults();
    let number = |key| defaults.objectForKey(key)?.downcast::<NSNumber>().ok();
    Some(NSPoint::new(
        number(ns_string!(KEY_X))?.doubleValue(),
        number(ns_string!(KEY_Y))?.doubleValue(),
    ))
}

fn screen_at(mtm: MainThreadMarker, point: NSPoint) -> Option<NSRect> {
    NSScreen::screens(mtm)
        .iter()
        .find(|screen| contains(screen.frame(), point))
        .map(|screen| screen.visibleFrame())
}

fn locate(mtm: MainThreadMarker, saved: Option<NSPoint>) -> Option<(NSPoint, NSRect)> {
    if let Some(anchor) = saved
        && let Some(visible) = screen_at(mtm, anchor)
    {
        return Some((anchor, visible));
    }
    let visible = screen_at(mtm, NSEvent::mouseLocation())
        .or_else(|| NSScreen::mainScreen(mtm).map(|screen| screen.visibleFrame()))?;
    Some((
        NSPoint::new(visible.mid().x, visible.min().y + 16.0),
        visible,
    ))
}

impl Placement {
    pub(super) fn restore(mtm: MainThreadMarker) -> Self {
        Self::from_located(locate(mtm, saved_anchor()))
    }

    fn from_located(located: Option<(NSPoint, NSRect)>) -> Self {
        match located {
            Some((anchor, visible)) => Self {
                attached: true,
                anchor,
                visible,
                pending: None,
                checked: Instant::now(),
                drag: None,
            },
            None => Self {
                attached: false,
                anchor: NSPoint::new(720.0, 16.0),
                visible: super::rect(0.0, 0.0, 1440.0, 900.0),
                pending: None,
                checked: Instant::now(),
                drag: None,
            },
        }
    }

    pub(super) fn dragging(&self) -> bool {
        self.drag.is_some() || self.pending.is_some()
    }

    pub(super) fn check_screen(&mut self, window: &NSPanel) -> bool {
        if self.pending.is_some() || self.checked.elapsed() < Duration::from_secs(1) {
            return false;
        }
        self.checked = Instant::now();
        let target = if self.attached {
            Some(self.anchor)
        } else {
            saved_anchor()
        };
        match locate(window.mtm(), target) {
            Some((anchor, visible)) => {
                if !self.attached {
                    self.attached = true;
                    self.visible = visible;
                    self.anchor = anchor;
                    return true;
                }
                if !self.dragging() && self.visible != visible {
                    self.visible = visible;
                    self.anchor = anchor;
                    window.setFrameOrigin(self.frame(window.frame().size).origin);
                }
            }
            None if self.attached => {
                self.detach();
                window.orderOut(None);
            }
            None => {}
        }
        false
    }

    fn detach(&mut self) {
        self.attached = false;
        self.drag = None;
        self.pending = None;
    }

    pub(super) fn resize(&mut self, current: NSRect, size: NSSize) -> NSRect {
        let frame = self.frame(size);
        if self.drag.is_some() || self.pending.is_some() {
            // AppKit recomputes queued mouse locations from the window's top left.
            self.pending = Some(frame.origin);
            let origin = NSPoint::new(current.origin.x, current.max().y - size.height);
            return NSRect::new(origin, size);
        }
        frame
    }

    pub(super) fn frame(&self, size: NSSize) -> NSRect {
        let min = self.visible.min();
        let max = self.visible.max();
        // During a drag keep the title and bars under the pointer, even on resize.
        let (x, y) = if let Some(Drag {
            offset,
            pointer: Some(point),
        }) = &self.drag
        {
            (
                point.x - offset.x.min(size.width),
                point.y + offset.y.min(size.height) - size.height,
            )
        } else {
            (self.anchor.x - size.width / 2.0, self.anchor.y)
        };
        let x = x.min(max.x - size.width).max(min.x);
        let y = y.min(max.y - size.height).max(min.y);
        NSRect::new(NSPoint::new(x, y), size)
    }

    pub(super) fn grab(&mut self, point: NSPoint, size: NSSize) {
        self.drag = Some(Drag {
            offset: NSPoint::new(point.x, size.height - point.y),
            pointer: None,
        });
    }

    fn move_to(&mut self, pointer: NSPoint, visible: NSRect, size: NSSize) {
        if let Some(drag) = &mut self.drag {
            drag.pointer = Some(pointer);
            self.visible = visible;
            let frame = self.frame(size);
            self.anchor = NSPoint::new(frame.mid().x, frame.min().y);
            self.pending = Some(frame.origin);
        }
    }

    pub(super) fn track(&mut self, window: &NSPanel, event: &NSEvent) -> bool {
        let released = match event.r#type() {
            NSEventType::LeftMouseDown => {
                self.drag = None;
                return false;
            }
            NSEventType::LeftMouseDragged => false,
            NSEventType::LeftMouseUp => true,
            _ => return false,
        };
        let Some(drag) = &self.drag else {
            return false;
        };
        if !released || drag.pointer.is_some() {
            let pointer = window.convertPointToScreen(event.locationInWindow());
            if let Some(visible) = screen_at(window.mtm(), pointer) {
                self.move_to(pointer, visible, window.frame().size);
            }
        }
        if released
            && let Some(drag) = self.drag.take()
            && drag.pointer.is_some()
        {
            let defaults = NSUserDefaults::standardUserDefaults();
            defaults.setDouble_forKey(self.anchor.x, ns_string!(KEY_X));
            defaults.setDouble_forKey(self.anchor.y, ns_string!(KEY_Y));
        }
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::capsule::panel::rect;

    fn placement() -> Placement {
        Placement {
            attached: true,
            anchor: NSPoint::new(1028.0, 16.0),
            visible: rect(0.0, 0.0, 2056.0, 1290.0),
            pending: None,
            checked: Instant::now(),
            drag: None,
        }
    }

    #[test]
    fn missing_display_starts_detached_and_tracks_drag_state() {
        let detached = Placement::from_located(None);
        assert!(!detached.attached);
        assert!(!detached.dragging());
        let mut active = placement();
        assert!(active.attached);
        assert!(!active.dragging());
        active.grab(NSPoint::new(35.0, 28.0), NSSize::new(228.0, 56.0));
        assert!(active.dragging());
        active.detach();
        assert!(!active.attached);
        assert!(!active.dragging());
    }

    #[test]
    fn dragging_across_displays_preserves_the_grab_point() {
        let mut placement = placement();
        let size = NSSize::new(228.0, 56.0);
        placement.grab(NSPoint::new(35.0, 28.0), size);
        let right = rect(2056.0, 1329.0, 2560.0, 1415.0);
        let left = rect(-1144.0, 1329.0, 3200.0, 1775.0);
        placement.move_to(NSPoint::new(3020.0, 1750.0), right, size);
        assert_eq!(placement.pending.take(), Some(NSPoint::new(2985.0, 1722.0)));
        placement.move_to(NSPoint::new(-700.5, 1510.0), left, size);
        assert_eq!(placement.pending.take(), Some(NSPoint::new(-735.5, 1482.0)));
    }

    #[test]
    fn a_queued_drag_and_release_apply_only_the_last_location() {
        let mut placement = placement();
        let size = NSSize::new(228.0, 56.0);
        placement.grab(NSPoint::new(35.0, 28.0), size);
        for step in [1, 2, 3, 4, 5, 6, 7, 7] {
            let x = 1080.0 + 35.0 + f64::from(step * 10);
            let y = 601.0 + 28.0 + f64::from(step * 5);
            placement.move_to(NSPoint::new(x, y), placement.visible, size);
        }
        assert_eq!(placement.pending.take(), Some(NSPoint::new(1150.0, 636.0)));
    }

    #[test]
    fn resizing_between_batches_keeps_the_top_left_fixed_for_queued_events() {
        let mut placement = placement();
        let mut frame = rect(940.0, 514.0, 520.0, 300.0);
        placement.grab(NSPoint::new(35.0, 272.0), frame.size);
        for step in 1..=65 {
            let x = frame.origin.x + 35.0 + f64::from(step * 2);
            let y = frame.max().y - 28.0 + f64::from(step);
            placement.move_to(NSPoint::new(x, y), placement.visible, frame.size);
            if step == 32 {
                frame = placement.resize(frame, NSSize::new(228.0, 56.0));
                assert_eq!(frame.origin, NSPoint::new(940.0, 758.0));
                assert_eq!(placement.pending, Some(NSPoint::new(1004.0, 790.0)));
            }
        }
        assert_eq!(placement.pending.take(), Some(NSPoint::new(1070.0, 823.0)));
    }

    #[test]
    fn a_review_can_open_before_the_first_drag_event_is_read() {
        let mut placement = placement();
        let compact = rect(940.0, 514.0, 228.0, 56.0);
        placement.anchor = NSPoint::new(1054.0, 514.0);
        placement.grab(NSPoint::new(35.0, 28.0), compact.size);
        let review = placement.resize(compact, NSSize::new(520.0, 300.0));
        assert_eq!(review.origin, NSPoint::new(940.0, 270.0));
        let pointer = NSPoint::new(review.origin.x + 46.0, review.max().y - 28.0);
        placement.move_to(pointer, placement.visible, review.size);
        assert_eq!(placement.pending.take(), Some(NSPoint::new(951.0, 270.0)));
    }

    #[test]
    fn the_bars_stay_under_the_pointer_when_a_review_collapses_mid_drag() {
        let mut placement = placement();
        let review = NSSize::new(520.0, 300.0);
        let compact = NSSize::new(228.0, 56.0);
        placement.grab(NSPoint::new(35.0, 272.0), review);
        placement.move_to(NSPoint::new(439.0, 772.0), placement.visible, review);
        assert_eq!(placement.frame(compact).origin, NSPoint::new(404.0, 744.0));
        placement.move_to(NSPoint::new(446.0, 772.0), placement.visible, compact);
        assert_eq!(placement.pending.take(), Some(NSPoint::new(411.0, 744.0)));
    }

    #[test]
    fn expanding_at_an_edge_does_not_change_the_compact_position() {
        let mut placement = placement();
        let size = NSSize::new(228.0, 56.0);
        placement.grab(NSPoint::new(35.0, 28.0), size);
        let visible = rect(-1400.0, -900.0, 1400.0, 860.0);
        placement.move_to(NSPoint::new(-10.0, -45.0), visible, size);
        placement.drag = None;
        let origin = NSPoint::new(-228.0, -96.0);
        assert_eq!(placement.pending.take(), Some(origin));
        assert_eq!(
            placement.frame(NSSize::new(520.0, 300.0)),
            rect(-520.0, -340.0, 520.0, 300.0)
        );
        assert_eq!(placement.frame(size).origin, origin);
    }
}
