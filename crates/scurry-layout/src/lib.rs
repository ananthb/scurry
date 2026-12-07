//! The virtual desktop and the rules for moving a pointer across it.
//!
//! # Model
//!
//! Every screen is a rectangle placed in one shared virtual coordinate space,
//! and the pointer has a single virtual position. Whichever screen contains
//! that position holds focus.
//!
//! The alternative — naming explicit left/right neighbours per screen, as
//! Synergy does — is simpler to configure but cannot express a 1080p display
//! sitting halfway up the side of a 4K one. Absolute placement gets mismatched
//! resolutions and staggered arrangements for free, and reduces handoff to a
//! point-in-rectangle test.
//!
//! # Gaps
//!
//! Screens need not tile the plane. If motion lands the pointer in empty space
//! it is clamped to the edge of the screen it was already on, so the pointer
//! can never be lost somewhere with no screen to draw it.
//!
//! # Why no_std
//!
//! This engine runs on the dongle, not only on the controller, so the standalone
//! variant can route without any host software at all. That rules out `String`
//! and `Vec`: screens live in a fixed array and names in a fixed byte buffer.

#![cfg_attr(not(feature = "std"), no_std)]
#![forbid(unsafe_code)]

use scurry_proto::Edge;

/// One local screen plus up to four bonded targets, matching the dongle's
/// connection table.
pub const MAX_SCREENS: usize = 5;

/// Screen names are fixed-width so the engine needs no allocator.
pub const NAME_LEN: usize = 16;

/// How far inside the destination edge an arriving pointer is placed.
///
/// Without this the pointer lands exactly on the boundary, so one pixel of
/// reverse motion crosses straight back and focus oscillates -- observed
/// flapping between two machines every 20ms. The inset is hysteresis: you have
/// to mean it to come back.
pub const ARRIVAL_INSET: i32 = 12;

/// One screen in the virtual desktop.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Screen {
    /// Node id this screen is reached through. The controller's own screen
    /// uses [`Screen::LOCAL`].
    pub node: u8,
    name: [u8; NAME_LEN],
    pub x: i32,
    pub y: i32,
    pub width: i32,
    pub height: i32,
}

impl Screen {
    /// Node id meaning "the controller's own display" — input stays local and
    /// is never sent to the radio.
    pub const LOCAL: u8 = 0;

    pub fn new(node: u8, name: &str, x: i32, y: i32, width: i32, height: i32) -> Self {
        let mut buf = [0u8; NAME_LEN];
        let src = name.as_bytes();
        let n = if src.len() > NAME_LEN {
            NAME_LEN
        } else {
            src.len()
        };
        buf[..n].copy_from_slice(&src[..n]);
        Self {
            node,
            name: buf,
            x,
            y,
            width,
            height,
        }
    }

    /// The name, minus trailing padding. Invalid UTF-8 (only possible if a
    /// name was truncated mid-codepoint) degrades to empty rather than
    /// panicking.
    pub fn name(&self) -> &str {
        let end = self.name.iter().position(|&b| b == 0).unwrap_or(NAME_LEN);
        core::str::from_utf8(&self.name[..end]).unwrap_or("")
    }

    pub fn contains(&self, x: i32, y: i32) -> bool {
        x >= self.x && x < self.x + self.width && y >= self.y && y < self.y + self.height
    }

    fn clamp(&self, x: i32, y: i32) -> (i32, i32) {
        (
            x.clamp(self.x, self.x + self.width - 1),
            y.clamp(self.y, self.y + self.height - 1),
        )
    }

