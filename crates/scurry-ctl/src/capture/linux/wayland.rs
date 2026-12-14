//! Wayland input capture backend via `xdg-desktop-portal`
//! (`org.freedesktop.portal.InputCapture`) and pure-Rust `reis` (EIS).

use std::collections::HashMap;
use std::os::unix::net::UnixStream;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{mpsc, Arc, Mutex};
use std::thread::JoinHandle;

use anyhow::{anyhow, Context, Result};
use ashpd::desktop::input_capture::{
    ActivatedBarrier, Barrier, BarrierID, BarrierPosition, Capabilities, CreateSession2Options,
    CreateSessionOptions, InputCapture, ReleaseOptions, StartOptions,
};
use futures::StreamExt;
use reis::ei;
use reis::event::{DeviceCapability, EiEvent};
use scurry_proto::{Edge, KeyState, MouseState};

use crate::capture::linux::{
    current_focus, return_focus_home, set_desktop_rect, spawn_writer, ControlMsg, ControlSender,
    Outbound,
};
use crate::capture::linux_keymap::{evdev_button_bit, KeyTracker};
use crate::capture::{desktop_bounds, DisplayRect};
use crate::ipc::DaemonState;
use crate::transport::Dongle;

/// A single outer-edge pointer barrier segment in Wayland logical desktop
/// coordinates, using the portal's inclusive endpoint convention.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct BarrierSpec {
    pub x1: i32,
    pub y1: i32,
    pub x2: i32,
    pub y2: i32,
    pub edge: Edge,
}

/// Subtract a list of half-open intervals `[c0, c1)` from `[base.0, base.1)`.
fn subtract_intervals(base: (i32, i32), cuts: &[(i32, i32)]) -> Vec<(i32, i32)> {
    let mut parts = if base.0 < base.1 {
        vec![base]
    } else {
        return Vec::new();
    };
    for &(c0, c1) in cuts {
        if c0 >= c1 {
            continue;
        }
        let mut next = Vec::with_capacity(parts.len());
        for (a, b) in parts {
            if c1 <= a || c0 >= b {
                next.push((a, b));
            } else {
                if a < c0 {
                    next.push((a, c0));
                }
                if c1 < b {
                    next.push((c1, b));
                }
            }
        }
        parts = next;
    }
    parts
}

/// Compute outer-edge pointer barriers for the union of `displays`, excluding
/// internal seams shared between adjacent monitors.
pub fn compute_outer_barriers(displays: &[DisplayRect]) -> Vec<BarrierSpec> {
    let valid: Vec<DisplayRect> = displays
        .iter()
        .copied()
        .filter(|d| d.w > 0 && d.h > 0)
        .collect();
    let mut barriers = Vec::new();

    for (i, d) in valid.iter().enumerate() {
        let x0 = d.x;
        let x1 = d.x.saturating_add(d.w);
        let y0 = d.y;
        let y1 = d.y.saturating_add(d.h);

        // Left edge (x = x0): covered by any display containing x0 - 1.
        let left_cuts: Vec<(i32, i32)> = valid
            .iter()
            .enumerate()
            .filter(|&(j, o)| j != i && o.x < x0 && o.x.saturating_add(o.w) >= x0)
            .map(|(_, o)| (o.y, o.y.saturating_add(o.h)))
            .collect();
        for (a, b) in subtract_intervals((y0, y1), &left_cuts) {
            barriers.push(BarrierSpec {
                x1: x0,
                y1: a,
                x2: x0,
                y2: b - 1,
                edge: Edge::Left,
            });
        }

        // Right edge (x = x1): covered by any display containing x1.
        let right_cuts: Vec<(i32, i32)> = valid
            .iter()
            .enumerate()
            .filter(|&(j, o)| j != i && o.x <= x1 && o.x.saturating_add(o.w) > x1)
            .map(|(_, o)| (o.y, o.y.saturating_add(o.h)))
            .collect();
        for (a, b) in subtract_intervals((y0, y1), &right_cuts) {
            barriers.push(BarrierSpec {
                x1,
                y1: a,
                x2: x1,
                y2: b - 1,
                edge: Edge::Right,
            });
        }

        // Top edge (y = y0): covered by any display containing y0 - 1.
        let top_cuts: Vec<(i32, i32)> = valid
            .iter()
            .enumerate()
            .filter(|&(j, o)| j != i && o.y < y0 && o.y.saturating_add(o.h) >= y0)
            .map(|(_, o)| (o.x, o.x.saturating_add(o.w)))
            .collect();
        for (a, b) in subtract_intervals((x0, x1), &top_cuts) {
            barriers.push(BarrierSpec {
                x1: a,
                y1: y0,
                x2: b - 1,
                y2: y0,
                edge: Edge::Top,
            });
        }

        // Bottom edge (y = y1): covered by any display containing y1.
        let bottom_cuts: Vec<(i32, i32)> = valid
            .iter()
            .enumerate()
            .filter(|&(j, o)| j != i && o.y <= y1 && o.y.saturating_add(o.h) > y1)
            .map(|(_, o)| (o.x, o.x.saturating_add(o.w)))
            .collect();
        for (a, b) in subtract_intervals((x0, x1), &bottom_cuts) {
            barriers.push(BarrierSpec {
                x1: a,
                y1,
                x2: b - 1,
                y2: y1,
                edge: Edge::Bottom,
            });
        }
    }

    barriers
}

