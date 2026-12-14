//! Reading local input, per platform, and the thread that reads the dongle back.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use anyhow::{anyhow, Result};
use scurry_proto::kind;

use crate::ipc::DaemonState;
use crate::transport::Dongle;

pub mod keymap;
pub mod linux_keymap;

#[cfg(target_os = "macos")]
pub mod macos;

#[cfg(target_os = "linux")]
pub mod linux;

#[cfg(target_os = "macos")]
pub use macos::{
    accessibility_trusted, install, local_desktop_rect, resync_cursor, run, CaptureHandle,
};

#[cfg(target_os = "linux")]
pub use linux::{install, local_desktop_rect, resync_cursor, run, CaptureHandle};

#[cfg(not(any(target_os = "macos", target_os = "linux")))]
pub fn run(
    _dongle: std::sync::Arc<std::sync::Mutex<crate::transport::Dongle>>,
    _state: std::sync::Arc<crate::ipc::DaemonState>,
) -> anyhow::Result<()> {
    anyhow::bail!("input capture is only implemented for macOS and Linux so far")
}

/// Applied to every FOCUS announcement. On macOS and Linux this parks/hides
/// or grabs/releases local input; elsewhere only [`DaemonState::focus`] moves.
#[cfg(target_os = "macos")]
fn apply_focus(node: u8) {
    macos::set_focus(node);
}

#[cfg(target_os = "linux")]
fn apply_focus(node: u8) {
    linux::set_focus(node);
}

#[cfg(not(any(target_os = "macos", target_os = "linux")))]
fn apply_focus(_node: u8) {}

/// Nothing to reconcile without a local cursor to move. See the platform
/// backends for what this is for.
#[cfg(not(any(target_os = "macos", target_os = "linux")))]
pub fn resync_cursor() {}

/// Bounding rectangle `(x, y, width, height)` of the local desktop across all
/// active displays, in the same point units input capture uses.
///
/// Returns `None` on platforms without local display enumeration.
#[cfg(not(any(target_os = "macos", target_os = "linux")))]
pub fn local_desktop_rect() -> Option<(i32, i32, i32, i32)> {
    None
}

/// Per-generation handles for the active reader thread.
///
/// Each reader gets its own `stop` and `running` flags so a slow-exiting old
/// reader can never race with or cancel a newly started replacement.
struct ReaderSlot {
    stop: Arc<AtomicBool>,
    running: Arc<AtomicBool>,
}

/// The currently active reader generation, if any.
static READER: Mutex<Option<ReaderSlot>> = Mutex::new(None);

/// Set when a reader stops because the link failed, and cleared by
/// [`take_link_failure`].
///
/// This is how the app finds out the dongle was unplugged, and it is the only
/// signal worth using. The reader is already sitting in `poll()` on the port, so
/// it learns within one 20ms port timeout; serialport turns the POLLHUP a
/// vanished device produces into `BrokenPipe`, which is not `TimedOut` and so is
/// not swallowed by [`Dongle::recv`]'s timeout arm. Every alternative is worse:
/// the status poller only notices after a two-second request times out,
/// `Dongle::autodetect()` cannot tell a replugged device from the original
/// because the path stays `/dev/cu.usbmodem2101` across the re-enumeration, and
/// a periodic health-check write would contend for the link lock with pointer
/// motion, which is the one lock on the hot path.
static LINK_FAILED: AtomicBool = AtomicBool::new(false);

/// Whether the link has failed since this was last asked, clearing the flag.
///
/// Latched rather than level-triggered so that "no reader has ever run" -- the
/// state while macOS has not granted Accessibility, and before any dongle is
/// plugged in -- is not mistaken for "the device went away".
pub fn take_link_failure() -> bool {
    LINK_FAILED.swap(false, Ordering::SeqCst)
}

/// Start the thread that applies the dongle's announcements, if one is not
/// already running.
///
/// The dongle owns the layout, so it must tell us where the pointer went; we
/// cannot work it out. This thread applies those announcements and surfaces the
/// firmware's log output, which shares the same pipe. It also answers config and
/// status queries, by handing anything that is not a FOCUS message to whoever is
/// waiting for it -- so it has to run whether or not input capture does.
///
/// Idempotent, and that is the point. Exactly one reader may own the serial fd.
/// `install()` is retried until Accessibility is granted, and the reader used to
/// be spawned on every attempt: within a minute dozens of them were calling
/// `read()` on the same fd with each frame's bytes split between them, which
/// corrupted FOCUS announcements and stole the replies to config and status
/// queries.
/// Stop the reader and wait for it to let go of its handle.
///
/// Bounded, because a reader wedged in a driver call must not wedge the caller
/// too -- the menu is drawn on that thread. It waits a little over one read
/// timeout, which is all a healthy reader needs. Because each reader has its
/// own stop flag, an old reader that exits after the deadline still sees its
/// stop flag set and cannot interfere with a new reader.
pub fn stop_reader() {
    let slot = {
        let mut guard = READER.lock().unwrap_or_else(|e| e.into_inner());
        guard.take()
    };
    let Some(slot) = slot else {
        return;
    };
    slot.stop.store(true, Ordering::SeqCst);
    let deadline = std::time::Instant::now() + Duration::from_millis(600);
    while slot.running.load(Ordering::SeqCst) && std::time::Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(20));
    }
}

