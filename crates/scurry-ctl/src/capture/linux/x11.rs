//! X11 input capture backend using pure-Rust `x11rb` (XInput2 + RandR + XFixes).

use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{mpsc, Arc, Mutex};
use std::thread::JoinHandle;

use anyhow::{anyhow, Context, Result};
use scurry_proto::{KeyState, MouseState};
use x11rb::connection::Connection;
use x11rb::protocol::randr::{self, ConnectionExt as _};
use x11rb::protocol::xfixes::ConnectionExt as _;
use x11rb::protocol::xinput::{self, ConnectionExt as _, Fp3232, XIEventMask};
use x11rb::protocol::xproto::{self, ConnectionExt as _, GrabMode};
use x11rb::protocol::Event;
use x11rb::rust_connection::RustConnection;

use crate::capture::linux::{
    return_focus_home, set_desktop_rect, spawn_writer, ControlMsg, ControlSender, Outbound,
};
use crate::capture::linux_keymap::{x11_button_bit, KeyTracker};
use crate::capture::{desktop_bounds, local_delta_displays, DisplayRect};
use crate::ipc::DaemonState;
use crate::transport::Dongle;

/// XI2 device ID representing all master devices (avoids duplicate events from
/// both master and slave devices).
const XI_ALL_MASTER_DEVICES: u16 = 1;

/// Write a single byte to the wakeup pipe so `poll()` returns immediately.
pub(super) fn wake_pipe(fd: &OwnedFd) {
    let b = 1u8;
    unsafe {
        let _ = libc::write(fd.as_raw_fd(), (&b as *const u8).cast(), 1);
    }
}

fn drain_pipe(fd: &OwnedFd) {
    let mut buf = [0u8; 64];
    loop {
        let n = unsafe { libc::read(fd.as_raw_fd(), buf.as_mut_ptr().cast(), buf.len()) };
        if n <= 0 {
            break;
        }
    }
}

fn make_nonblocking_pipe() -> Result<(OwnedFd, OwnedFd)> {
    let mut fds = [-1i32; 2];
    if unsafe { libc::pipe(fds.as_mut_ptr()) } != 0 {
        return Err(anyhow!(
            "creating wakeup pipe: {}",
            std::io::Error::last_os_error()
        ));
    }
    let rx = unsafe { OwnedFd::from_raw_fd(fds[0]) };
    let tx = unsafe { OwnedFd::from_raw_fd(fds[1]) };
    for fd in [&rx, &tx] {
        let flags = unsafe { libc::fcntl(fd.as_raw_fd(), libc::F_GETFL) };
        if flags >= 0 {
            let _ = unsafe { libc::fcntl(fd.as_raw_fd(), libc::F_SETFL, flags | libc::O_NONBLOCK) };
        }
    }
    Ok((rx, tx))
}

fn query_displays(
    conn: &RustConnection,
    root: xproto::Window,
    screen_num: usize,
) -> Vec<DisplayRect> {
    let mut rects = Vec::new();
    if let Ok(cookie) = conn.randr_get_screen_resources_current(root) {
        if let Ok(res) = cookie.reply() {
            for &crtc in &res.crtcs {
                if let Ok(c_cookie) = conn.randr_get_crtc_info(crtc, res.config_timestamp) {
                    if let Ok(info) = c_cookie.reply() {
                        if info.width > 0 && info.height > 0 && !info.outputs.is_empty() {
                            rects.push(DisplayRect {
                                x: info.x as i32,
                                y: info.y as i32,
                                w: info.width as i32,
                                h: info.height as i32,
                            });
                        }
                    }
                }
            }
        }
    }
    if rects.is_empty() {
        let screen = &conn.setup().roots[screen_num];
        rects.push(DisplayRect {
            x: 0,
            y: 0,
            w: screen.width_in_pixels as i32,
            h: screen.height_in_pixels as i32,
        });
    }
    rects
}

/// Synchronously query the X11 desktop bounding rect via RandR (used when
/// `local_desktop_rect()` is called before capture is installed).
pub(super) fn query_desktop_rect() -> Option<DisplayRect> {
    let (conn, screen_num) = RustConnection::connect(None).ok()?;
    let root = conn.setup().roots[screen_num].root;
    let displays = query_displays(&conn, root, screen_num);
    desktop_bounds(&displays)
}

/// Extract raw X (axis 0) and Y (axis 1) relative deltas from an XInput2
/// `RawMotionEvent`'s valuator bitmask and `Fp3232` axis values.
pub(crate) fn extract_raw_deltas(mask: &[u32], values: &[Fp3232]) -> (f64, f64) {
    let mut dx = 0.0f64;
    let mut dy = 0.0f64;
    let mut val_idx = 0usize;
    for (word_idx, &word) in mask.iter().enumerate() {
        for bit in 0..32usize {
            if (word & (1u32 << bit)) != 0 {
                let axis = word_idx * 32 + bit;
                if let Some(v) = values.get(val_idx) {
                    let f = v.integral as f64 + (v.frac as f64) / 4_294_967_296.0;
                    if axis == 0 {
                        dx = f;
                    } else if axis == 1 {
                        dy = f;
                    }
                }
                val_idx += 1;
            }
        }
    }
    (dx, dy)
}

