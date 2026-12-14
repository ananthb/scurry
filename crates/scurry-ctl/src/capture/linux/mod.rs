//! Linux input capture, supporting Wayland (`xdg-desktop-portal` InputCapture +
//! EIS) and X11 (XInput2 + RandR + XFixes).

pub mod wayland;
pub mod x11;

use std::sync::atomic::{AtomicBool, AtomicU8, Ordering};
use std::sync::{mpsc, Arc, Mutex};
use std::thread::JoinHandle;
use std::time::Duration;

use anyhow::{anyhow, Context, Result};
use scurry_proto::{kind, KeyState, MouseState};

use crate::capture::{desktop_bounds, DisplayRect};
use crate::ipc::DaemonState;
use crate::transport::Dongle;

/// Outbound HID report sent from a capture backend to the dedicated writer
/// thread so capture loops never block on serial or BLE I/O.
pub(super) enum Outbound {
    Mouse([u8; MouseState::WIRE_LEN]),
    Key([u8; KeyState::WIRE_LEN]),
}

/// Control messages delivered from the dongle reader thread or caller into the
/// active capture backend thread.
pub(super) enum ControlMsg {
    Focus(u8),
    Resync,
    Stop,
}

/// Backend-agnostic handle for sending [`ControlMsg`]s to the active capture
/// thread and waking it immediately.
pub(super) enum ControlSender {
    X11 {
        tx: mpsc::Sender<ControlMsg>,
        wake_fd: std::os::fd::OwnedFd,
    },
    Wayland(tokio::sync::mpsc::UnboundedSender<ControlMsg>),
}

impl ControlSender {
    pub(super) fn send(&self, msg: ControlMsg) {
        match self {
            ControlSender::X11 { tx, wake_fd } => {
                let _ = tx.send(msg);
                x11::wake_pipe(wake_fd);
            }
            ControlSender::Wayland(tx) => {
                let _ = tx.send(msg);
            }
        }
    }
}

/// Node currently holding the pointer, as last announced by the dongle. `0` is
/// this machine.
static FOCUS: AtomicU8 = AtomicU8::new(0);

/// Active backend control channel, if capture is currently installed.
static ACTIVE_CTRL: Mutex<Option<Arc<ControlSender>>> = Mutex::new(None);

/// Cached bounding rectangle of the local Linux desktop across all active
/// monitors (populated by RandR on X11 or portal `GetZones` on Wayland).
static DESKTOP_RECT: Mutex<Option<DisplayRect>> = Mutex::new(None);

/// Update the cached local desktop bounding rect from a slice of displays.
pub(super) fn set_desktop_rect(displays: &[DisplayRect]) {
    let bounds = desktop_bounds(displays);
    let mut guard = DESKTOP_RECT.lock().unwrap_or_else(|e| e.into_inner());
    *guard = bounds;
}

/// Spawn the bounded non-blocking dongle writer thread shared by both backends.
pub(super) fn spawn_writer(link: Arc<Mutex<Dongle>>) -> Result<mpsc::SyncSender<Outbound>> {
    let (tx, rx) = mpsc::sync_channel::<Outbound>(256);
    std::thread::Builder::new()
        .name("scurry-capture-tx".into())
        .spawn(move || {
            while let Ok(msg) = rx.recv() {
                let Ok(mut l) = link.lock() else {
                    continue;
                };
                let _ = match msg {
                    Outbound::Mouse(buf) => l.send(kind::MOUSE, &buf),
                    Outbound::Key(buf) => l.send(kind::KEY, &buf),
                };
            }
        })
        .context("spawning capture sender thread")?;
    Ok(tx)
}

/// Return the currently announced focus node.
pub(super) fn current_focus() -> u8 {
    FOCUS.load(Ordering::Relaxed)
}

/// Force local focus (e.g. when the emergency return-home hotkey is pressed).
pub(super) fn return_focus_home(state: &DaemonState) {
    FOCUS.store(0, Ordering::Relaxed);
    state.focus.store(0, Ordering::Relaxed);
}

/// Apply a `FOCUS` announcement from the dongle.
///
/// The firmware re-announces the active node periodically, so repeated values
/// are ignored before waking the backend thread.
pub fn set_focus(node: u8) {
    let previous = FOCUS.swap(node, Ordering::Relaxed);
    if previous == node {
        return;
    }
    eprintln!("focus -> node {node}");
    let ctrl = ACTIVE_CTRL
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .clone();
    if let Some(ctrl) = ctrl {
        ctrl.send(ControlMsg::Focus(node));
    }
}

/// Trigger a cursor/monitor resync after `SET_CONFIG` or a dongle reconnect.
pub fn resync_cursor() {
    let ctrl = ACTIVE_CTRL
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .clone();
    if let Some(ctrl) = ctrl {
        ctrl.send(ControlMsg::Resync);
    }
}