pub fn watch(dongle: &Arc<Mutex<Dongle>>, state: &Arc<DaemonState>) -> Result<()> {
    let (stop, running) = {
        let mut guard = READER.lock().unwrap_or_else(|e| e.into_inner());
        if guard
            .as_ref()
            .is_some_and(|s| s.running.load(Ordering::SeqCst))
        {
            return Ok(());
        }
        let stop = Arc::new(AtomicBool::new(false));
        let running = Arc::new(AtomicBool::new(true));
        *guard = Some(ReaderSlot {
            stop: Arc::clone(&stop),
            running: Arc::clone(&running),
        });
        (stop, running)
    };
    let cloned = {
        let guard = dongle.lock().map_err(|_| anyhow!("dongle lock poisoned"))?;
        guard.try_clone()
    };
    let mut reader = match cloned {
        Ok(r) => r,
        Err(e) => {
            running.store(false, Ordering::SeqCst);
            return Err(e);
        }
    };

    let state = Arc::clone(state);
    std::thread::spawn(move || {
        let mut on_log = |line: &str| eprintln!("[dongle] {line}");
        let mut asked_to_stop = false;
        loop {
            if stop.load(Ordering::SeqCst) {
                asked_to_stop = true;
                break;
            }
            match reader.recv(Duration::from_millis(200), &mut on_log) {
                Ok(Some(msg)) if msg.kind == kind::FOCUS => {
                    if let Some(&node) = msg.payload.first() {
                        apply_focus(node);
                        state.focus.store(node, Ordering::Relaxed);
                    }
                }
                // Anything that is not a focus announcement is somebody's
                // reply; hand it to whoever is waiting.
                Ok(Some(msg)) => state.deliver(msg.kind, msg.payload),
                Ok(None) => {}
                Err(e) => {
                    eprintln!("dongle read error: {e}");
                    break;
                }
            }
        }

        // Released before the failure is announced, and not after. Whoever acts
        // on the announcement immediately asks for a new reader, and if this
        // still read as running that request would be dropped on the floor --
        // leaving the reattached dongle with nobody reading it.
        running.store(false, Ordering::SeqCst);

        // Only a link that broke is a failure. One that was asked to stop is
        // about to be replaced by the caller, and resetting focus or announcing
        // a failure could clobber the replacement reader.
        if !asked_to_stop {
            // Bring the pointer home before announcing anything. An unplug while it
            // was on another machine would otherwise leave FOCUS stuck non-zero for
            // good: the cursor stays hidden, every event is swallowed, and the Mac
            // looks frozen with no pointer and no way to click anything.
            apply_focus(0);
            state.focus.store(0, Ordering::Relaxed);
            LINK_FAILED.store(true, Ordering::SeqCst);
        }
    });
    Ok(())
}

/// A single physical display rectangle in the OS global desktop coordinate
/// space (points on macOS). Secondary displays positioned to the left of or
/// above the primary display have negative `x` or `y` origins.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DisplayRect {
    pub x: i32,
    pub y: i32,
    pub w: i32,
    pub h: i32,
}

impl DisplayRect {
    /// True if `(x, y)` lies within `[self.x, self.x + self.w) x [self.y, self.y + self.h)`.
    pub fn contains(self, x: i32, y: i32) -> bool {
        self.w > 0
            && self.h > 0
            && x >= self.x
            && x < self.x.saturating_add(self.w)
            && y >= self.y
            && y < self.y.saturating_add(self.h)
    }
}

/// Union bounding box of all active displays, or `None` if no valid display is
/// present.
pub fn desktop_bounds(displays: &[DisplayRect]) -> Option<DisplayRect> {
    let mut iter = displays.iter().filter(|d| d.w > 0 && d.h > 0);
    let first = *iter.next()?;
    let mut min_x = first.x;
    let mut min_y = first.y;
    let mut max_x = first.x.saturating_add(first.w);
    let mut max_y = first.y.saturating_add(first.h);
    for d in iter {
        min_x = min_x.min(d.x);
        min_y = min_y.min(d.y);
        max_x = max_x.max(d.x.saturating_add(d.w));
        max_y = max_y.max(d.y.saturating_add(d.h));
    }
    Some(DisplayRect {
        x: min_x,
        y: min_y,
        w: max_x - min_x,
        h: max_y - min_y,
    })
}

