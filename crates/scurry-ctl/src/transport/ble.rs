//! The wireless link, as a BLE central.
//!
//! Experimental. The dongle grew a control service beside its HID one; this
//! connects to it and speaks the same framed protocol the cable speaks.
//!
//! # Why a thread with its own runtime
//!
//! btleplug is async and the rest of this program is not. Rather than colour
//! everything above with `async`, the whole BLE conversation lives on one
//! thread running a single-threaded tokio runtime, and the two sides exchange
//! bytes through channels. That also keeps CoreBluetooth's callbacks off the
//! event tap's thread, which matters: a tap that responds slowly gets disabled
//! by macOS.
//!
//! # Discovery is by name
//!
//! Not by service UUID. The advertisement is already full -- flags, TX power,
//! the 128-bit HID UUID and the name come to more than the 31 bytes an
//! advertisement holds -- so the control service's UUID is not in it. And
//! CoreBluetooth never discloses a peer's address, so that is not available to
//! match on either: every device on macOS reports 00:00:00:00:00:00.

use std::collections::VecDeque;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

use anyhow::{anyhow, bail, Result};
use btleplug::api::{Central, Manager as _, Peripheral as _, ScanFilter, WriteType};
use btleplug::platform::{Manager, Peripheral};
use futures::StreamExt;
use scurry_proto::{kind, Header, MouseState, HEADER_LEN, MAX_PAYLOAD};
use uuid::Uuid;

use super::{encode, Framer, Message};

/// 73637572-7279-4c49-4e4b-0000000000xx -- "scurry" and "LINK" in ASCII. Must
/// match the characteristics the firmware publishes.
///
/// The service's own UUID is not here: finding both characteristics is the
/// check that matters, and it gives a better answer when they are missing.
pub const CONTROL: Uuid = Uuid::from_u128(0x73637572_7279_4c49_4e4b_000000000002);
pub const EVENT: Uuid = Uuid::from_u128(0x73637572_7279_4c49_4e4b_000000000003);

/// Advertised name prefix. The firmware appends a per-board id.
const NAME_PREFIX: &str = "Scurry";

/// Minimum GATT write payload size (ATT_MTU 23 minus 3-byte ATT header).
const MIN_WRITE_CHUNK: usize = 20;

/// Reconnect backoff schedule: 500 ms -> 1 s -> 2 s -> 4 s (4 attempts).
const RECONNECT_MAX_ATTEMPTS: usize = 4;
const RECONNECT_BASE_MS: u64 = 500;
const RECONNECT_CAP_MS: u64 = 4_000;

/// Compute the GATT write chunk size from the negotiated ATT MTU.
///
/// ATT write commands carry a 3-byte header, so the usable payload is
/// `mtu - 3`, floored at the 20-byte spec minimum (ATT_MTU = 23).
fn write_chunk_size(mtu: u16) -> usize {
    (mtu as usize).saturating_sub(3).max(MIN_WRITE_CHUNK)
}

/// Exponential backoff delay for reconnect attempt `attempt` (0-indexed):
/// 500 ms -> 1 s -> 2 s -> 4 s (capped at 4 s).
fn reconnect_backoff(attempt: usize) -> Duration {
    let shift = attempt.min(10) as u32;
    let ms = RECONNECT_BASE_MS
        .saturating_mul(1u64 << shift)
        .min(RECONNECT_CAP_MS);
    Duration::from_millis(ms)
}

#[derive(Default)]
struct Inbox {
    queue: Mutex<VecDeque<Message>>,
    arrived: Condvar,
}

struct Shared {
    inbox: Inbox,
    /// Cleared when the BLE task exits for any reason. Read by `recv`, so a
    /// dropped link surfaces as a read error -- which is exactly what the tray
    /// already watches for to trigger a reattach.
    alive: AtomicBool,
    name: Mutex<String>,
}

pub struct Wireless {
    shared: Arc<Shared>,
    writes: tokio::sync::mpsc::UnboundedSender<Vec<u8>>,
    seq: u16,
}