    /// Where along `edge` the point (x, y) sits, as a fraction of that edge's
    /// length scaled to u16.
    ///
    /// This is what makes handoff feel continuous between screens of different
    /// sizes: leaving a 2160-tall screen 30% of the way down arrives 30% of the
    /// way down a 1080-tall one, rather than at an absolute pixel row that may
    /// not even exist on the neighbour.
    fn ratio_along(&self, edge: Edge, x: i32, y: i32) -> u16 {
        let (offset, span) = match edge {
            Edge::Left | Edge::Right => (y - self.y, self.height),
            Edge::Top | Edge::Bottom => (x - self.x, self.width),
        };
        if span <= 1 {
            return 0;
        }
        let clamped = offset.clamp(0, span - 1) as i64;
        ((clamped * u16::MAX as i64) / (span - 1) as i64) as u16
    }

    /// Which edge of this screen a point sits closest to.
    ///
    /// Used when the pointer is pulled back onto the local screen from a
    /// machine that went away: the side it lands on is the side that machine
    /// was on.
    fn nearest_edge(&self, x: i32, y: i32) -> Edge {
        let left = x - self.x;
        let right = (self.x + self.width - 1) - x;
        let top = y - self.y;
        let bottom = (self.y + self.height - 1) - y;
        let min = left.min(right).min(top).min(bottom);
        if min == left {
            Edge::Left
        } else if min == right {
            Edge::Right
        } else if min == top {
            Edge::Top
        } else {
            Edge::Bottom
        }
    }

    /// Inverse of [`Screen::ratio_along`]: a point on `edge` at `ratio`.
    fn point_on(&self, edge: Edge, ratio: u16) -> (i32, i32) {
        let along = |span: i32| -> i32 {
            if span <= 1 {
                return 0;
            }
            ((ratio as i64 * (span - 1) as i64) / u16::MAX as i64) as i32
        };
        match edge {
            Edge::Left => (self.x, self.y + along(self.height)),
            Edge::Right => (self.x + self.width - 1, self.y + along(self.height)),
            Edge::Top => (self.x + along(self.width), self.y),
            Edge::Bottom => (self.x + along(self.width), self.y + self.height - 1),
        }
    }
}

/// What the caller must do after feeding motion in.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Motion {
    /// Pointer stayed put on the same screen.
    Stayed { node: u8, x: i32, y: i32 },
    /// Pointer crossed onto another screen. The caller must tell `from` to
    /// release its buttons, then tell `to` the pointer arrived.
    Crossed {
        from: u8,
        to: u8,
        /// Edge of the *destination* the pointer arrives at.
        edge: Edge,
        ratio: u16,
        x: i32,
        y: i32,
    },
}

/// Why a set of screens could not form a usable desktop.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LayoutError {
    Empty,
    TooMany,
    NoLocalScreen,
    /// Two screens claim overlapping virtual space, so containment would be
    /// ambiguous and handoff non-deterministic.
    Overlap,
    DuplicateNode(u8),
}

impl core::fmt::Display for LayoutError {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        match self {
            LayoutError::Empty => write!(f, "layout has no screens"),
            LayoutError::TooMany => write!(f, "layout has more than {MAX_SCREENS} screens"),
            LayoutError::NoLocalScreen => {
                write!(f, "layout has no local screen (node {})", Screen::LOCAL)
            }
            LayoutError::Overlap => write!(f, "two screens overlap in virtual space"),
            LayoutError::DuplicateNode(n) => write!(f, "node id {n} is used by two screens"),
        }
    }
}

#[cfg(feature = "std")]
impl std::error::Error for LayoutError {}

/// The virtual desktop plus the current pointer position.
#[derive(Debug, Clone, Copy)]
pub struct Layout {
    screens: [Screen; MAX_SCREENS],
    count: usize,
    current: usize,
    x: i32,
    y: i32,
    /// Bit N set means node N can currently receive input. The pointer refuses
    /// to cross onto a screen whose machine is not connected, because there is
    /// nothing there to move: it would look like the pointer had stuck to an
    /// edge and stopped responding.
    available: u32,
}