fn any_display_contains(displays: &[DisplayRect], x: i32, y: i32) -> bool {
    displays.iter().any(|d| d.contains(x, y))
}

/// Whether `(x, y)` sits within `slack` points of an outer boundary of the
/// union of `displays`, returning `(on_x_outer_edge, on_y_outer_edge)`.
///
/// An internal seam between two adjacent displays is *not* an outer edge:
/// stepping `slack + 1` points across it lands inside the neighbouring display.
/// Staggered displays are handled per-coordinate: the overhang of a taller
/// display beside a shorter one is still an outer edge where there is no
/// neighbour.
pub fn is_on_outer_edge(x: i32, y: i32, displays: &[DisplayRect], slack: i32) -> (bool, bool) {
    if displays.is_empty() {
        return (false, false);
    }
    let step = slack.max(0).saturating_add(1);
    let on_x = !any_display_contains(displays, x.saturating_sub(step), y)
        || !any_display_contains(displays, x.saturating_add(step), y);
    let on_y = !any_display_contains(displays, x, y.saturating_sub(step))
        || !any_display_contains(displays, x, y.saturating_add(step));
    (on_x, on_y)
}

/// The rectangle the local cursor lives in, in the same units the layout uses
/// for the local screen.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Bounds {
    pub x: i32,
    pub y: i32,
    pub width: i32,
    pub height: i32,
}

impl From<Bounds> for DisplayRect {
    fn from(b: Bounds) -> Self {
        Self {
            x: b.x,
            y: b.y,
            w: b.width,
            h: b.height,
        }
    }
}

impl From<DisplayRect> for Bounds {
    fn from(r: DisplayRect) -> Self {
        Self {
            x: r.x,
            y: r.y,
            width: r.w,
            height: r.h,
        }
    }
}

/// How far to advance the dongle's model of the pointer for one event, while
/// the pointer is still on this machine.
///
/// The obvious input is the raw HID delta, and that is what this used to send.
/// It is wrong: the visible cursor moves by the device count *after pointer
/// acceleration*, so on a 1600-DPI mouse an inch of travel is ~1600 counts but
/// maybe 800 points of cursor movement. The dongle's dead-reckoned pointer ran
/// ahead of the cursor and handed off to the next machine while the cursor was
/// still in the middle of the display.
///
/// So while the pointer is local we send how far the *cursor* actually moved,
/// and the crossing fires exactly when the cursor reaches the edge.
///
/// The device delta is still needed for the one case the screen delta cannot
/// describe: once the cursor is pinned against the edge of the display it stops
/// moving no matter how far the mouse is pushed, and a screen delta of zero
/// would mean the pointer could never leave this machine at all. When the
/// cursor is against the boundary and the device is still moving outward, fall
/// back to the device count on that axis.
///
/// A stationary cursor anywhere *else* means acceleration rounded a small
/// movement away to nothing, and sending the device count there is exactly the
/// race this function exists to stop. Send zero.
///
/// Each axis is decided on its own, so sliding along the top edge still tracks
/// the cursor horizontally while pushing off it vertically.
///
/// This keeps the two pointers moving *together*; it does not make them start
/// in the same place. The dongle puts its virtual pointer at the middle of the
/// local screen when the layout is loaded, and the cursor is wherever the user
/// left it, so there can be a fixed offset between them until the first
/// crossing -- pushing into an edge feeds device counts until the model reaches
/// it too, and coming back lands both at the same edge. Unlike the
/// acceleration error, that offset is bounded by the screen and does not grow
/// with every movement.
pub fn local_delta(
    prev: (i32, i32),
    now: (i32, i32),
    device: (i32, i32),
    bounds: Bounds,
) -> (i32, i32) {
    local_delta_displays(prev, now, device, &[DisplayRect::from(bounds)])
}