impl Wireless {
    /// Scan, connect, subscribe. Blocks until the link is usable or fails.
    pub fn connect(timeout: Duration) -> Result<Self> {
        let shared = Arc::new(Shared {
            inbox: Inbox::default(),
            alive: AtomicBool::new(false),
            name: Mutex::new(String::new()),
        });
        let (writes, write_rx) = tokio::sync::mpsc::unbounded_channel::<Vec<u8>>();
        let (ready_tx, ready_rx) = std::sync::mpsc::channel::<Result<String, String>>();

        let task_shared = Arc::clone(&shared);
        std::thread::Builder::new()
            .name("scurry-ble".into())
            .spawn(move || {
                let rt = match tokio::runtime::Builder::new_current_thread()
                    .enable_all()
                    .build()
                {
                    Ok(rt) => rt,
                    Err(e) => {
                        let _ = ready_tx.send(Err(format!("starting the BLE runtime: {e}")));
                        return;
                    }
                };
                rt.block_on(run(timeout, ready_tx, write_rx, Arc::clone(&task_shared)));
                // Whatever ended it -- a disconnect, a failed write, the link
                // going out of range -- callers must find out by failing rather
                // than by blocking forever.
                task_shared.alive.store(false, Ordering::Relaxed);
                task_shared.inbox.arrived.notify_all();
            })
            .map_err(|e| anyhow!("spawning the BLE thread: {e}"))?;

        // The scan alone takes seconds, so wait generously past it before
        // deciding nothing is there.
        match ready_rx.recv_timeout(timeout + Duration::from_secs(10)) {
            Ok(Ok(name)) => {
                *shared.name.lock().unwrap_or_else(|e| e.into_inner()) = name;
                shared.alive.store(true, Ordering::Relaxed);
                Ok(Self {
                    shared,
                    writes,
                    seq: 0,
                })
            }
            Ok(Err(e)) => bail!("{e}"),
            Err(_) => bail!("the BLE thread did not report back"),
        }
    }

    /// A second handle on the same link, for the thread that only reads.
    ///
    /// Both handles share one inbox. That is sound because exactly one reader
    /// exists -- if a second appeared they would steal messages from each other,
    /// which is the bug the daemon's reply table exists to prevent one layer up.
    pub fn try_clone(&self) -> Self {
        Self {
            shared: Arc::clone(&self.shared),
            writes: self.writes.clone(),
            seq: 0,
        }
    }

    pub fn name(&self) -> String {
        self.shared
            .name
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }

    pub fn send(&mut self, kind: u8, payload: &[u8]) -> Result<()> {
        if payload.len() > MAX_PAYLOAD {
            bail!(
                "payload of {} bytes exceeds the dongle's buffer",
                payload.len()
            );
        }
        if !self.shared.alive.load(Ordering::Relaxed) {
            bail!("the wireless link is down");
        }
        let frame = encode(kind, self.seq, payload);
        self.seq = self.seq.wrapping_add(1);
        self.writes
            .send(frame)
            .map_err(|_| anyhow!("the wireless link is down"))
    }

    pub fn recv(&mut self, timeout: Duration) -> Result<Option<Message>> {
        let deadline = Instant::now() + timeout;
        let mut queue = self
            .shared
            .inbox
            .queue
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        loop {
            if let Some(msg) = queue.pop_front() {
                return Ok(Some(msg));
            }
            if !self.shared.alive.load(Ordering::Relaxed) {
                bail!("the wireless link dropped");
            }
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                return Ok(None);
            }
            let (q, _) = self
                .shared
                .inbox
                .arrived
                .wait_timeout(queue, remaining)
                .unwrap_or_else(|e| e.into_inner());
            queue = q;
        }
    }
}

type NotificationStream =
    std::pin::Pin<Box<dyn futures::Stream<Item = btleplug::api::ValueNotification> + Send>>;

async fn attach_session(
    peripheral: &Peripheral,
) -> Result<(btleplug::api::Characteristic, NotificationStream)> {
    let chars = peripheral.characteristics();
    let (Some(control), Some(event)) = (
        chars.iter().find(|c| c.uuid == CONTROL).cloned(),
        chars.iter().find(|c| c.uuid == EVENT).cloned(),
    ) else {
        bail!(
            "the dongle has no control service. Its firmware predates the wireless link, \
             or macOS is serving a cached service list -- forget the device in Bluetooth \
             settings and try again."
        );
    };

    peripheral
        .subscribe(&event)
        .await
        .map_err(|e| anyhow!("subscribing to the dongle's events: {e}"))?;
    let notifications = peripheral
        .notifications()
        .await
        .map_err(|e| anyhow!("opening the notification stream: {e}"))?;
    Ok((control, notifications))
}

