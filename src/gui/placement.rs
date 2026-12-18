//! Where the picker window opens: centered on the monitor under the mouse pointer,
//! so it appears where the user is looking on a multi-monitor desktop.

use x11rb::connection::Connection;
use x11rb::protocol::randr::ConnectionExt as _;
use x11rb::protocol::xproto::ConnectionExt as _;

/// A monitor's area on the X11 screen, in pixels.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct MonitorArea {
    pub x: i32,
    pub y: i32,
    pub width: u32,
    pub height: u32,
}

impl MonitorArea {
    fn contains(&self, (x, y): (i32, i32)) -> bool {
        let right = i64::from(self.x) + i64::from(self.width);
        let bottom = i64::from(self.y) + i64::from(self.height);
        x >= self.x && i64::from(x) < right && y >= self.y && i64::from(y) < bottom
    }
}

/// Top-left corner that centers a `window` (width, height) on the monitor containing
/// `pointer`; a window larger than the monitor starts at the monitor's corner.
/// `None` when no monitor contains the pointer.
pub(crate) fn centered_on_pointer_monitor(
    pointer: (i32, i32),
    monitors: &[MonitorArea],
    window: (u32, u32),
) -> Option<(i32, i32)> {
    let monitor = monitors.iter().find(|monitor| monitor.contains(pointer))?;
    let margin = |space: u32, size: u32| i32::try_from(space.saturating_sub(size) / 2).unwrap_or(0);
    Some((
        monitor.x + margin(monitor.width, window.0),
        monitor.y + margin(monitor.height, window.1),
    ))
}

/// The pointer position and the monitors, asked from the X server. `None` if it cannot
/// answer (no X11, no RandR 1.5): the window is then centered by the toolkit instead.
pub(crate) fn pointer_and_monitors() -> Option<((i32, i32), Vec<MonitorArea>)> {
    let (connection, screen_index) = x11rb::connect(None).ok()?;
    let root = connection.setup().roots[screen_index].root;
    let pointer = connection.query_pointer(root).ok()?.reply().ok()?;
    let monitors = connection
        .randr_get_monitors(root, true)
        .ok()?
        .reply()
        .ok()?
        .monitors
        .iter()
        .map(|monitor| MonitorArea {
            x: i32::from(monitor.x),
            y: i32::from(monitor.y),
            width: u32::from(monitor.width),
            height: u32::from(monitor.height),
        })
        .collect();
    Some((
        (i32::from(pointer.root_x), i32::from(pointer.root_y)),
        monitors,
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The layout of a laptop screen at the origin with an external monitor to its right.
    const LAPTOP: MonitorArea = MonitorArea {
        x: 0,
        y: 0,
        width: 1920,
        height: 1200,
    };
    const EXTERNAL: MonitorArea = MonitorArea {
        x: 1920,
        y: 120,
        width: 1920,
        height: 1080,
    };

    #[test]
    fn window_is_centered_on_the_monitor_under_the_pointer() {
        let monitors = [LAPTOP, EXTERNAL];

        assert_eq!(
            centered_on_pointer_monitor((2500, 600), &monitors, (640, 420)),
            Some((1920 + 640, 120 + 330))
        );
        assert_eq!(
            centered_on_pointer_monitor((10, 10), &monitors, (640, 420)),
            Some((640, 390))
        );
    }

    #[test]
    fn monitor_edges_belong_to_the_monitor_that_starts_there() {
        let monitors = [LAPTOP, EXTERNAL];

        assert_eq!(
            centered_on_pointer_monitor((1920, 600), &monitors, (640, 420)),
            Some((2560, 450))
        );
    }

    #[test]
    fn pointer_outside_every_monitor_has_no_position() {
        assert_eq!(
            centered_on_pointer_monitor((1000, 1250), &[LAPTOP], (640, 420)),
            None
        );
        assert_eq!(centered_on_pointer_monitor((0, 0), &[], (640, 420)), None);
    }

    #[test]
    fn window_larger_than_the_monitor_starts_at_its_corner() {
        let small = MonitorArea {
            x: 100,
            y: 50,
            width: 500,
            height: 300,
        };

        assert_eq!(
            centered_on_pointer_monitor((200, 100), &[small], (640, 420)),
            Some((100, 50))
        );
    }
}
