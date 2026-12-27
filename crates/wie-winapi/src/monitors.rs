//! The displays of the desktop. The primary one starts at (0, 0); the others lie
//! around it, so their coordinates may be negative.

use std::sync::atomic::{AtomicU64, Ordering};

use crate::DisplayMetrics;
use crate::user32::FAKE_MONITOR_HANDLE;

/// `(left, top, right, bottom)`.
pub type Rect = (i32, i32, i32, i32);

/// How many displays besides the primary one a guest is told of.
pub const MAX_OTHERS: usize = 3;

/// One display, in guest screen coordinates.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Monitor {
    pub rect: Rect,
    /// The part that a maximized window covers.
    pub work: Rect,
}

/// Counts the changes of any session's displays.
static CHANGES: AtomicU64 = AtomicU64::new(0);

/// See [`CHANGES`]: what is made from the displays is out of date when this is
/// not what it was.
#[must_use]
pub fn display_changes() -> u64 {
    CHANGES.load(Ordering::Acquire)
}

pub(crate) fn note_display_change() {
    let _before = CHANGES.fetch_add(1, Ordering::Release);
}

fn overlap(a: Rect, b: Rect) -> i64 {
    let side =
        |a0: i32, a1: i32, b0: i32, b1: i32| (i64::from(a1.min(b1)) - i64::from(a0.max(b0))).max(0);
    side(a.0, a.2, b.0, b.2) * side(a.1, a.3, b.1, b.3)
}

pub(crate) fn meets(a: Rect, b: Rect) -> bool {
    overlap(a, b) > 0
}

/// The square of the distance between two rectangles.
fn distance(a: Rect, b: Rect) -> i64 {
    let side = |a0: i32, a1: i32, b0: i32, b1: i32| {
        (i64::from(b0) - i64::from(a1))
            .max(i64::from(a0) - i64::from(b1))
            .max(0)
    };
    let (x, y) = (side(a.0, a.2, b.0, b.2), side(a.1, a.3, b.1, b.3));
    x.saturating_mul(x).saturating_add(y.saturating_mul(y))
}

/// The rectangle of a window at (x, y).
#[must_use]
pub fn rect_of(x: i32, y: i32, width: i32, height: i32) -> Rect {
    (x, y, x.saturating_add(width), y.saturating_add(height))
}

impl DisplayMetrics {
    /// All displays with their `HMONITOR`, the primary one first.
    pub(crate) fn monitors(&self) -> impl Iterator<Item = (u64, Monitor)> {
        let primary = Monitor {
            rect: (0, 0, self.width, self.height),
            work: self.work_area,
        };
        std::iter::once(primary)
            .chain(self.others.into_iter().flatten())
            .zip(FAKE_MONITOR_HANDLE..)
            .map(|(monitor, handle)| (handle, monitor))
    }

    pub(crate) fn monitor(&self, handle: u64) -> Option<Monitor> {
        let mut all = self.monitors();
        all.find(|&(known, _)| known == handle).map(|(_, it)| it)
    }

    /// The display that shows most of `rect`, if any shows some of it.
    pub(crate) fn monitor_showing(&self, rect: Rect) -> Option<(u64, Monitor)> {
        // A point is on a display, though it covers none of it.
        let rect = (
            rect.0,
            rect.1,
            rect.2.max(rect.0 + 1),
            rect.3.max(rect.1 + 1),
        );
        self.monitors()
            .filter(|(_, monitor)| overlap(monitor.rect, rect) > 0)
            // The first of equals, where `max_by_key` takes the last.
            .min_by_key(|(_, monitor)| -overlap(monitor.rect, rect))
    }

    /// Whether any part of `rect` is on a display.
    #[must_use]
    pub fn shows(&self, rect: Rect) -> bool {
        self.monitor_showing(rect).is_some()
    }

    /// That display, or the closest one.
    #[must_use]
    pub fn nearest_monitor(&self, rect: Rect) -> (u64, Monitor) {
        self.monitor_showing(rect)
            .or_else(|| {
                self.monitors()
                    .min_by_key(|(_, it)| distance(it.rect, rect))
            })
            .unwrap_or((
                FAKE_MONITOR_HANDLE,
                Monitor {
                    rect: (0, 0, self.width, self.height),
                    work: self.work_area,
                },
            ))
    }

    /// The smallest rectangle around all displays.
    #[must_use]
    pub fn virtual_screen(&self) -> Rect {
        self.monitors()
            .map(|(_, monitor)| monitor.rect)
            .fold((0, 0, self.width, self.height), |a, b| {
                (a.0.min(b.0), a.1.min(b.1), a.2.max(b.2), a.3.max(b.3))
            })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A smaller display on the left, a taller one on the right.
    fn three() -> DisplayMetrics {
        let monitor = |rect: Rect| {
            let work = (rect.0, rect.1 + 30, rect.2, rect.3);
            Some(Monitor { rect, work })
        };
        DisplayMetrics {
            others: [
                monitor((-1000, 100, 0, 900)),
                monitor((1920, -200, 3000, 1720)),
                None,
            ],
            ..DisplayMetrics::DEFAULT
        }
    }

    #[test]
    fn a_window_belongs_to_the_display_that_shows_most_of_it() {
        let display = three();
        let on = |rect| display.nearest_monitor(rect).0 - FAKE_MONITOR_HANDLE;
        assert_eq!(on((0, 0, 100, 100)), 0);
        assert_eq!(on((-900, 200, 50, 300)), 1);
        assert_eq!(on((1800, 0, 2300, 100)), 2);
        assert_eq!(on((-1, 100, -1, 100)), 1, "a point");
        assert_eq!(on((-5000, 0, -4900, 10)), 1, "off every display");
        assert_eq!(on((2500, 5000, 2600, 5100)), 2);
        assert!(display.monitor_showing((-5000, 0, -4900, 10)).is_none());
        assert_eq!(display.monitors().count(), 3);
        assert!(display.monitor(FAKE_MONITOR_HANDLE + 3).is_none());
    }

    #[test]
    fn the_virtual_screen_covers_every_display() {
        assert_eq!(three().virtual_screen(), (-1000, -200, 3000, 1720));
        let alone = DisplayMetrics::DEFAULT;
        assert_eq!(alone.virtual_screen(), (0, 0, 1920, 1080));
    }
}