/// Multi-display counterpart to [`local_delta`].
///
/// Only falls back to `device` counts when the cursor is pinned against an
/// *outer* boundary of the union of `displays` and moving outward. Crossing an
/// internal seam between two local displays never triggers the fallback.
pub fn local_delta_displays(
    prev: (i32, i32),
    now: (i32, i32),
    device: (i32, i32),
    displays: &[DisplayRect],
) -> (i32, i32) {
    let sx = now.0 - prev.0;
    let sy = now.1 - prev.1;
    if displays.is_empty() {
        return (sx, sy);
    }
    let step = EDGE_SLACK + 1;
    let dx = if sx != 0 {
        sx
    } else {
        let pinned = (device.0 < 0
            && !any_display_contains(displays, now.0.saturating_sub(step), now.1))
            || (device.0 > 0 && !any_display_contains(displays, now.0.saturating_add(step), now.1));
        if pinned {
            device.0
        } else {
            0
        }
    };
    let dy = if sy != 0 {
        sy
    } else {
        let pinned = (device.1 < 0
            && !any_display_contains(displays, now.0, now.1.saturating_sub(step)))
            || (device.1 > 0 && !any_display_contains(displays, now.0, now.1.saturating_add(step)));
        if pinned {
            device.1
        } else {
            0
        }
    };
    (dx, dy)
}

/// How near the boundary still counts as against it.
///
/// The cursor position arrives as a float and is truncated, and exactly where
/// macOS stops the cursor relative to the display rectangle is not something to
/// bet handoff on: being one point out would mean the pinned case never fires
/// and the pointer could never leave this machine at all. One point of slack
/// costs at most one event's worth of over-reported motion.
const EDGE_SLACK: i32 = 1;

#[cfg(test)]
mod tests {
    use super::*;

    /// A 1512x982 Mac display at the origin, matching the local screen in the
    /// shipped layout.
    const MAC: Bounds = Bounds {
        x: 0,
        y: 0,
        width: 1512,
        height: 982,
    };

    #[test]
    fn mid_screen_motion_follows_the_visible_cursor() {
        // 40 device counts that moved the cursor 20 points must advance the
        // dongle's model by 20, or it reaches the edge twice as fast as the
        // cursor does -- the pointer jumping to the next machine while the
        // cursor is still mid-screen.
        assert_eq!(local_delta((700, 500), (720, 500), (40, 0), MAC), (20, 0));
    }

    #[test]
    fn a_cursor_pinned_at_the_edge_still_hands_off() {
        // The cursor cannot move past x=1511, so the screen delta is zero
        // forever. Without the device-count fallback the pointer could never
        // leave this machine.
        assert_eq!(local_delta((1511, 500), (1511, 500), (30, 0), MAC), (30, 0));
        assert_eq!(local_delta((0, 500), (0, 500), (-30, 0), MAC), (-30, 0));
        assert_eq!(local_delta((700, 0), (700, 0), (0, -30), MAC), (0, -30));
        assert_eq!(local_delta((700, 981), (700, 981), (0, 30), MAC), (0, 30));

        // And a point short of it, since where exactly macOS stops the cursor
        // is not worth betting handoff on.
        assert_eq!(local_delta((1510, 500), (1510, 500), (30, 0), MAC), (30, 0));
    }

    #[test]
    fn being_at_an_edge_while_moving_inward_is_not_pinned() {
        // Sitting on the left edge and pushing right is ordinary motion. Taking
        // the device count here would over-report every movement that starts
        // from a screen edge.
        assert_eq!(local_delta((0, 500), (0, 500), (12, 0), MAC), (0, 0));
    }

    #[test]
    fn acceleration_rounding_away_a_tiny_move_sends_nothing() {
        // A slow nudge the OS rounded to no cursor movement. Sending the device
        // count would let a series of them walk the model off the screen while
        // the cursor had not moved at all.
        assert_eq!(local_delta((700, 500), (700, 500), (1, 1), MAC), (0, 0));
    }

    #[test]
    fn axes_are_decided_independently() {
        // Sliding along the top edge: y is pinned and pushing up, x is moving
        // normally. Each axis must pick its own source.
        assert_eq!(local_delta((700, 0), (740, 0), (90, -20), MAC), (40, -20));
    }

    #[test]
    fn a_stationary_mouse_reports_nothing() {
        assert_eq!(local_delta((1511, 981), (1511, 981), (0, 0), MAC), (0, 0));
    }

    #[test]
    fn deceleration_is_reported_too() {
        // The other half of acceleration: a fast flick moves the cursor further
        // than the device counts. The cursor is what the user sees, so it wins.
        assert_eq!(local_delta((100, 500), (400, 500), (150, 0), MAC), (300, 0));
    }