/// Bounding rectangle `(x, y, width, height)` of the local desktop across all
/// active monitors.
///
/// Returns the cached rectangle populated by the active capture backend, or
/// queries RandR directly on X11 if capture has not been installed yet.
pub fn local_desktop_rect() -> Option<(i32, i32, i32, i32)> {
    if let Some(r) = *DESKTOP_RECT.lock().unwrap_or_else(|e| e.into_inner()) {
        return Some((r.x, r.y, r.w, r.h));
    }
    if env_non_empty("DISPLAY") {
        if let Some(r) = x11::query_desktop_rect() {
            let mut guard = DESKTOP_RECT.lock().unwrap_or_else(|e| e.into_inner());
            *guard = Some(r);
            return Some((r.x, r.y, r.w, r.h));
        }
    }
    None
}

/// Opaque handle keeping Linux input capture alive. Dropping it stops the
/// capture thread, ungrabs/releases input, and restores the cursor.
pub struct CaptureHandle {
    ctrl: Arc<ControlSender>,
    thread: Option<JoinHandle<()>>,
    finished: Arc<AtomicBool>,
}

impl CaptureHandle {
    fn is_finished(&self) -> bool {
        self.finished.load(Ordering::SeqCst)
    }
}

impl Drop for CaptureHandle {
    fn drop(&mut self) {
        {
            let mut active = ACTIVE_CTRL.lock().unwrap_or_else(|e| e.into_inner());
            if active.as_ref().is_some_and(|c| Arc::ptr_eq(c, &self.ctrl)) {
                *active = None;
            }
        }
        self.ctrl.send(ControlMsg::Stop);
        if let Some(handle) = self.thread.take() {
            let _ = handle.join();
        }
        FOCUS.store(0, Ordering::Relaxed);
    }
}

fn env_non_empty(name: &str) -> bool {
    std::env::var_os(name).is_some_and(|v| !v.is_empty())
}

/// Install Linux input capture in a background thread and return a handle.
///
/// Selects Wayland (`xdg-desktop-portal` InputCapture + EIS) when
/// `WAYLAND_DISPLAY` is set, falling back to X11 if the compositor does not
/// provide `org.freedesktop.portal.InputCapture` and `DISPLAY` is available.
pub fn install(dongle: Arc<Mutex<Dongle>>, state: Arc<DaemonState>) -> Result<CaptureHandle> {
    let has_wayland = env_non_empty("WAYLAND_DISPLAY");
    let has_x11 = env_non_empty("DISPLAY");

    if !has_wayland && !has_x11 {
        return Err(anyhow!(
            "no graphical session detected: neither WAYLAND_DISPLAY nor DISPLAY is set"
        ));
    }

    let (ctrl, thread, finished) = if has_wayland {
        match wayland::start(Arc::clone(&dongle), Arc::clone(&state)) {
            Ok(started) => {
                eprintln!("linux capture: using Wayland (xdg-desktop-portal InputCapture + EIS)");
                started
            }
            Err(wayland_err) => {
                if has_x11 {
                    eprintln!(
                        "Wayland InputCapture unavailable ({wayland_err:#}); falling back to X11"
                    );
                    let started = x11::start(Arc::clone(&dongle), Arc::clone(&state))
                        .context("X11 fallback capture failed")?;
                    eprintln!("linux capture: using X11 (XInput2 + RandR)");
                    started
                } else {
                    return Err(anyhow!(
                        "Wayland input capture failed: {wayland_err:#}\n\
                         Ensure xdg-desktop-portal is running with a compositor backend that \
                         supports org.freedesktop.portal.InputCapture (e.g. GNOME 45+, KDE \
                         Plasma 6.1+, or a wlroots/Hyprland portal with InputCapture)."
                    ));
                }
            }
        }
    } else {
        let started = x11::start(Arc::clone(&dongle), Arc::clone(&state))?;
        eprintln!("linux capture: using X11 (XInput2 + RandR)");
        started
    };

    let ctrl = Arc::new(ctrl);
    {
        let mut active = ACTIVE_CTRL.lock().unwrap_or_else(|e| e.into_inner());
        *active = Some(Arc::clone(&ctrl));
    }

    let handle = CaptureHandle {
        ctrl,
        thread: Some(thread),
        finished,
    };

    super::watch(&dongle, &state)?;
    Ok(handle)
}

static STOP_REQUESTED: AtomicBool = AtomicBool::new(false);

extern "C" fn on_signal(_sig: libc::c_int) {
    STOP_REQUESTED.store(true, Ordering::SeqCst);
}

/// Capture local Linux input and forward it to the dongle until interrupted
/// (`SIGINT`/`SIGTERM`) or the capture thread exits.
pub fn run(dongle: Arc<Mutex<Dongle>>, state: Arc<DaemonState>) -> Result<()> {
    STOP_REQUESTED.store(false, Ordering::SeqCst);
    let handle = install(dongle, state)?;
    unsafe {
        libc::signal(libc::SIGINT, on_signal as *const () as libc::sighandler_t);
        libc::signal(libc::SIGTERM, on_signal as *const () as libc::sighandler_t);
    }
    eprintln!("capturing; move the pointer off a screen edge to hand over");
    while !STOP_REQUESTED.load(Ordering::SeqCst) && !handle.is_finished() {
        std::thread::sleep(Duration::from_millis(50));
    }
    drop(handle);
    Ok(())
}