impl Layout {
    /// Build a desktop, rejecting arrangements whose handoff would be ambiguous.
    pub fn new(screens: &[Screen]) -> Result<Self, LayoutError> {
        if screens.is_empty() {
            return Err(LayoutError::Empty);
        }
        if screens.len() > MAX_SCREENS {
            return Err(LayoutError::TooMany);
        }
        let local = screens
            .iter()
            .position(|s| s.node == Screen::LOCAL)
            .ok_or(LayoutError::NoLocalScreen)?;

        for (i, a) in screens.iter().enumerate() {
            for b in &screens[i + 1..] {
                if a.node == b.node {
                    return Err(LayoutError::DuplicateNode(a.node));
                }
                let disjoint = a.x + a.width <= b.x
                    || b.x + b.width <= a.x
                    || a.y + a.height <= b.y
                    || b.y + b.height <= a.y;
                if !disjoint {
                    return Err(LayoutError::Overlap);
                }
            }
        }

        let mut buf = [Screen::new(0, "", 0, 0, 1, 1); MAX_SCREENS];
        buf[..screens.len()].copy_from_slice(screens);

        let (x, y) = (
            screens[local].x + screens[local].width / 2,
            screens[local].y + screens[local].height / 2,
        );
        Ok(Self {
            screens: buf,
            count: screens.len(),
            current: local,
            x,
            y,
            // Optimistic until told otherwise, so a layout works before anyone
            // reports connection state.
            available: u32::MAX,
        })
    }

    /// Declare which nodes can receive input. Node 0 is the local screen and is
    /// always available regardless of the mask.
    pub fn set_available(&mut self, mask: u32) {
        self.available = mask | 1;
    }

    fn is_available(&self, node: u8) -> bool {
        node == Screen::LOCAL || (self.available & (1u32 << (node as u32 & 31))) != 0
    }

    pub fn screens(&self) -> &[Screen] {
        &self.screens[..self.count]
    }

    /// The screen currently holding the pointer.
    pub fn active(&self) -> &Screen {
        &self.screens[self.current]
    }

    /// True while input should be handled by the controller's own machine.
    pub fn is_local(&self) -> bool {
        self.active().node == Screen::LOCAL
    }

    pub fn position(&self) -> (i32, i32) {
        (self.x, self.y)
    }

    /// Bring the pointer home if it is standing on a screen that can no longer
    /// receive input.
    ///
    /// [`Layout::advance`] checks availability of the screen being *entered*,
    /// which is not enough: the pointer can already be on a machine when that
    /// machine goes away. Motion within it then takes the fast path, stays put,
    /// and every report is addressed to a connection that no longer exists.
    /// Input goes nowhere, with nothing on screen to say why, until the user
    /// happens to push back towards their own machine.
    ///
    /// It lands at the point on the local screen nearest to where it was, not
    /// at the centre. The controller has its own cursor parked against the edge
    /// the pointer left by, so the nearest point is usually exactly where that
    /// cursor already is -- and centring would put the two ends a screen-width
    /// apart with nothing to re-anchor them until the next crossing.
    pub fn home_if_stranded(&mut self) -> Option<Motion> {
        let from = self.active().node;
        if self.is_available(from) {
            return None;
        }
        let local = self.screens[..self.count]
            .iter()
            .position(|s| s.node == Screen::LOCAL)?;

        let dest = self.screens[local];
        let (px, py) = dest.clamp(self.x, self.y);
        let edge = dest.nearest_edge(px, py);
        let ratio = dest.ratio_along(edge, px, py);

        self.current = local;
        self.x = px;
        self.y = py;
        Some(Motion::Crossed {
            from,
            to: Screen::LOCAL,
            edge,
            ratio,
            x: px,
            y: py,
        })
    }