    #[test]
    fn desktop_bounds_unions_displays_including_negative_origins() {
        assert_eq!(desktop_bounds(&[]), None);
        assert_eq!(
            desktop_bounds(&[DisplayRect {
                x: 0,
                y: 0,
                w: 0,
                h: 100
            }]),
            None
        );

        let main = DisplayRect {
            x: 0,
            y: 0,
            w: 1512,
            h: 982,
        };
        let left = DisplayRect {
            x: -1920,
            y: -98,
            w: 1920,
            h: 1080,
        };
        let above = DisplayRect {
            x: 200,
            y: -1440,
            w: 2560,
            h: 1440,
        };

        assert_eq!(desktop_bounds(&[main]), Some(main));
        assert_eq!(
            desktop_bounds(&[left, main]),
            Some(DisplayRect {
                x: -1920,
                y: -98,
                w: 3432,
                h: 1080,
            })
        );
        assert_eq!(
            desktop_bounds(&[left, main, above]),
            Some(DisplayRect {
                x: -1920,
                y: -1440,
                w: 4680,
                h: 2422,
            })
        );
    }

    #[test]
    fn outer_edge_ignores_internal_seams_between_displays() {
        let left = DisplayRect {
            x: -1920,
            y: 0,
            w: 1920,
            h: 1080,
        };
        let main = DisplayRect {
            x: 0,
            y: 0,
            w: 1512,
            h: 982,
        };
        let displays = [left, main];

        // Interior of each display
        assert_eq!(is_on_outer_edge(-960, 500, &displays, 1), (false, false));
        assert_eq!(is_on_outer_edge(700, 500, &displays, 1), (false, false));

        // Internal seam between left (x=-1) and main (x=0) at shared y=500
        assert_eq!(is_on_outer_edge(-1, 500, &displays, 1), (false, false));
        assert_eq!(is_on_outer_edge(0, 500, &displays, 1), (false, false));

        // Staggered overhang: left display extends below main (y=982..1080),
        // so x=-1 at y=1050 IS an outer right edge.
        assert_eq!(is_on_outer_edge(-1, 1050, &displays, 1), (true, false));

        // Far outer edges of the combined desktop
        assert_eq!(is_on_outer_edge(-1920, 500, &displays, 1), (true, false));
        assert_eq!(is_on_outer_edge(1511, 500, &displays, 1), (true, false));
        assert_eq!(is_on_outer_edge(700, 0, &displays, 1), (false, true));
        assert_eq!(is_on_outer_edge(700, 981, &displays, 1), (false, true));
        assert_eq!(is_on_outer_edge(-1920, 0, &displays, 1), (true, true));
    }

    #[test]
    fn local_delta_handles_negative_origin_bounds() {
        let neg = Bounds {
            x: -1920,
            y: -1080,
            width: 1920,
            height: 1080,
        };
        // Normal motion in negative coordinates
        assert_eq!(
            local_delta((-500, -500), (-480, -510), (40, -20), neg),
            (20, -10)
        );
        // Pinned on negative outer edges
        assert_eq!(
            local_delta((-1920, -500), (-1920, -500), (-25, 0), neg),
            (-25, 0)
        );
        assert_eq!(local_delta((-1, -500), (-1, -500), (25, 0), neg), (25, 0));
        assert_eq!(
            local_delta((-500, -1080), (-500, -1080), (0, -25), neg),
            (0, -25)
        );
        assert_eq!(local_delta((-500, -1), (-500, -1), (0, 25), neg), (0, 25));
        // Moving inward from a negative edge does not use device fallback
        assert_eq!(
            local_delta((-1920, -500), (-1920, -500), (15, 0), neg),
            (0, 0)
        );
    }

    #[test]
    fn local_delta_displays_does_not_hand_off_at_internal_seam() {
        let displays = [
            DisplayRect {
                x: -1920,
                y: 0,
                w: 1920,
                h: 1080,
            },
            DisplayRect {
                x: 0,
                y: 0,
                w: 1512,
                h: 982,
            },
        ];

        // Pushing right at the internal seam (x=-1, y=500) must NOT fall back
        // to device counts; only the far outer right edge (x=1511) should.
        assert_eq!(
            local_delta_displays((-1, 500), (-1, 500), (30, 0), &displays),
            (0, 0)
        );
        assert_eq!(
            local_delta_displays((0, 500), (0, 500), (-30, 0), &displays),
            (0, 0)
        );

        // Far left and far right outer edges DO fall back to device counts.
        assert_eq!(
            local_delta_displays((-1920, 500), (-1920, 500), (-30, 0), &displays),
            (-30, 0)
        );
        assert_eq!(
            local_delta_displays((1511, 500), (1511, 500), (30, 0), &displays),
            (30, 0)
        );

        // Staggered overhang edge on the taller left display DOES fall back.
        assert_eq!(
            local_delta_displays((-1, 1050), (-1, 1050), (30, 0), &displays),
            (30, 0)
        );
    }
}