/// Nudge the released cursor slightly inward from the triggered barrier edge so
/// releasing capture does not immediately re-trigger the same barrier.
fn release_cursor_position(pos: (f32, f32), edge: Option<Edge>) -> (f64, f64) {
    let (x, y) = (pos.0 as f64, pos.1 as f64);
    match edge {
        Some(Edge::Left) => (x + 2.0, y),
        Some(Edge::Right) => (x - 2.0, y),
        Some(Edge::Top) => (x, y + 2.0),
        Some(Edge::Bottom) => (x, y - 2.0),
        None => (x, y),
    }
}

/// Convert a libei discrete scroll delta (in 120ths of a detent) into a signed
/// HID wheel/pan step count.
fn discrete_to_steps(v120: i32) -> i8 {
    if v120 == 0 {
        return 0;
    }
    let steps = v120 / 120;
    let steps = if steps == 0 { v120.signum() } else { steps };
    steps.clamp(i8::MIN as i32, i8::MAX as i32) as i8
}

fn clamp_i16(v: i32) -> i16 {
    v.clamp(i16::MIN as i32, i16::MAX as i32) as i16
}

fn clamp_i8(v: i32) -> i8 {
    v.clamp(i8::MIN as i32, i8::MAX as i32) as i8
}

struct ActiveCapture {
    activation_id: Option<u32>,
    cursor_pos: Option<(f32, f32)>,
    edge: Option<Edge>,
}

/// Start the Wayland portal + EIS capture thread.
///
/// Waits for the portal session, zones, pointer barriers, and EIS handshake to
/// succeed before returning `Ok`, so `linux::install` can fall back to X11 if
/// the compositor does not support `org.freedesktop.portal.InputCapture`.
pub(super) fn start(
    dongle: Arc<Mutex<Dongle>>,
    state: Arc<DaemonState>,
) -> Result<(ControlSender, JoinHandle<()>, Arc<AtomicBool>)> {
    let writer = spawn_writer(dongle)?;
    let (ctrl_tx, ctrl_rx) = tokio::sync::mpsc::unbounded_channel::<ControlMsg>();
    let (ready_tx, ready_rx) = mpsc::sync_channel::<Result<()>>(1);
    let finished = Arc::new(AtomicBool::new(false));
    let finished_flag = Arc::clone(&finished);

    let thread = std::thread::Builder::new()
        .name("scurry-capture-wayland".into())
        .spawn(move || {
            let rt = match tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
            {
                Ok(rt) => rt,
                Err(e) => {
                    let _ = ready_tx.send(Err(anyhow!("building tokio runtime: {e}")));
                    finished_flag.store(true, Ordering::SeqCst);
                    return;
                }
            };
            rt.block_on(run_portal(writer, state, ctrl_rx, ready_tx));
            finished_flag.store(true, Ordering::SeqCst);
        })
        .context("spawning Wayland capture thread")?;

    match ready_rx.recv() {
        Ok(Ok(())) => Ok((ControlSender::Wayland(ctrl_tx), thread, finished)),
        Ok(Err(e)) => {
            let _ = thread.join();
            Err(e)
        }
        Err(_) => {
            let _ = thread.join();
            Err(anyhow!("Wayland capture thread exited during startup"))
        }
    }
}