/// Map X11 scroll button details (4..=7) to `(wheel, pan)`.
pub(crate) fn scroll_from_x11_button(detail: u32) -> Option<(i8, i8)> {
    Some(match detail {
        4 => (1, 0),  // scroll up
        5 => (-1, 0), // scroll down
        6 => (0, -1), // scroll left
        7 => (0, 1),  // scroll right
        _ => return None,
    })
}

fn clamp_i16(v: i32) -> i16 {
    v.clamp(i16::MIN as i32, i16::MAX as i32) as i16
}

fn desktop_center(displays: &[DisplayRect]) -> (i32, i32) {
    desktop_bounds(displays)
        .map(|b| (b.x + b.w / 2, b.y + b.h / 2))
        .unwrap_or((0, 0))
}

struct X11Session {
    conn: RustConnection,
    root: xproto::Window,
    screen_num: usize,
    displays: Vec<DisplayRect>,
    remote: bool,
    grabbed: bool,
    cursor_hidden: bool,
    prev_pos: (i32, i32),
    park_pos: (i32, i32),
    rem_x: f64,
    rem_y: f64,
    tracker: KeyTracker,
    tx: mpsc::SyncSender<Outbound>,
    state: Arc<DaemonState>,
}

impl X11Session {
    fn enter_remote(&mut self) {
        if self.remote {
            return;
        }
        self.remote = true;
        self.park_pos = self.prev_pos;
        self.rem_x = 0.0;
        self.rem_y = 0.0;

        let _ = self.conn.grab_pointer(
            false,
            self.root,
            xproto::EventMask::NO_EVENT,
            GrabMode::ASYNC,
            GrabMode::ASYNC,
            x11rb::NONE,
            x11rb::NONE,
            x11rb::CURRENT_TIME,
        );
        let _ = self.conn.grab_keyboard(
            false,
            self.root,
            x11rb::CURRENT_TIME,
            GrabMode::ASYNC,
            GrabMode::ASYNC,
        );
        self.grabbed = true;

        if !self.cursor_hidden {
            let _ = self.conn.xfixes_hide_cursor(self.root);
            self.cursor_hidden = true;
        }

        let (cx, cy) = desktop_center(&self.displays);
        let _ = self
            .conn
            .warp_pointer(x11rb::NONE, self.root, 0, 0, 0, 0, cx as i16, cy as i16);
        let _ = self.conn.flush();
    }

    fn exit_remote(&mut self) {
        if self.grabbed {
            let _ = self.conn.ungrab_pointer(x11rb::CURRENT_TIME);
            let _ = self.conn.ungrab_keyboard(x11rb::CURRENT_TIME);
            self.grabbed = false;
        }
        if self.cursor_hidden {
            let _ = self.conn.xfixes_show_cursor(self.root);
            self.cursor_hidden = false;
        }
        if self.remote {
            self.remote = false;
            let (px, py) = self.park_pos;
            let _ =
                self.conn
                    .warp_pointer(x11rb::NONE, self.root, 0, 0, 0, 0, px as i16, py as i16);
            self.prev_pos = self.park_pos;
        }
        self.rem_x = 0.0;
        self.rem_y = 0.0;
        self.tracker.clear();
        self.refresh_displays();
        let _ = self.conn.flush();
    }

    fn refresh_displays(&mut self) {
        self.displays = query_displays(&self.conn, self.root, self.screen_num);
        set_desktop_rect(&self.displays);
    }

    fn resync(&mut self) {
        self.refresh_displays();
        if !self.remote {
            let (cx, cy) = desktop_center(&self.displays);
            self.prev_pos = (cx, cy);
            self.park_pos = (cx, cy);
            let _ =
                self.conn
                    .warp_pointer(x11rb::NONE, self.root, 0, 0, 0, 0, cx as i16, cy as i16);
            let _ = self.conn.flush();
        }
    }