    /// Apply relative motion and report whether the pointer changed screens.
    pub fn advance(&mut self, dx: i32, dy: i32) -> Motion {
        let from = self.active().node;
        let (nx, ny) = (self.x + dx, self.y + dy);

        if self.active().contains(nx, ny) {
            self.x = nx;
            self.y = ny;
            return Motion::Stayed {
                node: from,
                x: nx,
                y: ny,
            };
        }

        if let Some(idx) = self.screens[..self.count]
            .iter()
            .position(|s| s.contains(nx, ny) && self.is_available(s.node))
        {
            // Which edge of the destination did we come in through? Derive it
            // from the direction of travel rather than from geometry, so a
            // diagonal flick into a corner picks the dominant axis instead of
            // an arbitrary one.
            let edge = if dx.abs() >= dy.abs() {
                if dx > 0 {
                    Edge::Left
                } else {
                    Edge::Right
                }
            } else if dy > 0 {
                Edge::Top
            } else {
                Edge::Bottom
            };

            // The ratio must be measured on the screen being *left*, not the
            // one being entered. Measuring it on the destination would just
            // reinterpret the same absolute coordinate in the destination's
            // frame, which is the bug proportional handoff exists to avoid.
            //
            // The exit point is the motion clamped back onto the source, which
            // is more faithful than the pre-move position when a fast diagonal
            // overshoots well past the boundary.
            let src = self.active();
            let (ex, ey) = src.clamp(nx, ny);
            let ratio = src.ratio_along(edge.opposite(), ex, ey);

            let dest = &self.screens[idx];
            let (ax, ay) = dest.point_on(edge, ratio);
            // Step inside the edge so reverse jitter does not re-cross.
            let inset = ARRIVAL_INSET.min(dest.width / 4).min(dest.height / 4);
            let (px, py) = match edge {
                Edge::Left => (ax + inset, ay),
                Edge::Right => (ax - inset, ay),
                Edge::Top => (ax, ay + inset),
                Edge::Bottom => (ax, ay - inset),
            };
            let (px, py) = dest.clamp(px, py);

            self.current = idx;
            self.x = px;
            self.y = py;
            return Motion::Crossed {
                from,
                to: dest.node,
                edge,
                ratio,
                x: px,
                y: py,
            };
        }

        // Empty space: hold the pointer against the edge it ran into.
        let (cx, cy) = self.active().clamp(nx, ny);
        self.x = cx;
        self.y = cy;
        Motion::Stayed {
            node: from,
            x: cx,
            y: cy,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn screen(node: u8, name: &str, x: i32, y: i32, w: i32, h: i32) -> Screen {
        Screen::new(node, name, x, y, w, h)
    }

    /// Local 1000x1000 at origin, a neighbour of the same size to its right.
    fn pair() -> Layout {
        Layout::new(&[
            screen(Screen::LOCAL, "mac", 0, 0, 1000, 1000),
            screen(1, "linux", 1000, 0, 1000, 1000),
        ])
        .unwrap()
    }

    #[test]
    fn starts_centred_on_the_local_screen() {
        let l = pair();
        assert!(l.is_local());
        assert_eq!(l.position(), (500, 500));
    }

    #[test]
    fn names_round_trip_and_truncate_safely() {
        assert_eq!(screen(0, "mac", 0, 0, 1, 1).name(), "mac");
        // Longer than NAME_LEN: truncated, never panicking.
        let long = screen(0, "a-very-long-screen-name-indeed", 0, 0, 1, 1);
        assert_eq!(long.name().len(), NAME_LEN);
    }

    #[test]
    fn motion_within_a_screen_does_not_hand_off() {
        let mut l = pair();
        assert_eq!(
            l.advance(10, -20),
            Motion::Stayed {
                node: 0,
                x: 510,
                y: 480
            }
        );
        assert!(l.is_local());
    }

    #[test]
    fn crossing_right_lands_on_the_neighbours_left_edge() {
        let mut l = pair();
        match l.advance(600, 0) {
            Motion::Crossed {
                from, to, edge, x, ..
            } => {
                assert_eq!((from, to), (0, 1));
                assert_eq!(edge, Edge::Left);
                assert_eq!(x, 1000 + ARRIVAL_INSET, "arrives inset from the left edge");
            }
            other => panic!("expected a crossing, got {other:?}"),
        }
        assert!(!l.is_local());
    }

    #[test]
    fn arrival_inset_stops_focus_flapping() {
        // The bug this prevents: landing exactly on the boundary meant one
        // pixel of reverse motion crossed straight back, and focus oscillated
        // between two machines every 20ms.
        let mut l = pair();
        assert!(matches!(l.advance(600, 0), Motion::Crossed { .. }));
        for _ in 0..(ARRIVAL_INSET - 1) {
            match l.advance(-1, 0) {
                Motion::Stayed { node, .. } => assert_eq!(node, 1, "must stay on the neighbour"),
                other => panic!("jitter must not re-cross, got {other:?}"),
            }
        }
        // Deliberate motion past the inset still crosses back.
        assert!(matches!(l.advance(-4, 0), Motion::Crossed { to: 0, .. }));
    }

    #[test]
    fn handoff_is_reversible() {
        let mut l = pair();
        l.advance(600, 0);
        assert!(!l.is_local());
        match l.advance(-600, 0) {
            Motion::Crossed { from, to, edge, .. } => {
                assert_eq!((from, to), (1, 0));
                assert_eq!(edge, Edge::Right);
            }
            other => panic!("expected a crossing back, got {other:?}"),
        }
        assert!(l.is_local());
    }

    #[test]
    fn vertical_position_is_preserved_proportionally() {
        // A 1000-tall screen handing off to a 500-tall one: leaving at 25% down
        // must arrive at 25% down, not at absolute row 250 of a shorter screen.
        let mut l = Layout::new(&[
            screen(Screen::LOCAL, "tall", 0, 0, 1000, 1000),
            screen(1, "short", 1000, 0, 1000, 500),
        ])
        .unwrap();
        l.advance(0, -250);
        match l.advance(600, 0) {
            Motion::Crossed { y, .. } => {
                assert!((120..=130).contains(&y), "arrived at y={y}, expected ~125");
            }
            other => panic!("expected a crossing, got {other:?}"),
        }
    }

    #[test]
    fn pointer_is_clamped_at_the_desktop_boundary() {
        let mut l = pair();
        assert_eq!(
            l.advance(-9999, 0),
            Motion::Stayed {
                node: 0,
                x: 0,
                y: 500
            }
        );
        assert!(l.is_local(), "must not fall off the edge of the world");
    }

    #[test]
    fn does_not_cross_onto_a_disconnected_machine() {
        // Crossing to a machine that cannot receive input looks like the
        // pointer sticking to an edge and going dead. Clamp instead, exactly as
        // if the screen were not there.
        let mut l = pair();
        l.set_available(0); // nothing but the local screen
        assert_eq!(
            l.advance(600, 0),
            Motion::Stayed {
                node: 0,
                x: 999,
                y: 500
            }
        );
        assert!(l.is_local());

        // And crosses again once that machine connects.
        l.set_available(1 << 1);
        assert!(matches!(l.advance(600, 0), Motion::Crossed { to: 1, .. }));
    }

    #[test]
    fn a_screen_going_away_under_the_pointer_brings_it_home() {
        // The bug: advance() only checks availability of the screen being
        // entered, so a machine disconnecting while the pointer was on it left
        // the pointer parked there. Every report went to a dead connection and
        // input died silently.
        let mut l = pair();
        l.advance(600, 0);
        assert!(!l.is_local());

        l.set_available(0); // the neighbour dropped off
        match l.home_if_stranded() {
            Some(Motion::Crossed { from, to, .. }) => assert_eq!((from, to), (1, 0)),
            other => panic!("expected the pointer to come home, got {other:?}"),
        }
        assert!(l.is_local());
    }

    #[test]
    fn coming_home_lands_beside_the_screen_that_went_away() {
        // Not the centre. The controller's own cursor is parked against the
        // edge the pointer left by, and centring would put the two ends a
        // screen-width apart with nothing to re-anchor them.
        let mut l = pair();
        l.advance(600, 0); // onto the neighbour, which is to the right
        l.set_available(0);
        l.home_if_stranded().unwrap();
        let (x, _) = l.position();
        assert_eq!(
            x, 999,
            "must land against the right edge of the local screen"
        );
    }

    #[test]
    fn a_healthy_screen_is_left_alone() {
        // It runs on every poll, so it must be free and silent in the normal
        // case.
        let mut l = pair();
        l.advance(600, 0);
        assert!(l.home_if_stranded().is_none());
        assert!(
            !l.is_local(),
            "must not drag the pointer off a working screen"
        );
    }

    #[test]
    fn being_home_already_is_never_stranded() {
        // Node 0 is always available, so this must terminate rather than
        // repeatedly trying to rescue itself.
        let mut l = pair();
        l.set_available(0);
        assert!(l.home_if_stranded().is_none());
    }

    #[test]
    fn the_local_screen_is_always_available() {
        // Even with an empty mask the pointer must be able to come home, or a
        // dropped connection would strand input on a machine that is gone.
        let mut l = pair();
        l.advance(600, 0);
        assert!(!l.is_local());
        l.set_available(0);
        assert!(matches!(l.advance(-600, 0), Motion::Crossed { to: 0, .. }));
        assert!(l.is_local());
    }

    #[test]
    fn gaps_do_not_swallow_the_pointer() {
        let mut l = Layout::new(&[
            screen(Screen::LOCAL, "mac", 0, 0, 1000, 1000),
            screen(1, "far", 5000, 0, 1000, 1000),
        ])
        .unwrap();
        assert_eq!(
            l.advance(2000, 0),
            Motion::Stayed {
                node: 0,
                x: 999,
                y: 500
            }
        );
        assert!(l.is_local());
    }

    #[test]
    fn diagonal_entry_picks_the_dominant_axis() {
        let mut l = Layout::new(&[
            screen(Screen::LOCAL, "mac", 0, 0, 1000, 1000),
            screen(1, "below", 0, 1000, 1000, 1000),
        ])
        .unwrap();
        match l.advance(50, 600) {
            Motion::Crossed { edge, .. } => assert_eq!(edge, Edge::Top),
            other => panic!("expected a crossing, got {other:?}"),
        }
    }

    #[test]
    fn rejects_ambiguous_desktops() {
        assert_eq!(Layout::new(&[]).unwrap_err(), LayoutError::Empty);
        assert_eq!(
            Layout::new(&[screen(3, "remote-only", 0, 0, 100, 100)]).unwrap_err(),
            LayoutError::NoLocalScreen
        );
        assert_eq!(
            Layout::new(&[
                screen(Screen::LOCAL, "a", 0, 0, 1000, 1000),
                screen(1, "b", 999, 0, 1000, 1000),
            ])
            .unwrap_err(),
            LayoutError::Overlap
        );
        assert_eq!(
            Layout::new(&[
                screen(Screen::LOCAL, "a", 0, 0, 100, 100),
                screen(Screen::LOCAL, "b", 500, 0, 100, 100),
            ])
            .unwrap_err(),
            LayoutError::DuplicateNode(0)
        );
    }

    #[test]
    fn rejects_more_screens_than_the_dongle_can_hold() {
        let many: [Screen; MAX_SCREENS + 1] =
            core::array::from_fn(|i| screen(i as u8, "s", i as i32 * 200, 0, 100, 100));
        assert_eq!(Layout::new(&many).unwrap_err(), LayoutError::TooMany);
    }

    #[test]
    fn edge_ratio_round_trips_through_the_wire_type() {
        let s = screen(1, "s", 0, 0, 1920, 1080);
        for y in [0, 1, 539, 540, 1078, 1079] {
            let r = s.ratio_along(Edge::Left, 0, y);
            let (_, back) = s.point_on(Edge::Left, r);
            assert!((back - y).abs() <= 1, "y={y} came back as {back}");
        }
    }
}