async fn install_barriers(
    portal: &InputCapture,
    session: &ashpd::desktop::Session<InputCapture>,
) -> Result<(Vec<DisplayRect>, HashMap<u32, BarrierSpec>)> {
    let zones = portal
        .zones(session, Default::default())
        .await
        .context("requesting InputCapture zones")?
        .response()
        .context("reading InputCapture zones response")?;

    let displays: Vec<DisplayRect> = zones
        .regions()
        .iter()
        .map(|r| DisplayRect {
            x: r.x_offset(),
            y: r.y_offset(),
            w: r.width() as i32,
            h: r.height() as i32,
        })
        .collect();
    set_desktop_rect(&displays);

    let specs = compute_outer_barriers(&displays);
    let mut barrier_map = HashMap::with_capacity(specs.len());
    let mut barriers = Vec::with_capacity(specs.len());
    for (idx, spec) in specs.into_iter().enumerate() {
        let raw_id = (idx + 1) as u32;
        if let Some(id) = BarrierID::new(raw_id) {
            barrier_map.insert(raw_id, spec);
            barriers.push(Barrier::new(
                id,
                BarrierPosition::new(spec.x1, spec.y1, spec.x2, spec.y2),
            ));
        }
    }

    if !barriers.is_empty() {
        let resp = portal
            .set_pointer_barriers(session, &barriers, zones.zone_set(), Default::default())
            .await
            .context("setting InputCapture pointer barriers")?
            .response()
            .context("reading SetPointerBarriers response")?;
        if !resp.failed_barriers().is_empty() {
            eprintln!(
                "wayland capture: {} of {} pointer barriers rejected by compositor",
                resp.failed_barriers().len(),
                barriers.len()
            );
        }
    }

    Ok((displays, barrier_map))
}