async fn reconnect(
    peripheral: &Peripheral,
    name: &str,
    writes: &tokio::sync::mpsc::UnboundedReceiver<Vec<u8>>,
) -> Option<(btleplug::api::Characteristic, NotificationStream)> {
    for attempt in 0..RECONNECT_MAX_ATTEMPTS {
        if writes.is_closed() {
            return None;
        }
        let delay = reconnect_backoff(attempt);
        eprintln!(
            "wireless link to {name} interrupted; reconnecting in {}ms (attempt {}/{RECONNECT_MAX_ATTEMPTS})...",
            delay.as_millis(),
            attempt + 1
        );
        tokio::time::sleep(delay).await;
        if writes.is_closed() {
            return None;
        }

        // Tear down a stale connection handle if the stack still considers it connected.
        if peripheral.is_connected().await.unwrap_or(false) {
            let _ = peripheral.disconnect().await;
        }

        if let Err(e) = peripheral.connect().await {
            eprintln!("wireless reconnect to {name} failed: {e}");
            continue;
        }
        if let Err(e) = peripheral.discover_services().await {
            eprintln!("wireless service discovery on {name} failed: {e}");
            let _ = peripheral.disconnect().await;
            continue;
        }
        match attach_session(peripheral).await {
            Ok(session) => {
                eprintln!("wireless link to {name} reconnected");
                return Some(session);
            }
            Err(e) => {
                eprintln!("wireless re-subscribe on {name} failed: {e}");
                let _ = peripheral.disconnect().await;
            }
        }
    }
    eprintln!("wireless link to {name} lost after {RECONNECT_MAX_ATTEMPTS} reconnect attempts");
    None
}

async fn run(
    scan_for: Duration,
    ready: std::sync::mpsc::Sender<Result<String, String>>,
    mut writes: tokio::sync::mpsc::UnboundedReceiver<Vec<u8>>,
    shared: Arc<Shared>,
) {
    let (peripheral, name) = match find(scan_for).await {
        Ok(v) => v,
        Err(e) => {
            let _ = ready.send(Err(e.to_string()));
            return;
        }
    };

    let (mut control, mut notifications) = match attach_session(&peripheral).await {
        Ok(session) => session,
        Err(e) => {
            let _ = ready.send(Err(e.to_string()));
            return;
        }
    };

    let _ = ready.send(Ok(name.clone()));

    let mut framer = Framer::with_capacity(1024);
    let mut on_log = |line: &str| eprintln!("[dongle] {line}");

    'session: loop {
        loop {
            tokio::select! {
                // Frames from the dongle.
                notif = notifications.next() => {
                    let Some(notif) = notif else {
                        eprintln!("wireless notification stream ended");
                        break;
                    };
                    if notif.uuid != EVENT {
                        continue;
                    }
                    framer.push(&notif.value);
                    let mut woke = false;
                    while let Some(msg) = framer.take(&mut on_log) {
                        let mut q = shared
                            .inbox
                            .queue
                            .lock()
                            .unwrap_or_else(|e| e.into_inner());
                        q.push_back(msg);
                        woke = true;
                    }
                    if woke {
                        shared.inbox.arrived.notify_all();
                    }
                }

                // Frames for the dongle.
                frame = writes.recv() => {
                    let Some(frame) = frame else { break 'session };
                    // Take everything else that is already waiting, so a burst of
                    // motion collapses instead of queueing. Without this the radio
                    // falls behind a 125Hz pointer stream and never catches up:
                    // the queue is unbounded, so the lag would grow without limit
                    // rather than settling at some steady offset.
                    let mut batch = vec![frame];
                    while let Ok(more) = writes.try_recv() {
                        batch.push(more);
                    }
                    let chunk_len = write_chunk_size(peripheral.mtu());
                    let mut write_failed = false;
                    for frame in coalesce(batch) {
                        // Pointer and key traffic goes unacknowledged: an ack per mouse
                        // report would double the radio events for no benefit, since a
                        // dropped report is repaired by the next one. Control messages
                        // are rare and worth confirming.
                        let hot = frame.get(2).is_some_and(|k| *k < 0x10);
                        let wt = if hot {
                            WriteType::WithoutResponse
                        } else {
                            WriteType::WithResponse
                        };
                        for chunk in frame.chunks(chunk_len) {
                            if let Err(e) = peripheral.write(&control, chunk, wt).await {
                                eprintln!("wireless write failed: {e}");
                                write_failed = true;
                                break;
                            }
                        }
                        if write_failed {
                            break;
                        }
                    }
                    if write_failed {
                        break;
                    }
                }
            }
        }

        drop(notifications);

        match reconnect(&peripheral, &name, &writes).await {
            Some((new_control, new_notifications)) => {
                control = new_control;
                notifications = new_notifications;
                // Reset the framer so any partial frame from before the drop
                // cannot corrupt the start of the reconnected stream.
                framer = Framer::with_capacity(1024);
            }
            None => break,
        }
    }
    let _ = peripheral.disconnect().await;
}