    fn handle_event(&mut self, event: Event) {
        match event {
            Event::RandrScreenChangeNotify(_) | Event::RandrNotify(_) => {
                self.refresh_displays();
            }
            Event::XinputRawMotion(ev) => {
                let (fx, fy) = extract_raw_deltas(&ev.valuator_mask, &ev.axisvalues_raw);
                self.rem_x += fx;
                self.rem_y += fy;
                let rx = self.rem_x.trunc() as i32;
                let ry = self.rem_y.trunc() as i32;
                self.rem_x -= rx as f64;
                self.rem_y -= ry as f64;

                let (dx, dy) = if self.remote {
                    (rx, ry)
                } else {
                    let now = self
                        .conn
                        .query_pointer(self.root)
                        .ok()
                        .and_then(|c| c.reply().ok())
                        .map(|r| (r.root_x as i32, r.root_y as i32))
                        .unwrap_or(self.prev_pos);
                    let delta = local_delta_displays(self.prev_pos, now, (rx, ry), &self.displays);
                    self.prev_pos = now;
                    delta
                };

                if dx != 0 || dy != 0 {
                    let st = MouseState {
                        buttons: self.tracker.buttons(),
                        dx: clamp_i16(dx),
                        dy: clamp_i16(dy),
                        wheel: 0,
                        pan: 0,
                    };
                    let _ = self.tx.try_send(Outbound::Mouse(st.encode()));
                }
            }
            Event::XinputRawButtonPress(ev) => {
                if !self.remote {
                    return;
                }
                if let Some((wheel, pan)) = scroll_from_x11_button(ev.detail) {
                    let st = MouseState {
                        buttons: self.tracker.buttons(),
                        dx: 0,
                        dy: 0,
                        wheel,
                        pan,
                    };
                    let _ = self.tx.try_send(Outbound::Mouse(st.encode()));
                } else if let Some(bit) = x11_button_bit(ev.detail) {
                    if self.tracker.on_button(bit, true) {
                        let st = MouseState {
                            buttons: self.tracker.buttons(),
                            ..MouseState::default()
                        };
                        let _ = self.tx.try_send(Outbound::Mouse(st.encode()));
                    }
                }
            }
            Event::XinputRawButtonRelease(ev) => {
                if !self.remote {
                    return;
                }
                if let Some(bit) = x11_button_bit(ev.detail) {
                    if self.tracker.on_button(bit, false) {
                        let st = MouseState {
                            buttons: self.tracker.buttons(),
                            ..MouseState::default()
                        };
                        let _ = self.tx.try_send(Outbound::Mouse(st.encode()));
                    }
                }
            }
            Event::XinputRawKeyPress(ev) => {
                if !self.remote {
                    return;
                }
                let Some(evdev) = ev.detail.checked_sub(8) else {
                    return;
                };
                let changed = self.tracker.on_evdev_key(evdev, true);
                if self.tracker.is_return_home() {
                    eprintln!("emergency return-home hotkey pressed; returning focus to local");
                    self.tracker.clear();
                    let _ = self
                        .tx
                        .try_send(Outbound::Key(KeyState::default().encode()));
                    let _ = self
                        .tx
                        .try_send(Outbound::Mouse(MouseState::default().encode()));
                    self.exit_remote();
                    return_focus_home(&self.state);
                    return;
                }
                if changed {
                    let _ = self
                        .tx
                        .try_send(Outbound::Key(self.tracker.key_state().encode()));
                }
            }
            Event::XinputRawKeyRelease(ev) => {
                if !self.remote {
                    return;
                }
                let Some(evdev) = ev.detail.checked_sub(8) else {
                    return;
                };
                if self.tracker.on_evdev_key(evdev, false) {
                    let _ = self
                        .tx
                        .try_send(Outbound::Key(self.tracker.key_state().encode()));
                }
            }
            _ => {}
        }
    }
}