async fn run_portal(
    tx: mpsc::SyncSender<Outbound>,
    state: Arc<DaemonState>,
    mut ctrl_rx: tokio::sync::mpsc::UnboundedReceiver<ControlMsg>,
    ready_tx: mpsc::SyncSender<Result<()>>,
) {
    let init = async {
        let portal = InputCapture::new()
            .await
            .context("connecting to org.freedesktop.portal.InputCapture")?;

        let caps = Capabilities::KEYBOARD | Capabilities::POINTER;
        let session = match portal
            .create_session2(CreateSession2Options::default())
            .await
        {
            Ok(sess) => {
                portal
                    .start(&sess, None, StartOptions::default().set_capabilities(caps))
                    .await
                    .context("starting InputCapture v2 session")?
                    .response()
                    .context("InputCapture session start denied or failed")?;
                sess
            }
            Err(ashpd::Error::RequiresVersion(_, _)) => {
                let (sess, _caps) = portal
                    .create_session(None, CreateSessionOptions::default().set_capabilities(caps))
                    .await
                    .context("creating InputCapture v1 session")?;
                sess
            }
            Err(e) => return Err(anyhow!("creating InputCapture session: {e}")),
        };

        let (displays, barrier_map) = install_barriers(&portal, &session).await?;

        let ei_fd = portal
            .connect_to_eis(&session, Default::default())
            .await
            .context("connecting to EIS via InputCapture portal")?;
        let stream = UnixStream::from(ei_fd);
        stream
            .set_nonblocking(true)
            .context("setting EIS socket non-blocking")?;
        let ei_ctx = ei::Context::new(stream).context("creating EIS context")?;
        let _ = ei_ctx.flush();
        let (_conn, ei_events) = ei_ctx
            .handshake_tokio("scurry", ei::handshake::ContextType::Receiver)
            .await
            .map_err(|e| anyhow!("EIS handshake failed: {e}"))?;

        Ok((portal, session, displays, barrier_map, ei_ctx, ei_events))
    }
    .await;

    let (portal, session, displays, mut barrier_map, ei_ctx, mut ei_events) = match init {
        Ok(v) => v,
        Err(e) => {
            let _ = ready_tx.send(Err(e));
            return;
        }
    };

    let streams_and_enable = async {
        let activated_stream = portal
            .receive_activated()
            .await
            .context("subscribing to Activated signal")?;
        let deactivated_stream = portal
            .receive_deactivated()
            .await
            .context("subscribing to Deactivated signal")?;
        let disabled_stream = portal
            .receive_disabled()
            .await
            .context("subscribing to Disabled signal")?;
        let zones_changed_stream = portal
            .receive_zones_changed()
            .await
            .context("subscribing to ZonesChanged signal")?;

        portal
            .enable(&session, Default::default())
            .await
            .context("enabling InputCapture session")?;

        Ok::<_, anyhow::Error>((
            activated_stream,
            deactivated_stream,
            disabled_stream,
            zones_changed_stream,
        ))
    }
    .await;

    let (
        mut activated_stream,
        mut deactivated_stream,
        mut disabled_stream,
        mut zones_changed_stream,
    ) = match streams_and_enable {
        Ok(v) => {
            let _ = ready_tx.send(Ok(()));
            v
        }
        Err(e) => {
            let _ = session.close().await;
            let _ = ready_tx.send(Err(e));
            return;
        }
    };

    let mut active: Option<ActiveCapture> = None;
    let mut tracker = KeyTracker::new();
    let mut rem_x = 0.0f32;
    let mut rem_y = 0.0f32;
    let mut scroll_rem_x = 0.0f32;
    let mut scroll_rem_y = 0.0f32;
    let mut last_dongle_pos: Option<(i32, i32)> =
        desktop_bounds(&displays).map(|b| (b.x + b.w / 2, b.y + b.h / 2));

    loop {
        tokio::select! {
            Some(msg) = ctrl_rx.recv() => {
                match msg {
                    ControlMsg::Focus(0) => {
                        if let Some(act) = active.take() {
                            tracker.clear();
                            let _ = tx.try_send(Outbound::Key(KeyState::default().encode()));
                            let _ = tx.try_send(Outbound::Mouse(MouseState::default().encode()));
                            let mut opts = ReleaseOptions::default()
                                .set_activation_id(act.activation_id);
                            if let Some(pos) = act.cursor_pos {
                                let (rx, ry) = release_cursor_position(pos, act.edge);
                                opts = opts.set_cursor_position((rx, ry));
                                last_dongle_pos = Some((rx.round() as i32, ry.round() as i32));
                            }
                            let _ = portal.release(&session, opts).await;
                        }
                    }
                    ControlMsg::Focus(_) => {}
                    ControlMsg::Resync => {
                        if let Ok((d, m)) = install_barriers(&portal, &session).await {
                            barrier_map = m;
                            last_dongle_pos = desktop_bounds(&d)
                                .map(|b| (b.x + b.w / 2, b.y + b.h / 2));
                        }
                    }
                    ControlMsg::Stop => break,
                }
            }

            Some(activated) = activated_stream.next() => {
                let edge = match activated.barrier_id() {
                    Some(ActivatedBarrier::Barrier(id)) => {
                        barrier_map.get(&id.get()).map(|b| b.edge)
                    }
                    _ => None,
                };
                let cursor_pos = activated.cursor_position();
                active = Some(ActiveCapture {
                    activation_id: activated.activation_id(),
                    cursor_pos,
                    edge,
                });
                rem_x = 0.0;
                rem_y = 0.0;
                scroll_rem_x = 0.0;
                scroll_rem_y = 0.0;

                // Wayland does not report global pointer motion while local, so
                // advance the dongle's virtual pointer to the triggered barrier
                // edge and nudge it outward to cross onto the adjacent screen.
                if current_focus() == 0 {
                    let (nudge_x, nudge_y) = match edge {
                        Some(Edge::Left) => (-16, 0),
                        Some(Edge::Right) => (16, 0),
                        Some(Edge::Top) => (0, -16),
                        Some(Edge::Bottom) => (0, 16),
                        None => (0, 0),
                    };
                    let (base_dx, base_dy) = match (last_dongle_pos, cursor_pos) {
                        (Some((lx, ly)), Some((cx, cy))) => {
                            (cx.round() as i32 - lx, cy.round() as i32 - ly)
                        }
                        _ => (0, 0),
                    };
                    if let Some((cx, cy)) = cursor_pos {
                        last_dongle_pos = Some((cx.round() as i32, cy.round() as i32));
                    }
                    let dx = base_dx.saturating_add(nudge_x);
                    let dy = base_dy.saturating_add(nudge_y);
                    if dx != 0 || dy != 0 {
                        let st = MouseState {
                            buttons: tracker.buttons(),
                            dx: clamp_i16(dx),
                            dy: clamp_i16(dy),
                            wheel: 0,
                            pan: 0,
                        };
                        let _ = tx.try_send(Outbound::Mouse(st.encode()));
                    }
                }
            }

            Some(_deactivated) = deactivated_stream.next() => {
                active = None;
                tracker.clear();
                let _ = tx.try_send(Outbound::Key(KeyState::default().encode()));
                let _ = tx.try_send(Outbound::Mouse(MouseState::default().encode()));
            }

            Some(_disabled) = disabled_stream.next() => {
                eprintln!("wayland capture: session disabled by portal");
                break;
            }

            Some(_changed) = zones_changed_stream.next() => {
                if let Ok((_d, m)) = install_barriers(&portal, &session).await {
                    barrier_map = m;
                }
            }

            ei_item = ei_events.next() => {
                let Some(ei_item) = ei_item else {
                    eprintln!("wayland capture: EIS stream ended");
                    break;
                };
                let ev = match ei_item {
                    Ok(ev) => ev,
                    Err(e) => {
                        eprintln!("wayland capture: EIS error: {e}");
                        break;
                    }
                };
                match ev {
                    EiEvent::SeatAdded(seat_event) => {
                        seat_event.seat.bind_capabilities(
                            DeviceCapability::Pointer
                                | DeviceCapability::Keyboard
                                | DeviceCapability::Button
                                | DeviceCapability::Scroll,
                        );
                        let _ = ei_ctx.flush();
                    }
                    EiEvent::Disconnected(_) => {
                        eprintln!("wayland capture: EIS disconnected");
                        break;
                    }
                    EiEvent::PointerMotion(ev) if active.is_some() => {
                        rem_x += ev.dx;
                        rem_y += ev.dy;
                        let dx = rem_x.trunc() as i32;
                        let dy = rem_y.trunc() as i32;
                        rem_x -= dx as f32;
                        rem_y -= dy as f32;
                        if dx != 0 || dy != 0 {
                            let st = MouseState {
                                buttons: tracker.buttons(),
                                dx: clamp_i16(dx),
                                dy: clamp_i16(dy),
                                wheel: 0,
                                pan: 0,
                            };
                            let _ = tx.try_send(Outbound::Mouse(st.encode()));
                        }
                    }
                    EiEvent::Button(ev) if active.is_some() => {
                        if let Some(bit) = evdev_button_bit(ev.button) {
                            let pressed = ev.state == ei::button::ButtonState::Press;
                            if tracker.on_button(bit, pressed) {
                                let st = MouseState {
                                    buttons: tracker.buttons(),
                                    ..MouseState::default()
                                };
                                let _ = tx.try_send(Outbound::Mouse(st.encode()));
                            }
                        }
                    }
                    EiEvent::ScrollDiscrete(ev) if active.is_some() => {
                        let wheel = discrete_to_steps(-ev.discrete_dy);
                        let pan = discrete_to_steps(ev.discrete_dx);
                        if wheel != 0 || pan != 0 {
                            let st = MouseState {
                                buttons: tracker.buttons(),
                                dx: 0,
                                dy: 0,
                                wheel,
                                pan,
                            };
                            let _ = tx.try_send(Outbound::Mouse(st.encode()));
                        }
                    }
                    EiEvent::ScrollDelta(ev) if active.is_some() => {
                        scroll_rem_x += ev.dx;
                        scroll_rem_y += ev.dy;
                        let steps_y = (scroll_rem_y / 15.0).trunc() as i32;
                        let steps_x = (scroll_rem_x / 15.0).trunc() as i32;
                        scroll_rem_y -= (steps_y as f32) * 15.0;
                        scroll_rem_x -= (steps_x as f32) * 15.0;
                        let wheel = clamp_i8(-steps_y);
                        let pan = clamp_i8(steps_x);
                        if wheel != 0 || pan != 0 {
                            let st = MouseState {
                                buttons: tracker.buttons(),
                                dx: 0,
                                dy: 0,
                                wheel,
                                pan,
                            };
                            let _ = tx.try_send(Outbound::Mouse(st.encode()));
                        }
                    }
                    EiEvent::KeyboardKey(ev) if active.is_some() => {
                        let pressed = ev.state == ei::keyboard::KeyState::Press;
                        let changed = tracker.on_evdev_key(ev.key, pressed);
                        if pressed && tracker.is_return_home() {
                            eprintln!(
                                "emergency return-home hotkey pressed; returning focus to local"
                            );
                            tracker.clear();
                            let _ = tx.try_send(Outbound::Key(KeyState::default().encode()));
                            let _ = tx.try_send(Outbound::Mouse(MouseState::default().encode()));
                            if let Some(act) = active.take() {
                                let mut opts = ReleaseOptions::default()
                                    .set_activation_id(act.activation_id);
                                if let Some(pos) = act.cursor_pos {
                                    opts = opts.set_cursor_position(release_cursor_position(
                                        pos, act.edge,
                                    ));
                                }
                                let _ = portal.release(&session, opts).await;
                            }
                            return_focus_home(&state);
                        } else if changed {
                            let _ = tx.try_send(Outbound::Key(tracker.key_state().encode()));
                        }
                    }
                    _ => {}
                }
            }
        }
    }

    if let Some(act) = active.take() {
        let mut opts = ReleaseOptions::default().set_activation_id(act.activation_id);
        if let Some(pos) = act.cursor_pos {
            opts = opts.set_cursor_position(release_cursor_position(pos, act.edge));
        }
        let _ = portal.release(&session, opts).await;
    }
    let _ = portal.disable(&session, Default::default()).await;
    let _ = session.close().await;
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn single_display_produces_four_outer_barriers() {
        let d = DisplayRect {
            x: 0,
            y: 0,
            w: 1920,
            h: 1080,
        };
        let barriers = compute_outer_barriers(&[d]);
        assert_eq!(barriers.len(), 4);
        assert!(barriers.contains(&BarrierSpec {
            x1: 0,
            y1: 0,
            x2: 0,
            y2: 1079,
            edge: Edge::Left,
        }));
        assert!(barriers.contains(&BarrierSpec {
            x1: 1920,
            y1: 0,
            x2: 1920,
            y2: 1079,
            edge: Edge::Right,
        }));
        assert!(barriers.contains(&BarrierSpec {
            x1: 0,
            y1: 0,
            x2: 1919,
            y2: 0,
            edge: Edge::Top,
        }));
        assert!(barriers.contains(&BarrierSpec {
            x1: 0,
            y1: 1080,
            x2: 1919,
            y2: 1080,
            edge: Edge::Bottom,
        }));
    }

    #[test]
    fn side_by_side_displays_omit_internal_seam() {
        let left = DisplayRect {
            x: 0,
            y: 0,
            w: 1920,
            h: 1080,
        };
        let right = DisplayRect {
            x: 1920,
            y: 0,
            w: 1920,
            h: 1080,
        };
        let barriers = compute_outer_barriers(&[left, right]);
        // Neither display should have a barrier at the shared internal seam x = 1920.
        assert!(!barriers.iter().any(|b| b.x1 == 1920 && b.x2 == 1920));
        // Outer left (x=0), outer right (x=3840), plus top and bottom on both.
        assert!(barriers.iter().any(|b| b.edge == Edge::Left && b.x1 == 0));
        assert!(barriers
            .iter()
            .any(|b| b.edge == Edge::Right && b.x1 == 3840));
        assert_eq!(barriers.len(), 6);
    }

    #[test]
    fn staggered_displays_keep_overhang_as_outer_barrier() {
        let taller_left = DisplayRect {
            x: -1920,
            y: 0,
            w: 1920,
            h: 1080,
        };
        let shorter_right = DisplayRect {
            x: 0,
            y: 0,
            w: 1512,
            h: 982,
        };
        let barriers = compute_outer_barriers(&[taller_left, shorter_right]);
        // The shared seam [0, 982) at x=0 is excluded, but the overhang [982, 1080)
        // on the taller left monitor remains an outer right barrier.
        assert!(barriers.contains(&BarrierSpec {
            x1: 0,
            y1: 982,
            x2: 0,
            y2: 1079,
            edge: Edge::Right,
        }));
        assert!(!barriers
            .iter()
            .any(|b| b.edge == Edge::Left && b.x1 == 0 && b.y1 == 0));
    }

    #[test]
    fn discrete_scroll_converts_v120_units() {
        assert_eq!(discrete_to_steps(0), 0);
        assert_eq!(discrete_to_steps(120), 1);
        assert_eq!(discrete_to_steps(-120), -1);
        assert_eq!(discrete_to_steps(360), 3);
        assert_eq!(discrete_to_steps(60), 1);
        assert_eq!(discrete_to_steps(-30), -1);
    }

    #[test]
    fn release_cursor_nudges_inward_from_barrier_edge() {
        assert_eq!(
            release_cursor_position((0.0, 500.0), Some(Edge::Left)),
            (2.0, 500.0)
        );
        assert_eq!(
            release_cursor_position((1920.0, 500.0), Some(Edge::Right)),
            (1918.0, 500.0)
        );
        assert_eq!(
            release_cursor_position((500.0, 0.0), Some(Edge::Top)),
            (500.0, 2.0)
        );
        assert_eq!(
            release_cursor_position((500.0, 1080.0), Some(Edge::Bottom)),
            (500.0, 1078.0)
        );
    }
}