/// Collapse a burst of queued frames into the fewest that mean the same thing.
///
/// Only runs of consecutive mouse updates are merged, and only with each other.
/// The protocol is what makes that lossless: motion is a delta, so summing a
/// run lands the pointer in the same place, and buttons are absolute state, so
/// the last one in the run is the truth. Everything else -- keys, config,
/// anything unrecognised -- passes through untouched and in order, because
/// merging a run of mouse frames across a key frame would reorder a click
/// against a keystroke.
///
/// The merged frame carries the last sequence number of its run. The dongle
/// drops anything that is not newer than what it has seen, so carrying the
/// first would make the very next frame look like a straggler.
fn coalesce(frames: Vec<Vec<u8>>) -> Vec<Vec<u8>> {
    let mut out: Vec<Vec<u8>> = Vec::with_capacity(frames.len());
    for frame in frames {
        let parsed = Header::decode(&frame)
            .ok()
            .filter(|h| h.kind == kind::MOUSE)
            .and_then(|h| MouseState::decode(&frame[HEADER_LEN..]).map(|m| (h.seq, m)));

        let Some((seq, next)) = parsed else {
            out.push(frame);
            continue;
        };

        // Merge only into an immediately preceding mouse frame.
        if let Some(last) = out.last_mut() {
            let prev = Header::decode(last)
                .ok()
                .filter(|h| h.kind == kind::MOUSE)
                .and_then(|_| MouseState::decode(&last[HEADER_LEN..]));
            if let Some(prev) = prev {
                let merged = MouseState {
                    buttons: next.buttons,
                    dx: prev.dx.saturating_add(next.dx),
                    dy: prev.dy.saturating_add(next.dy),
                    wheel: prev.wheel.saturating_add(next.wheel),
                    pan: prev.pan.saturating_add(next.pan),
                };
                *last = encode(kind::MOUSE, seq, &merged.encode());
                continue;
            }
        }
        out.push(frame);
    }
    out
}

/// Scan until a dongle turns up, or `scan_for` elapses.
async fn find(scan_for: Duration) -> Result<(Peripheral, String)> {
    let manager = Manager::new()
        .await
        .map_err(|e| anyhow!("starting Bluetooth: {e}"))?;
    let adapter = manager
        .adapters()
        .await
        .map_err(|e| anyhow!("listing Bluetooth adapters: {e}"))?
        .into_iter()
        .next()
        .ok_or_else(|| anyhow!("this machine has no Bluetooth adapter"))?;

    adapter
        .start_scan(ScanFilter::default())
        .await
        .map_err(|e| anyhow!("scanning: {e}"))?;

    let deadline = Instant::now() + scan_for;
    let found = loop {
        if let Some(hit) = first_scurry(&adapter).await {
            break Some(hit);
        }
        if Instant::now() >= deadline {
            break None;
        }
        tokio::time::sleep(Duration::from_millis(400)).await;
    };
    let _ = adapter.stop_scan().await;

    let (peripheral, name) = found.ok_or_else(|| {
        anyhow!("no dongle answered in {scan_for:?} (is it powered, and in range?)")
    })?;

    if !peripheral.is_connected().await.unwrap_or(false) {
        peripheral
            .connect()
            .await
            .map_err(|e| anyhow!("connecting to {name}: {e}"))?;
    }
    peripheral
        .discover_services()
        .await
        .map_err(|e| anyhow!("discovering services on {name}: {e}"))?;
    Ok((peripheral, name))
}