/// Start the X11 capture thread. Returns synchronously once the X11 connection,
/// XInput2, XFixes, and RandR setup have succeeded.
pub(super) fn start(
    dongle: Arc<Mutex<Dongle>>,
    state: Arc<DaemonState>,
) -> Result<(ControlSender, JoinHandle<()>, Arc<AtomicBool>)> {
    let (conn, screen_num) = RustConnection::connect(None).context("connecting to X11 display")?;
    let root = conn.setup().roots[screen_num].root;

    conn.xinput_xi_query_version(2, 2)
        .context("querying XInput2 extension")?
        .reply()
        .context("XInput2 2.2 is required for X11 input capture")?;
    conn.xfixes_query_version(4, 0)
        .context("querying XFixes extension")?
        .reply()
        .context("XFixes 4.0 is required to hide/show the X11 cursor")?;

    let displays = query_displays(&conn, root, screen_num);
    set_desktop_rect(&displays);

    let mask = xinput::EventMask {
        deviceid: XI_ALL_MASTER_DEVICES,
        mask: vec![
            XIEventMask::RAW_MOTION
                | XIEventMask::RAW_BUTTON_PRESS
                | XIEventMask::RAW_BUTTON_RELEASE
                | XIEventMask::RAW_KEY_PRESS
                | XIEventMask::RAW_KEY_RELEASE,
        ],
    };
    conn.xinput_xi_select_events(root, &[mask])
        .context("selecting XInput2 raw events on root window")?;
    let _ = conn.randr_select_input(
        root,
        randr::NotifyMask::SCREEN_CHANGE | randr::NotifyMask::CRTC_CHANGE,
    );
    conn.flush().context("flushing X11 setup")?;

    let init_pos = conn
        .query_pointer(root)
        .ok()
        .and_then(|c| c.reply().ok())
        .map(|r| (r.root_x as i32, r.root_y as i32))
        .unwrap_or_else(|| desktop_center(&displays));

    let tx = spawn_writer(dongle)?;
    let (ctrl_tx, ctrl_rx) = mpsc::channel::<ControlMsg>();
    let (wake_rx, wake_tx) = make_nonblocking_pipe()?;
    let finished = Arc::new(AtomicBool::new(false));
    let finished_flag = Arc::clone(&finished);

    let thread = std::thread::Builder::new()
        .name("scurry-capture-x11".into())
        .spawn(move || {
            let mut session = X11Session {
                conn,
                root,
                screen_num,
                displays,
                remote: false,
                grabbed: false,
                cursor_hidden: false,
                prev_pos: init_pos,
                park_pos: init_pos,
                rem_x: 0.0,
                rem_y: 0.0,
                tracker: KeyTracker::new(),
                tx,
                state,
            };

            let x11_fd = session.conn.stream().as_raw_fd();
            let wake_fd = wake_rx.as_raw_fd();

            'outer: loop {
                while let Ok(msg) = ctrl_rx.try_recv() {
                    match msg {
                        ControlMsg::Focus(0) => session.exit_remote(),
                        ControlMsg::Focus(_) => session.enter_remote(),
                        ControlMsg::Resync => session.resync(),
                        ControlMsg::Stop => break 'outer,
                    }
                }

                loop {
                    match session.conn.poll_for_event() {
                        Ok(Some(ev)) => session.handle_event(ev),
                        Ok(None) => break,
                        Err(e) => {
                            eprintln!("X11 capture error: {e}");
                            break 'outer;
                        }
                    }
                }

                let mut pfds = [
                    libc::pollfd {
                        fd: x11_fd,
                        events: libc::POLLIN,
                        revents: 0,
                    },
                    libc::pollfd {
                        fd: wake_fd,
                        events: libc::POLLIN,
                        revents: 0,
                    },
                ];
                let rc = unsafe { libc::poll(pfds.as_mut_ptr(), pfds.len() as libc::nfds_t, -1) };
                if rc < 0 {
                    let err = std::io::Error::last_os_error();
                    if err.kind() == std::io::ErrorKind::Interrupted {
                        continue;
                    }
                    eprintln!("X11 poll error: {err}");
                    break 'outer;
                }
                if pfds[1].revents & libc::POLLIN != 0 {
                    drain_pipe(&wake_rx);
                }
                if pfds[0].revents & (libc::POLLERR | libc::POLLHUP | libc::POLLNVAL) != 0 {
                    eprintln!("X11 display connection closed");
                    break 'outer;
                }
            }

            session.exit_remote();
            finished_flag.store(true, Ordering::SeqCst);
        })
        .context("spawning X11 capture thread")?;

    Ok((
        ControlSender::X11 {
            tx: ctrl_tx,
            wake_fd: wake_tx,
        },
        thread,
        finished,
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn extract_raw_deltas_decodes_fp3232_axes_0_and_1() {
        let mask = [0b11u32]; // axes 0 and 1
        let values = [
            Fp3232 {
                integral: 5,
                frac: 1 << 31, // +0.5
            },
            Fp3232 {
                integral: -3,
                frac: 0,
            },
        ];
        let (dx, dy) = extract_raw_deltas(&mask, &values);
        assert!((dx - 5.5).abs() < 1e-6);
        assert!((dy - -3.0).abs() < 1e-6);
    }

    #[test]
    fn extract_raw_deltas_handles_sparse_mask_with_only_y() {
        let mask = [0b10u32]; // only axis 1 present
        let values = [Fp3232 {
            integral: 12,
            frac: 0,
        }];
        let (dx, dy) = extract_raw_deltas(&mask, &values);
        assert_eq!(dx, 0.0);
        assert_eq!(dy, 12.0);
    }

    #[test]
    fn scroll_buttons_map_to_wheel_and_pan() {
        assert_eq!(scroll_from_x11_button(4), Some((1, 0)));
        assert_eq!(scroll_from_x11_button(5), Some((-1, 0)));
        assert_eq!(scroll_from_x11_button(6), Some((0, -1)));
        assert_eq!(scroll_from_x11_button(7), Some((0, 1)));
        assert_eq!(scroll_from_x11_button(1), None);
        assert_eq!(scroll_from_x11_button(8), None);
    }
}