async fn first_scurry(adapter: &btleplug::platform::Adapter) -> Option<(Peripheral, String)> {
    for p in adapter.peripherals().await.ok()? {
        let Ok(Some(props)) = p.properties().await else {
            continue;
        };
        let Some(name) = props.local_name else {
            continue;
        };
        // macOS decorates a bonded HID device's name, so match loosely rather
        // than on a prefix: it presents ours as "HID [Scurry 629X]".
        if name.contains(NAME_PREFIX) {
            return Some((p, name));
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;
    use scurry_proto::button;

    fn mouse(seq: u16, buttons: u8, dx: i16, dy: i16) -> Vec<u8> {
        let m = MouseState {
            buttons,
            dx,
            dy,
            wheel: 0,
            pan: 0,
        };
        encode(kind::MOUSE, seq, &m.encode())
    }

    fn parse(frame: &[u8]) -> (u16, MouseState) {
        let h = Header::decode(frame).unwrap();
        (h.seq, MouseState::decode(&frame[HEADER_LEN..]).unwrap())
    }

    #[test]
    fn motion_sums_and_buttons_take_the_latest() {
        // The whole point: three reports the radio could not keep up with
        // become one that puts the pointer in the same place.
        let out = coalesce(vec![
            mouse(1, 0, 5, 0),
            mouse(2, button::LEFT, 7, -3),
            mouse(3, button::LEFT, 1, 1),
        ]);
        assert_eq!(out.len(), 1);
        let (seq, m) = parse(&out[0]);
        assert_eq!((m.dx, m.dy), (13, -2));
        assert_eq!(
            m.buttons,
            button::LEFT,
            "buttons are absolute; the last one wins"
        );
        assert_eq!(
            seq, 3,
            "carrying the first would make the next frame a straggler"
        );
    }

    #[test]
    fn a_key_frame_splits_a_run() {
        // Merging across one would reorder a click against a keystroke.
        let keys = encode(kind::KEY, 9, &[0u8; 8]);
        let out = coalesce(vec![mouse(1, 0, 1, 0), keys.clone(), mouse(3, 0, 2, 0)]);
        assert_eq!(out.len(), 3);
        assert_eq!(out[1], keys);
    }

    #[test]
    fn control_frames_pass_through_untouched() {
        let cfg = encode(kind::SET_CONFIG, 4, &[1, 2, 3]);
        let out = coalesce(vec![cfg.clone()]);
        assert_eq!(out, vec![cfg]);
    }

    #[test]
    fn a_single_frame_is_unchanged() {
        let one = mouse(7, button::RIGHT, -4, 9);
        assert_eq!(coalesce(vec![one.clone()]), vec![one]);
    }

    #[test]
    fn extreme_bursts_do_not_wrap() {
        // Saturating, not wrapping: a summed run that overflowed would send the
        // pointer hard in the opposite direction.
        let out = coalesce(vec![mouse(1, 0, i16::MAX, 0), mouse(2, 0, 100, 0)]);
        let (_, m) = parse(&out[0]);
        assert_eq!(m.dx, i16::MAX);
    }

    #[test]
    fn reconnect_backoff_doubles_and_caps() {
        assert_eq!(reconnect_backoff(0), Duration::from_millis(500));
        assert_eq!(reconnect_backoff(1), Duration::from_secs(1));
        assert_eq!(reconnect_backoff(2), Duration::from_secs(2));
        assert_eq!(reconnect_backoff(3), Duration::from_secs(4));
        assert_eq!(reconnect_backoff(4), Duration::from_secs(4));
        assert_eq!(reconnect_backoff(100), Duration::from_secs(4));
    }

    #[test]
    fn write_chunk_size_respects_att_header_and_floor() {
        assert_eq!(write_chunk_size(0), 20);
        assert_eq!(write_chunk_size(3), 20);
        assert_eq!(write_chunk_size(23), 20);
        assert_eq!(write_chunk_size(185), 182);
        assert_eq!(write_chunk_size(517), 514);
    }

    #[test]
    fn chunking_splits_large_control_frame_losslessly() {
        let payload = vec![0xABu8; 65];
        let frame = encode(kind::SET_CONFIG, 12, &payload);
        let chunk_len = write_chunk_size(23);
        let chunks: Vec<&[u8]> = frame.chunks(chunk_len).collect();
        assert_eq!(chunks.len(), frame.len().div_ceil(20));
        assert!(chunks.iter().all(|c| !c.is_empty() && c.len() <= 20));
        let reassembled: Vec<u8> = chunks.into_iter().flatten().copied().collect();
        assert_eq!(reassembled, frame);
    }

    #[test]
    fn coalesce_handles_empty_malformed_and_scroll_saturation() {
        assert!(coalesce(Vec::new()).is_empty());

        // Short / malformed frames pass through untouched without panicking.
        let junk = vec![0x01, 0x02];
        assert_eq!(coalesce(vec![junk.clone()]), vec![junk]);

        // Scroll wheel and pan saturate independently of dx/dy.
        let m1 = encode(
            kind::MOUSE,
            1,
            &MouseState {
                buttons: button::LEFT,
                dx: 0,
                dy: 0,
                wheel: i8::MAX,
                pan: i8::MIN,
            }
            .encode(),
        );
        let m2 = encode(
            kind::MOUSE,
            2,
            &MouseState {
                buttons: 0,
                dx: 0,
                dy: 0,
                wheel: 10,
                pan: -10,
            }
            .encode(),
        );
        let out = coalesce(vec![m1, m2]);
        assert_eq!(out.len(), 1);
        let (seq, m) = parse(&out[0]);
        assert_eq!(seq, 2);
        assert_eq!(m.buttons, 0);
        assert_eq!(m.wheel, i8::MAX);
        assert_eq!(m.pan, i8::MIN);
    }
}
