//! TheKVM Android controller — JNI core for the Java + XML + Material 3 app.
//!
//! The UI lives entirely in Java/XML (fast, small, native Material 3). This
//! crate is the engine: it reuses the same `kvm-core` / `kvm-protocol` QUIC
//! stack as every other TheKVM build and exposes a narrow JNI surface. It is
//! a deliberately UI-agnostic port of the proven Slint controller: the only
//! difference is that every UI update becomes one JSON snapshot pushed to
//! Java through `Native.onEvent(String)`, instead of Slint property writes.
//!
//! Android is controller-only: it drives Windows/Linux desktops and never
//! captures another phone. Pairing is Allow/Deny on the desktop.

use anyhow::{anyhow, bail, Context, Result};
use jni::objects::{GlobalRef, JClass, JObject, JString, JValue};
use jni::sys::{jboolean, jfloat, jint};
use jni::{JNIEnv, JavaVM};
use kvm_core::{ClientKind, InputEvent, InputState, Mode, MouseButton};
use kvm_protocol::discovery::scan;
use kvm_protocol::pairing::Identity;
use kvm_protocol::transport;
use kvm_protocol::wire::{read_frame, write_frame, Hello, WireMessage};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::HashMap;
use std::net::SocketAddr;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};

const NODE_NAME: &str = "Android controller";
const MAX_DEVICES: usize = 15;
const DEFAULT_PORT: u16 = 42110;
/// Long enough for a human to notice the desktop card and click Allow.
const APPROVAL_TIMEOUT: Duration = Duration::from_secs(180);
/// A tap is a press shorter than this that moved less than `TAP_MAX_MOVE`.
const TAP_MAX_MS: u128 = 320;
const TAP_MAX_MOVE: f32 = 5.0;
/// Press-and-hold: after this long with one finger down the left button
/// latches so the next motion drags or selects text. 450 ms, not 300:
/// pausing to aim must not read as a drag latch ("hair-trigger").
const DRAG_HOLD_MS: u64 = 450;
/// Short guard before a tap's click is emitted, so a two-finger gesture
/// starting right after never leaves a stray left click behind.
const CLICK_GUARD_MS: u64 = 40;
/// A two-finger span change must exceed this fraction before the gesture
/// becomes a pinch. Smaller changes are scroll jitter: treating them as
/// pinch is what zoomed webpages while scrolling.
const PINCH_ENTER_SCALE: f32 = 0.15;
/// Density-independent pointer mapping. Java forwards touch positions in
/// DP (physical pixels / display density), so one finger centimetre is
/// ~63dp on every phone and tablet — the old raw-pixel feed made the
/// same slider feel twice as fast on a 440dpi phone as on a 200dpi one.
/// Desktop pixels travelled per dp at pointer gain 1.0 (before the
/// velocity boost below). 1.0 = honest units: the slider value IS the
/// px/dp multiplier, so the default 1.4 is 1.4 px/dp (~0.5 desktop px
/// per screen px on a 440dpi phone) — the calm legacy feel. The old
/// 2.3 constant double-counted the slider default and made flicks
/// cross a full desktop in one 4 cm stroke.
const POINTER_DP_SCALE: f32 = 1.0;
/// Smooth-wheel units per dp of two-finger travel at scroll gain 1.0.
/// 1.0 likewise: default scroll is 63 units/cm (~0.5 detent/cm).
const SCROLL_DP_SCALE: f32 = 1.0;
/// Crossing threshold: a two-finger swipe whose centre travels this far
/// (dp) sideways crosses control to the next/previous connected
/// computer — the phone equivalent of pushing the pointer through the
/// shared edge to the neighbouring screen.
const CROSS_SWIPE_MIN_DP: f32 = 130.0;

/// Velocity boost for fast finger travel (desktop trackpads accelerate
/// the same way): slow moves stay 1:1-precise, fast flicks travel
/// further per centimetre. `speed` is smoothed finger speed in dp/s.
/// Per-second velocity EMA: the blend factor derives from dt (τ≈60ms)
/// so boost response is identical at 60Hz and 240Hz panel rates — a
/// fixed per-sample α made the curve itself rate-dependent. A pause
/// (>250ms gap) reseeds instead of decaying one stale step.
fn ema_speed(ema: f32, speed: f32, dt: f32) -> f32 {
    if ema <= 0.0 || dt > 0.25 {
        return speed;
    }
    let alpha = 1.0 - (-dt / 0.06).exp();
    ema + (speed - ema) * alpha
}

fn accel_boost(speed_dp_s: f32) -> f32 {
    // Knee at 900 dp/s (~14 cm/s finger speed): deliberate strokes stay
    // unboosted; only genuine flicks gain, capped at +60%. The old
    // 300 dp/s knee (~5 cm/s) engaged on virtually every movement.
    1.0 + ((speed_dp_s - 900.0) / 2500.0).clamp(0.0, 0.6)
}

/// Which way a two-finger centre displacement crosses to another
/// computer: -1 = previous, +1 = next, 0 = not a crossing swipe.
/// Pure horizontal swipes only: vertical travel is scrolling.
fn swipe_cross_direction(total_dx: f32, total_dy: f32) -> i32 {
    if total_dx.abs() < CROSS_SWIPE_MIN_DP {
        return 0;
    }
    if total_dx.abs() < 2.2 * total_dy.abs() {
        return 0;
    }
    // Fingers sweep left = push through to the computer on the right.
    if total_dx < 0.0 {
        1
    } else {
        -1
    }
}

// ---------------------------------------------------------------------------
// Bridge to Java: one JSON snapshot per update.
// ---------------------------------------------------------------------------

mod bridge {
    use super::*;

    pub static VM: OnceLock<JavaVM> = OnceLock::new();
    pub static SINK: OnceLock<GlobalRef> = OnceLock::new();

    /// Push one JSON snapshot to `Native.onEvent(String)`. Safe from any
    /// thread: background tokio/worker threads are attached as daemons.
    pub fn emit(json: &str) {
        let (Some(vm), Some(sink)) = (VM.get(), SINK.get()) else {
            return;
        };
        let Ok(mut env) = vm.attach_current_thread_as_daemon() else {
            return;
        };
        let Ok(payload) = env.new_string(json) else {
            return;
        };
        let _ = env.call_method(
            sink.as_obj(),
            "onEvent",
            "(Ljava/lang/String;)V",
            &[JValue::Object(&payload)],
        );
    }
}

// ---------------------------------------------------------------------------
// Persistence (same file name as the Slint build so pairings survive).
// ---------------------------------------------------------------------------

#[derive(Clone, Serialize, Deserialize)]
struct KnownDevice {
    name: String,
    address: String,
    fingerprint: String,
}

#[derive(Default, Serialize, Deserialize)]
struct Store {
    devices: Vec<KnownDevice>,
    paste_mode: bool,
    horizontal_mode: bool,
    #[serde(default)]
    deleted: Vec<String>,
    #[serde(default = "default_true")]
    dark_mode: bool,
    #[serde(default)]
    multi_node: bool,
    #[serde(default = "default_mesh_mode")]
    mesh_mode: String,
    #[serde(default)]
    pointer_speed: f32,
    #[serde(default = "default_scroll_speed")]
    scroll_speed: f32,
    #[serde(default = "default_true")]
    natural_scroll: bool,
    #[serde(default)]
    rotation: i32,
    /// One-time migration marker: stored gains written before the
    /// POINTER_DP_SCALE/SCROLL_DP_SCALE honest-units fix were tuned
    /// against multipliers of 2.3/2.0 (see Store::load).
    #[serde(default)]
    gain_scale_v2: bool,
}

fn default_true() -> bool {
    true
}
fn default_scroll_speed() -> f32 {
    1.0
}
fn default_mesh_mode() -> String {
    "bidirectional".into()
}

impl Store {
    fn load(dir: &std::path::Path) -> Self {
        let mut store: Store = std::fs::read_to_string(dir.join("android-devices.json"))
            .ok()
            .and_then(|text| serde_json::from_str(&text).ok())
            .unwrap_or_default();
        if store.pointer_speed <= 0.0 {
            store.pointer_speed = 1.4;
        }
        if !store.gain_scale_v2 {
            // Gains saved under the old 2.3x pointer / 2.0x scroll
            // scales would feel ~2x slower overnight for users who had
            // compensated downwards. Divide non-default values back so
            // their tuned feel survives; exact-default stores (slider
            // never moved) keep the honest defaults. Persist at once so
            // the migration can never run twice.
            let mut migrated = false;
            if store.pointer_speed > 0.0 && (store.pointer_speed - 1.4).abs() > 0.001 {
                store.pointer_speed /= 2.3;
                migrated = true;
            }
            if store.scroll_speed > 0.0 && (store.scroll_speed - 1.0).abs() > 0.001 {
                store.scroll_speed /= 2.0;
                migrated = true;
            }
            store.gain_scale_v2 = true;
            let _ = migrated;
            store.save(dir);
        }
        store
    }
    fn save(&self, dir: &std::path::Path) {
        if let Ok(text) = serde_json::to_string_pretty(self) {
            let _ = std::fs::write(dir.join("android-devices.json"), text);
        }
    }
}

// ---------------------------------------------------------------------------
// Snapshot DTOs (serialized to Java).
// ---------------------------------------------------------------------------

#[derive(Clone, Serialize)]
struct DeviceDto {
    name: String,
    address: String,
    fingerprint: String,
    known: bool,
    connected: bool,
}

#[derive(Serialize)]
struct RememberedDto {
    name: String,
    fingerprint: String,
    connected: bool,
    /// Last connected address, shown as history even when the device is
    /// not currently discoverable (never used to dial).
    address: Option<String>,
}

#[derive(Serialize)]
struct SettingsDto {
    pointer_speed: f32,
    scroll_speed: f32,
    natural_scroll: bool,
    rotation: i32,
    dark_mode: bool,
    multi_node: bool,
    paste_mode: bool,
    horizontal_mode: bool,
}

/// One live session for the trackpad header: order is connection
/// order (the crossing cycle order), `active` marks the driven one.
#[derive(Clone, Serialize)]
struct ConnectedDto {
    name: String,
    fingerprint: String,
    active: bool,
}

#[derive(Serialize)]
struct Snapshot {
    phase: String,
    status: String,
    connected_name: String,
    reconnecting: bool,
    active: String,
    devices: Vec<DeviceDto>,
    remembered: Vec<RememberedDto>,
    connected: Vec<ConnectedDto>,
    settings: SettingsDto,
    /// Latest typed-text delivery verdict: `text_result_seq` changes
    /// exactly once per ack; Java clears its field only on ok.
    text_result_seq: u64,
    text_ok: bool,
}

// ---------------------------------------------------------------------------
// Session + touch state.
// ---------------------------------------------------------------------------

struct Session {
    connection: quinn::Connection,
    /// Every frame for this session rides one channel to the single writer
    /// task that owns the stream: a stalled Pong write can never hold input.
    frames: tokio::sync::mpsc::UnboundedSender<WireMessage>,
    alive: AtomicBool,
}

impl Session {
    fn close(&self) {
        self.alive.store(false, Ordering::Relaxed);
        self.connection
            .close(quinn::VarInt::from_u32(0), b"manual disconnect");
    }
    fn queue(&self, message: WireMessage) -> bool {
        self.alive.load(Ordering::Relaxed) && self.frames.send(message).is_ok()
    }
}

struct ConnectedDevice {
    name: String,
    #[allow(dead_code)]
    address: String,
    session: Arc<Session>,
    /// Desktop logical width from its session Accepted (auto-calibration).
    desktop_width: Option<u32>,
    /// Whether this desktop accepted raw Pinch events.
    pinch: bool,
}

#[derive(Default)]
struct TouchState {
    points: HashMap<i32, (f32, f32)>,
    down_at: Option<Instant>,
    moved: f32,
    multi: bool,
    dragging: bool,
    frac_dx: f32,
    frac_dy: f32,
    /// Smoothed one-finger speed (dp/s) for the acceleration curve.
    /// `last_ms` is the touch panel's own event timestamp (Java passes
    /// MotionEvent times through): historical sub-samples arrive
    /// microseconds apart in wall-clock but 4-8 ms apart on panel time,
    /// and only panel time yields a true velocity for them.
    last_at: Option<Instant>,
    last_ms: Option<i64>,
    speed_ema: f32,
    /// Finger-down origin (dp): tap/hold verdicts use DISPLACEMENT
    /// from here, not Manhattan path length (wiggling in place must
    /// still tap; a diagonal must not be penalised √2).
    origin: (f32, f32),
    /// Tap eligibility: true only from a genuine kind-0 down on an
    /// empty pad. Cleared by cancel and by the move-miss re-arm, so a
    /// surviving finger after a two-finger gesture can never invent a
    /// phantom left-click on top of the right-click.
    tap_ok: bool,
}

struct GestureState {
    active: bool,
    last_center: (f32, f32),
    last_scale: f32,
    // A two-finger gesture is EITHER a scroll or a pinch. Span jitter
    // during a scroll used to emit Pinch frames, which the desktop
    // expands into Ctrl+wheel and webpages zoom instead of scroll. Pinch
    // mode starts only after a deliberate span change and lasts to the
    // end of the gesture.
    pinch_mode: bool,
    started_at: Instant,
    moved: f32,
    frac_x: f32,
    frac_y: f32,
    /// Sub-detent pinch remainder: per-frame scale steps below one
    /// detent (1/240) bank here instead of truncating away forever.
    frac_zoom: f32,
    /// Centre where the gesture began (dp): crossing swipes are
    /// measured from here, and `crossed` latches one switch per gesture.
    start_center: (f32, f32),
    crossed: bool,
    last_at: Option<Instant>,
    last_ms: Option<i64>,
    speed_ema: f32,
}

impl Default for GestureState {
    fn default() -> Self {
        Self {
            active: false,
            last_center: (0.0, 0.0),
            last_scale: 1.0,
            pinch_mode: false,
            started_at: Instant::now(),
            moved: 0.0,
            frac_x: 0.0,
            frac_y: 0.0,
            frac_zoom: 0.0,
            start_center: (0.0, 0.0),
            crossed: false,
            last_at: None,
            last_ms: None,
            speed_ema: 0.0,
        }
    }
}

// ---------------------------------------------------------------------------
// Controller.
// ---------------------------------------------------------------------------

struct Controller {
    runtime: tokio::runtime::Runtime,
    data_dir: std::path::PathBuf,
    sessions: Mutex<HashMap<String, ConnectedDevice>>,
    active: Mutex<Option<String>>,
    touch: Arc<Mutex<TouchState>>,
    gesture: Mutex<GestureState>,
    events: tokio::sync::mpsc::UnboundedSender<InputEvent>,
    event_rx: Mutex<Option<tokio::sync::mpsc::UnboundedReceiver<InputEvent>>>,
    paste_mode: Mutex<bool>,
    horizontal_mode: Mutex<bool>,
    pointer_speed: Mutex<f32>,
    scroll_speed: Mutex<f32>,
    natural_scroll: Mutex<bool>,
    rotation: Mutex<i32>,
    click_gen: Arc<AtomicU64>,
    hold_gen: Arc<AtomicU64>,
    multi_finger: Arc<AtomicBool>,
    retry_now: Mutex<Vec<String>>,
    connecting: Mutex<std::collections::HashSet<String>>,
    next_sequence: AtomicU64,
    phase: Mutex<String>,
    status: Mutex<String>,
    connected_name: Mutex<String>,
    reconnecting: AtomicBool,
    auto_disconnected: AtomicBool,
    /// Per-peer stop latch: Disconnect on one desktop stops only that
    /// desktop's auto-reconnect (the old single global latch disabled
    /// it for every computer until restart).
    stopped_peers: Mutex<std::collections::HashSet<String>>,
    /// Bumped by every stop(): a connect dial captured the generation
    /// at entry and closes itself on completion if it changed — Stop
    /// during a long pairing wait can no longer resurrect the session.
    connect_generation: AtomicU64,
    devices: Mutex<Vec<DeviceDto>>,
    /// Live sessions in connection order: the crossing cycle order for
    /// two-finger swipe computer-switching and the header list.
    session_order: Mutex<Vec<String>>,
    /// Typed-text acknowledgement sequence + latest verdict
    /// `(seq, ok)`; the snapshot carries both so Java can clear its
    /// field only after the desktop confirms injection.
    text_seq: AtomicU64,
    text_result: Mutex<(u64, bool)>,
    /// Auto-sensitivity factor from the panel density scan (Java
    /// reports it once): pointer gain is normalized so desktop px per
    /// screen px is constant across densities instead of varying
    /// 0.4-0.7 with the hardware. Stored as f32 bits.
    density_factor: AtomicU32,
    /// Pad size in dp (Java onSizeChanged): the other half of the
    /// per-desktop auto-calibration (see desktop_factor).
    pad_w_dp: AtomicU32,
    pad_h_dp: AtomicU32,
    /// Active desktop's logical width from its session Accepted
    /// (0 = unknown: older desktop or none advertised yet).
    active_desktop_width: AtomicU32,
    /// Whether the active desktop accepted raw Pinch events.
    pinch_agreed: AtomicBool,
}

impl Controller {
    fn new(data_dir: std::path::PathBuf) -> Arc<Self> {
        let runtime = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()
            .expect("tokio runtime");
        let (event_tx, event_rx) = tokio::sync::mpsc::unbounded_channel::<InputEvent>();
        let store = Store::load(&data_dir);
        Arc::new(Self {
            runtime,
            data_dir,
            sessions: Mutex::new(HashMap::new()),
            active: Mutex::new(None),
            touch: Arc::new(Mutex::new(TouchState::default())),
            gesture: Mutex::new(GestureState::default()),
            events: event_tx,
            event_rx: Mutex::new(Some(event_rx)),
            paste_mode: Mutex::new(store.paste_mode),
            horizontal_mode: Mutex::new(store.horizontal_mode),
            pointer_speed: Mutex::new(store.pointer_speed.clamp(0.4, 4.0)),
            scroll_speed: Mutex::new(store.scroll_speed.clamp(0.4, 4.0)),
            natural_scroll: Mutex::new(store.natural_scroll),
            rotation: Mutex::new(store.rotation.rem_euclid(2)),
            click_gen: Arc::new(AtomicU64::new(0)),
            hold_gen: Arc::new(AtomicU64::new(0)),
            multi_finger: Arc::new(AtomicBool::new(false)),
            retry_now: Mutex::new(Vec::new()),
            connecting: Mutex::new(std::collections::HashSet::new()),
            next_sequence: AtomicU64::new(1),
            phase: Mutex::new("devices".into()),
            status: Mutex::new("Discovered | scanning for computers...".into()),
            connected_name: Mutex::new(String::new()),
            reconnecting: AtomicBool::new(false),
            auto_disconnected: AtomicBool::new(false),
            stopped_peers: Mutex::new(std::collections::HashSet::new()),
            connect_generation: AtomicU64::new(0),
            devices: Mutex::new(Vec::new()),
            session_order: Mutex::new(Vec::new()),
            text_seq: AtomicU64::new(1),
            text_result: Mutex::new((0, false)),
            density_factor: AtomicU32::new(1.0f32.to_bits()),
            pad_w_dp: AtomicU32::new(0.0f32.to_bits()),
            pad_h_dp: AtomicU32::new(0.0f32.to_bits()),
            active_desktop_width: AtomicU32::new(0),
            pinch_agreed: AtomicBool::new(false),
        })
    }

    /// Spawn the input pump, the idle keep-alive, and the discovery loop.
    fn start(self: &Arc<Self>) {
        if let Some(mut rx) = self.event_rx.lock().unwrap().take() {
            let pump = self.clone();
            self.runtime.spawn(async move {
                // Coalesce bursts: consecutive MouseMove/SmoothWheel
                // events already queued fold into one packet (saturating
                // sums, stopping at any other event kind) — at 120Hz
                // panels the raw path emitted several tiny JSON frames
                // per vsync, each with its own flush.
                let mut pending: Option<InputEvent> = None;
                loop {
                    let mut event = match pending.take() {
                        Some(event) => event,
                        None => match rx.recv().await {
                            Some(event) => event,
                            None => break,
                        },
                    };
                    match &mut event {
                        InputEvent::MouseMove { dx, dy } => {
                            while let Ok(next) = rx.try_recv() {
                                match next {
                                    InputEvent::MouseMove { dx: ndx, dy: ndy } => {
                                        *dx = dx.saturating_add(ndx);
                                        *dy = dy.saturating_add(ndy);
                                    }
                                    other => {
                                        pending = Some(other);
                                        break;
                                    }
                                }
                            }
                        }
                        InputEvent::SmoothWheel { x, y } => {
                            while let Ok(next) = rx.try_recv() {
                                match next {
                                    InputEvent::SmoothWheel { x: nx, y: ny } => {
                                        *x = x.saturating_add(nx);
                                        *y = y.saturating_add(ny);
                                    }
                                    other => {
                                        pending = Some(other);
                                        break;
                                    }
                                }
                            }
                        }
                        _ => {}
                    }
                    let Some((fingerprint, session)) = pump.active_entry() else {
                        continue;
                    };
                    let sequence = pump.next_sequence.fetch_add(1, Ordering::Relaxed);
                    if !session.queue(WireMessage::Input(kvm_core::InputPacket {
                        sequence,
                        event,
                    })) {
                        pump.on_session_lost(&fingerprint, &session);
                    }
                }
            });
        }
        let keepalive = self.clone();
        self.runtime.spawn(async move {
            loop {
                tokio::time::sleep(Duration::from_secs(20)).await;
                // Ping EVERY session directly on its writer: background
                // sessions receive no pump traffic, so the old
                // active-only zero-motion let their daemon leases (45s)
                // expire — switching to such a computer found a dead
                // trackpad until rediscovery.
                let sessions: Vec<Arc<Session>> = keepalive
                    .sessions
                    .lock()
                    .unwrap()
                    .values()
                    .map(|device| device.session.clone())
                    .collect();
                for session in sessions {
                    let _ = session.queue(WireMessage::Ping { nonce: 0 });
                }
            }
        });
        let discovery = self.clone();
        std::thread::spawn(move || discovery_loop(discovery));
        self.emit();
    }

    // ---- Snapshot emission -------------------------------------------------

    fn emit(&self) {
        let store = self.store();
        let remembered = {
            let sessions = self.sessions.lock().unwrap();
            store
                .devices
                .iter()
                .map(|device| RememberedDto {
                    name: device.name.clone(),
                    fingerprint: device.fingerprint.clone(),
                    connected: sessions.contains_key(&device.fingerprint),
                    address: (!device.address.is_empty()).then(|| device.address.clone()),
                })
                .collect()
        };
        let active_fp = self.active.lock().unwrap().clone().unwrap_or_default();
        let connected = {
            let sessions = self.sessions.lock().unwrap();
            let order = self.session_order.lock().unwrap();
            order
                .iter()
                .filter_map(|fp| {
                    sessions.get(fp).map(|device| ConnectedDto {
                        name: device.name.clone(),
                        fingerprint: fp.clone(),
                        active: fp == &active_fp,
                    })
                })
                .collect()
        };
        // Read every field into a local first. Keeping the MutexGuard
        // temporaries inside the `let snapshot = ...;` initializer would
        // extend their lifetimes to the end of the statement: locking the
        // same mutex twice (text_result below) self-deadlocked the main
        // thread inside nativeInit/emit, and unrelated guards stayed held
        // across the remaining lock acquisitions.
        let phase = self.phase.lock().unwrap().clone();
        let status = self.status.lock().unwrap().clone();
        let connected_name = self.connected_name.lock().unwrap().clone();
        let devices = self.devices.lock().unwrap().clone();
        let natural_scroll = *self.natural_scroll.lock().unwrap();
        let rotation = *self.rotation.lock().unwrap();
        let paste_mode = *self.paste_mode.lock().unwrap();
        let horizontal_mode = *self.horizontal_mode.lock().unwrap();
        let pointer_speed = self.pointer_gain();
        let scroll_speed = self.scroll_gain();
        let (text_result_seq, text_ok) = *self.text_result.lock().unwrap();
        let snapshot = Snapshot {
            phase,
            status,
            connected_name,
            reconnecting: self.reconnecting.load(Ordering::Relaxed),
            active: active_fp,
            devices,
            remembered,
            connected,
            settings: SettingsDto {
                pointer_speed,
                scroll_speed,
                natural_scroll,
                rotation,
                dark_mode: store.dark_mode,
                multi_node: store.multi_node,
                paste_mode,
                horizontal_mode,
            },
            text_result_seq,
            text_ok,
        };
        if let Ok(json) = serde_json::to_string(&snapshot) {
            bridge::emit(&json);
        }
    }

    fn current_phase(&self) -> String {
        self.phase.lock().unwrap().clone()
    }

    fn set_status(&self, status: String) {
        *self.status.lock().unwrap() = status;
        self.emit();
    }

    fn set_devices(&self, devices: Vec<DeviceDto>) {
        *self.devices.lock().unwrap() = devices;
        self.emit();
    }

    // ---- Lookups -----------------------------------------------------------

    fn store(&self) -> Store {
        Store::load(&self.data_dir)
    }

    fn active_entry(&self) -> Option<(String, Arc<Session>)> {
        let fingerprint = self.active.lock().unwrap().clone()?;
        let session = self
            .sessions
            .lock()
            .unwrap()
            .get(&fingerprint)
            .map(|device| device.session.clone())?;
        Some((fingerprint, session))
    }

    fn active_session(&self) -> Option<Arc<Session>> {
        self.active_entry().map(|(_, session)| session)
    }

    fn is_connected(&self, fingerprint: &str) -> bool {
        self.sessions.lock().unwrap().contains_key(fingerprint)
    }

    fn connected_count(&self) -> usize {
        self.sessions.lock().unwrap().len()
    }

    fn activate(&self, fingerprint: &str) {
        let (name, width, pinch) = {
            let sessions = self.sessions.lock().unwrap();
            match sessions.get(fingerprint) {
                Some(device) => (
                    device.name.clone(),
                    device.desktop_width.unwrap_or(0),
                    device.pinch,
                ),
                None => return,
            }
        };
        let name = name;
        // Per-session calibration follows the ACTIVE desktop (multi-
        // computer switching must never calibrate against the wrong
        // machine's width).
        self.active_desktop_width.store(width, Ordering::Relaxed);
        self.pinch_agreed.store(pinch, Ordering::Relaxed);
        *self.active.lock().unwrap() = Some(fingerprint.to_owned());
        self.reconnecting.store(false, Ordering::Relaxed);
        *self.connected_name.lock().unwrap() = format!("{} | {}", name, short_fp(fingerprint));
        *self.phase.lock().unwrap() = "control".into();
        *self.status.lock().unwrap() = format!(
            "Live | Controlling {} | {} connected",
            name,
            self.connected_count()
        );
        self.emit();
    }

    /// Cross control to the next (+1) or previous (-1) connected
    /// computer in session order — the two-finger swipe crossing, and
    /// the trackpad header's Prev/Next buttons. No-op with <2 live.
    fn switch_relative(&self, direction: i32) {
        let order: Vec<String> = {
            let sessions = self.sessions.lock().unwrap();
            self.session_order
                .lock()
                .unwrap()
                .iter()
                .filter(|fp| sessions.contains_key(fp.as_str()))
                .cloned()
                .collect()
        };
        if order.len() < 2 {
            return;
        }
        let current = self.active.lock().unwrap().clone();
        let index = current
            .as_ref()
            .and_then(|fp| order.iter().position(|candidate| candidate == fp))
            .unwrap_or(0);
        let len = order.len() as i32;
        let next = order[((index as i32 + direction).rem_euclid(len)) as usize].clone();
        self.activate(&next);
        let name = self
            .sessions
            .lock()
            .unwrap()
            .get(&next)
            .map(|device| device.name.clone())
            .unwrap_or_default();
        self.set_status(format!(
            "Live | Controlling {name} | {} connected | two-finger swipe sideways crosses to the next computer",
            order.len()
        ));
    }

    // ---- Feel settings -----------------------------------------------------

    fn rotate(&self, dx: f32, dy: f32) -> (f32, f32) {
        // Rotation only has two positions now (0 = portrait, 1 =
        // landscape) and the Android activity's own orientation follows
        // it, so MotionEvent x/y are already expressed in the upright
        // screen's axes. Swapping them again would double-rotate touches
        // (landscape drag right would move the pointer up). Identity is
        // the honest mapping in both positions.
        let _ = *self.rotation.lock().unwrap();
        (dx, dy)
    }

    fn pointer_gain(&self) -> f32 {
        *self.pointer_speed.lock().unwrap()
    }

    fn scroll_gain(&self) -> f32 {
        *self.scroll_speed.lock().unwrap()
    }

    /// Auto-sensitivity from the panel scan: normalize by density so
    /// desktop px per screen px (~0.55 at the 1.4 default) is the same
    /// on a 200dpi tablet and a 440dpi phone. Reference density 2.75
    /// keeps today's tuned feel on mid-range phones.
    fn density_factor(&self) -> f32 {
        f32::from_bits(self.density_factor.load(Ordering::Relaxed))
    }

    fn set_density(&self, density: f32) {
        if density > 0.1 {
            let factor = (density / 2.75).clamp(0.35, 2.0);
            self.density_factor.store(factor.to_bits(), Ordering::Relaxed);
        }
    }

    fn set_pad_size(&self, width_dp: f32, height_dp: f32) {
        if width_dp > 1.0 {
            self.pad_w_dp.store(width_dp.to_bits(), Ordering::Relaxed);
        }
        if height_dp > 1.0 {
            self.pad_h_dp.store(height_dp.to_bits(), Ordering::Relaxed);
        }
    }

    /// Per-desktop auto-calibration: one slow edge-to-edge finger
    /// traverse of the pad moves the cursor ¼ of the desktop width,
    /// whatever the desktop (1366→1.02 px/dp, 1920→1.43, 3440→2.56 at
    /// pad 336dp, default slider). Anchored at today's 1080p feel;
    /// the slider then scales honestly around it. Falls back to the
    /// density factor when the desktop advertised no geometry (older
    /// peer) or the pad size is unknown yet. Never both: pad width in
    /// dp already contains the density normalization.
    fn desktop_factor(&self) -> f32 {
        let width = self.active_desktop_width.load(Ordering::Relaxed);
        // The view rotates with the screen, so its width is always the
        // horizontal travel axis in the current orientation.
        let pad = f32::from_bits(self.pad_w_dp.load(Ordering::Relaxed));
        if (640..=16384).contains(&width) && pad > 1.0 {
            ((0.25 * width as f32 / pad) / 1.4).clamp(0.3, 4.3)
        } else {
            self.density_factor()
        }
    }

    fn deferred_click(&self, button: MouseButton) {
        let generation = self.click_gen.fetch_add(1, Ordering::SeqCst) + 1;
        let events = self.events.clone();
        let guard = self.click_gen.clone();
        self.runtime.spawn(async move {
            tokio::time::sleep(Duration::from_millis(CLICK_GUARD_MS)).await;
            if guard.load(Ordering::SeqCst) == generation {
                let _ = events.send(InputEvent::MouseButton {
                    button,
                    pressed: true,
                });
                let _ = events.send(InputEvent::MouseButton {
                    button,
                    pressed: false,
                });
            }
        });
    }

    fn arm_hold(&self) {
        let generation = self.hold_gen.fetch_add(1, Ordering::SeqCst) + 1;
        let touch = self.touch.clone();
        let events = self.events.clone();
        let hold = self.hold_gen.clone();
        let multi = self.multi_finger.clone();
        self.runtime.spawn(async move {
            tokio::time::sleep(Duration::from_millis(DRAG_HOLD_MS)).await;
            if hold.load(Ordering::SeqCst) != generation || multi.load(Ordering::Relaxed) {
                return;
            }
            let mut state = touch.lock().unwrap();
            if state.points.len() == 1
                && !state.dragging
                && state.moved < TAP_MAX_MOVE
                && state.speed_ema < 40.0
            {
                state.dragging = true;
                let _ = events.send(InputEvent::MouseButton {
                    button: MouseButton::Left,
                    pressed: true,
                });
            }
        });
    }

    fn cancel_pending(&self) {
        self.click_gen.fetch_add(1, Ordering::SeqCst);
        self.hold_gen.fetch_add(1, Ordering::SeqCst);
    }

    fn release_drag(&self, touch: &mut TouchState) {
        if touch.dragging {
            touch.dragging = false;
            let _ = self.events.send(InputEvent::MouseButton {
                button: MouseButton::Left,
                pressed: false,
            });
        }
    }

    fn set_pointer_gain(&self, value: f32) {
        let value = value.clamp(0.4, 4.0);
        *self.pointer_speed.lock().unwrap() = value;
        let mut store = self.store();
        store.pointer_speed = value;
        store.save(&self.data_dir);
        self.emit();
    }

    fn set_scroll_gain(&self, value: f32) {
        let value = value.clamp(0.4, 4.0);
        *self.scroll_speed.lock().unwrap() = value;
        let mut store = self.store();
        store.scroll_speed = value;
        store.save(&self.data_dir);
        self.emit();
    }

    fn set_natural_scroll(&self, value: bool) {
        *self.natural_scroll.lock().unwrap() = value;
        let mut store = self.store();
        store.natural_scroll = value;
        store.save(&self.data_dir);
        self.emit();
    }

    /// Set the single supported rotation position: 0 = portrait, 1 =
    /// landscape (90 degrees). Anything else normalises into those two.
    fn set_rotation(&self, rotation: i32) {
        let next = rotation.rem_euclid(2);
        {
            let mut r = self.rotation.lock().unwrap();
            if *r == next {
                // Still make sure persisted legacy 180/270 values migrate.
                let mut store = self.store();
                if store.rotation != next || store.horizontal_mode != (next == 1) {
                    store.rotation = next;
                    store.horizontal_mode = next == 1;
                    store.save(&self.data_dir);
                }
                return;
            }
            *r = next;
        }
        let side = next == 1;
        *self.horizontal_mode.lock().unwrap() = side;
        // Fractional carries are denominated in output axes: zero them so
        // a mid-touch orientation change cannot mix frames.
        {
            let mut touch = self.touch.lock().unwrap();
            touch.frac_dx = 0.0;
            touch.frac_dy = 0.0;
        }
        {
            let mut gesture = self.gesture.lock().unwrap();
            gesture.frac_x = 0.0;
            gesture.frac_y = 0.0;
            gesture.frac_zoom = 0.0;
        }
        let mut store = self.store();
        store.rotation = next;
        store.horizontal_mode = side;
        store.save(&self.data_dir);
        self.emit();
    }

    fn cycle_rotation(&self) {
        let current = *self.rotation.lock().unwrap();
        self.set_rotation(current + 1);
    }

    fn set_paste_mode(&self, value: bool) {
        *self.paste_mode.lock().unwrap() = value;
        let mut store = self.store();
        store.paste_mode = value;
        store.save(&self.data_dir);
        self.emit();
    }

    // ---- Trackpad gestures -------------------------------------------------

    fn on_trackpad(&self, kind: i32, x: f32, y: f32, finger: i32, time_ms: i64) {
        if self.active_session().is_none() {
            return;
        }
        let mut touch = self.touch.lock().unwrap();
        match kind {
            0 => {
                if touch.points.is_empty() {
                    touch.down_at = Some(Instant::now());
                    touch.moved = 0.0;
                    touch.origin = (x, y);
                    touch.tap_ok = true;
                    // A fresh down cancels any deferred click still in
                    // flight: otherwise it fired mid-move at this new
                    // finger's position (clicks landing where fingers
                    // no longer are).
                    self.cancel_pending();
                    touch.frac_dx = 0.0;
                    touch.frac_dy = 0.0;
                    touch.last_at = None;
                    touch.last_ms = None;
                    touch.speed_ema = 0.0;
                    touch.multi = false;
                    touch.dragging = false;
                    self.multi_finger.store(false, Ordering::Relaxed);
                    self.arm_hold();
                } else if touch.points.contains_key(&finger) {
                    // Duplicate down for a tracked finger (the two-finger
                    // handler took the pointer): release any latched
                    // drag FIRST — clearing state silently stranded the
                    // Left button down on the desktop until teardown.
                    self.release_drag(&mut touch);
                    touch.points.clear();
                    touch.down_at = Some(Instant::now());
                    touch.moved = 0.0;
                    touch.origin = (x, y);
                    touch.tap_ok = true;
                    touch.frac_dx = 0.0;
                    touch.frac_dy = 0.0;
                    touch.multi = false;
                    touch.dragging = false;
                    self.multi_finger.store(false, Ordering::Relaxed);
                    self.arm_hold();
                } else {
                    touch.multi = true;
                    self.multi_finger.store(true, Ordering::Relaxed);
                    self.cancel_pending();
                    self.release_drag(&mut touch);
                }
                touch.points.insert(finger, (x, y));
            }
            2 => {
                let old = match touch.points.get(&finger).copied() {
                    Some(pos) => pos,
                    None => {
                        touch.down_at.get_or_insert_with(Instant::now);
                        // Re-armed by a stray move (survivor finger after
                        // a two-finger gesture): never tap-eligible.
                        touch.tap_ok = false;
                        touch.points.insert(finger, (x, y));
                        return;
                    }
                };
                let dx = x - old.0;
                let dy = y - old.1;
                // Displacement from the down origin (Euclidean), NOT
                // accumulated path length: wiggle-in-place still taps,
                // diagonals are not penalised √2.
                touch.moved = (x - touch.origin.0).hypot(y - touch.origin.1);
                touch.points.insert(finger, (x, y));
                if touch.points.len() == 1 && !self.multi_finger.load(Ordering::Relaxed) {
                    // Velocity-tracked acceleration (dp in, desktop px
                    // out): slow = precise 1:1 feel, fast flicks gain.
                    let now = Instant::now();
                    // Prefer panel timestamps: batched historical
                    // samples land microseconds apart in wall-clock but
                    // milliseconds apart on the panel clock; stamping
                    // Instant::now() per JNI call made velocity depend
                    // on how the panel batches (120Hz vs 60Hz devices
                    // felt different). Wall-clock is the fallback for
                    // a missing/stale panel stamp.
                    let dt = match touch.last_ms {
                        Some(prev) if time_ms > prev && time_ms - prev < 500 => {
                            Some((time_ms - prev) as f32 / 1000.0)
                        }
                        _ => touch
                            .last_at
                            .map(|last| now.duration_since(last).as_secs_f32())
                            .filter(|d| *d > 0.0005),
                    };
                    touch.last_at = Some(now);
                    touch.last_ms = Some(time_ms);
                    if let Some(dt) = dt.filter(|d| *d >= 0.0005) {
                        // Euclidean speed: Manhattan inflates
                        // diagonals by up to 41% and trips boost early.
                        // Per-second EMA (see ema_speed): the curve no
                        // longer depends on the panel's sample rate.
                        let speed = dx.hypot(dy) / dt;
                        touch.speed_ema = ema_speed(touch.speed_ema, speed, dt);
                    }
                    let boost = accel_boost(touch.speed_ema);
                    let factor = boost
                        * self.pointer_gain()
                        * POINTER_DP_SCALE
                        * self.desktop_factor();
                    let (rx, ry) = self.rotate(dx, dy);
                    let want_x = rx * factor + touch.frac_dx;
                    let want_y = ry * factor + touch.frac_dy;
                    let out_dx = want_x.trunc() as i32;
                    let out_dy = want_y.trunc() as i32;
                    touch.frac_dx = want_x - out_dx as f32;
                    touch.frac_dy = want_y - out_dy as f32;
                    if out_dx != 0 || out_dy != 0 {
                        let _ = self.events.send(InputEvent::MouseMove {
                            dx: out_dx,
                            dy: out_dy,
                        });
                    }
                }
            }
            1 => {
                if touch.dragging {
                    self.release_drag(&mut touch);
                } else {
                    let tap = touch
                        .down_at
                        .map(|at| {
                            at.elapsed().as_millis() < TAP_MAX_MS && touch.moved < TAP_MAX_MOVE
                        })
                        .unwrap_or(false);
                    if tap
                        && touch.tap_ok
                        && !touch.multi
                        && !self.multi_finger.load(Ordering::Relaxed)
                    {
                        self.deferred_click(MouseButton::Left);
                    }
                }
                touch.points.remove(&finger);
                if touch.points.is_empty() {
                    touch.down_at = None;
                    touch.multi = false;
                    self.hold_gen.fetch_add(1, Ordering::SeqCst);
                }
            }
            _ => {
                self.release_drag(&mut touch);
                touch.points.clear();
                touch.down_at = None;
                touch.multi = false;
                touch.tap_ok = false;
                self.multi_finger.store(false, Ordering::Relaxed);
                self.cancel_pending();
            }
        }
    }

    fn gesture_start(&self, x: f32, y: f32) {
        let mut g = self.gesture.lock().unwrap();
        g.active = true;
        g.last_center = (x, y);
        g.last_scale = 1.0;
        g.pinch_mode = false;
        g.started_at = Instant::now();
        g.moved = 0.0;
        g.frac_x = 0.0;
        g.frac_y = 0.0;
        g.frac_zoom = 0.0;
        g.start_center = (x, y);
        g.crossed = false;
        g.last_at = None;
        g.last_ms = None;
        g.speed_ema = 0.0;
        self.multi_finger.store(true, Ordering::Relaxed);
        self.cancel_pending();
    }

    fn gesture_update(&self, x: f32, y: f32, scale: f32, time_ms: i64) {
        let (dx, dy, zoom, pinch_mode, boost) = {
            let mut g = self.gesture.lock().unwrap();
            if !g.active {
                return;
            }
            let dx = x - g.last_center.0;
            let dy = y - g.last_center.1;
            // Displacement from gesture origin (not path length): the
            // two-finger tap verdict must not be defeated by landing
            // jitter that nets to zero.
            g.moved = (x - g.start_center.0).hypot(y - g.start_center.1);
            g.last_center = (x, y);
            let raw_zoom = (scale - g.last_scale) * 240.0;
            g.last_scale = scale;
            if !g.pinch_mode && (scale - 1.0).abs() >= PINCH_ENTER_SCALE {
                g.pinch_mode = true;
            }
            // Crossing swipe: a long sideways two-finger travel (not a
            // pinch, not yet crossed this gesture) hands control to
            // the neighbouring connected computer, once per gesture.
            // The rest of this gesture then sends nothing — the fingers
            // are lifting off the old screen's trackpad, not scrolling
            // the new one's page.
            if !g.pinch_mode && !g.crossed {
                let total_dx = x - g.start_center.0;
                let total_dy = y - g.start_center.1;
                let direction = swipe_cross_direction(total_dx, total_dy);
                if direction != 0 && self.connected_count() >= 2 {
                    g.crossed = true;
                    drop(g);
                    self.switch_relative(direction);
                    return;
                }
            }
            if g.crossed {
                return;
            }
            let now = Instant::now();
            // Panel timestamps first (see on_trackpad): two-finger
            // history is replayed from Java with real event times.
            let dt = match g.last_ms {
                Some(prev) if time_ms > prev && time_ms - prev < 500 => {
                    Some((time_ms - prev) as f32 / 1000.0)
                }
                _ => g
                    .last_at
                    .map(|last| now.duration_since(last).as_secs_f32())
                    .filter(|d| *d > 0.0005),
            };
            g.last_at = Some(now);
            g.last_ms = Some(time_ms);
            if let Some(dt) = dt.filter(|d| *d >= 0.0005) {
                let speed = dx.hypot(dy) / dt;
                g.speed_ema = ema_speed(g.speed_ema, speed, dt);
            }
            let zoom = if g.pinch_mode { raw_zoom } else { 0.0 };
            (dx, dy, zoom, g.pinch_mode, accel_boost(g.speed_ema))
        };
        let (rx, ry) = self.rotate(dx, dy);
        // Scroll deliberately ignores the pointer velocity boost: two-
        // finger travel at a constant honest rate is what fingers
        // expect, and boost made the same swipe scroll 2-3x further
        // when started fast.
        let _ = boost;
        let gain = self.scroll_gain() * SCROLL_DP_SCALE;
        let natural = *self.natural_scroll.lock().unwrap();
        // Decoupled axes (repo canonical trackpad convention: fingers
        // right => +x, fingers up => +y — see capture PTP pan). The old
        // both-axes negation meant NO setting made the phone behave
        // like a local trackpad on both axes at once: natural fixed
        // vertical and broke horizontal. Natural now flips only
        // vertical (content-follows-finger), horizontal always follows
        // the canonical sign.
        let want_x = rx * gain;
        let want_y = if natural { -ry } else { ry } * gain;
        let (sx, sy) = {
            let mut g = self.gesture.lock().unwrap();
            let wx = want_x + g.frac_x;
            let wy = want_y + g.frac_y;
            let sx = wx.trunc() as i32;
            let sy = wy.trunc() as i32;
            g.frac_x = wx - sx as f32;
            g.frac_y = wy - sy as f32;
            (sx, sy)
        };
        if !pinch_mode && (sx != 0 || sy != 0) {
            let _ = self.events.send(InputEvent::SmoothWheel { x: sx, y: sy });
        }
        if pinch_mode && self.pinch_agreed.load(Ordering::Relaxed) {
            let mut g = self.gesture.lock().unwrap();
            let want = zoom + g.frac_zoom;
            let out = want.trunc() as i32;
            g.frac_zoom = want - out as f32;
            drop(g);
            if out != 0 {
                let _ = self.events.send(InputEvent::Pinch { delta: out });
            }
        }
    }

    fn gesture_end(&self) {
        let (quick, still, pinch_mode) = {
            let mut g = self.gesture.lock().unwrap();
            if !g.active {
                return;
            }
            g.active = false;
            (
                g.started_at.elapsed() < Duration::from_millis(320),
                g.moved < 4.0,
                g.pinch_mode,
            )
        };
        if quick && still && !pinch_mode {
            let _ = self.events.send(InputEvent::MouseButton {
                button: MouseButton::Right,
                pressed: true,
            });
            let _ = self.events.send(InputEvent::MouseButton {
                button: MouseButton::Right,
                pressed: false,
            });
        }
        if pinch_mode && self.pinch_agreed.load(Ordering::Relaxed) {
            let _ = self.events.send(InputEvent::PinchEnd);
        }
    }

    // ---- Connection --------------------------------------------------------

    fn connect(
        self: Arc<Self>,
        address: String,
        known: Option<KnownDevice>,
        display_name: String,
        auto: bool,
    ) {
        let fingerprint_hint = known.as_ref().map(|device| device.fingerprint.clone());
        let connect_generation = self.connect_generation.load(Ordering::Relaxed);
        if auto && self.auto_disconnected.load(Ordering::Relaxed) {
            return;
        }
        if let Some(hint) = &fingerprint_hint {
            if auto && self.stopped_peers.lock().unwrap().contains(hint) {
                return;
            }
            if auto && self.store().deleted.contains(hint) {
                return;
            }
            if self.is_connected(hint) {
                self.activate(hint);
                return;
            }
        }
        if self.connected_count() >= MAX_DEVICES {
            self.set_status(format!(
                "Error | Already connected to the maximum of {MAX_DEVICES} computers"
            ));
            return;
        }
        let connect_key = fingerprint_hint.clone().unwrap_or_else(|| address.clone());
        {
            let mut connecting = self.connecting.lock().unwrap();
            if !connecting.insert(connect_key.clone()) {
                return;
            }
        }
        struct ConnectGuard {
            controller: Arc<Controller>,
            key: String,
        }
        impl Drop for ConnectGuard {
            fn drop(&mut self) {
                self.controller.connecting.lock().unwrap().remove(&self.key);
            }
        }
        let _connect_guard = ConnectGuard {
            controller: self.clone(),
            key: connect_key,
        };
        let watcher = self.clone();
        let result: Result<(Arc<Session>, String, String, Option<u32>, bool)> =
            self.runtime.block_on(async {
            let identity = Identity::load_or_create(&self.data_dir)?;
            let endpoint = match known.as_ref() {
                Some(device) => {
                    transport::make_pinned_client_endpoint(&identity, &device.fingerprint)?
                }
                None => transport::make_client_endpoint(&identity)?,
            };
            let addr = normalize_addr(&address)?;
            let connection =
                tokio::time::timeout(Duration::from_secs(8), endpoint.connect(addr, "thekvm")?)
                    .await
                    .context("connect timed out")??;

            let mut fingerprint = fingerprint_hint.clone().unwrap_or_default();
            let mut peer_name = display_name.clone();

            if known.is_none() {
                // Allow/Deny ceremony on the desktop — no typed code.
                let (mut pair_send, mut pair_recv) = connection.open_bi().await?;
                write_frame(
                    &mut pair_send,
                    &WireMessage::PairRequest {
                        node_name: NODE_NAME.into(),
                        fingerprint_hex: identity.fingerprint_hex(),
                        client_kind: ClientKind::Android,
                        pairing_code: None,
                    },
                )
                .await?;
                let challenge = match read_frame(&mut pair_recv).await? {
                    Some(WireMessage::PairChallenge {
                        node_name,
                        fingerprint_hex,
                        ..
                    }) => (node_name, fingerprint_hex),
                    Some(WireMessage::Reject { reason }) => bail!("rejected: {reason}"),
                    _ => bail!("unexpected pairing reply"),
                };
                peer_name = challenge.0;
                fingerprint = challenge.1.to_ascii_lowercase();
                let tls_fingerprint = peer_fingerprint(&connection)?;
                if fingerprint != tls_fingerprint {
                    bail!("the computer's identity changed during pairing");
                }
                self.set_status(format!(
                    "Connecting | Allow access on {peer_name} to continue..."
                ));
                write_frame(
                    &mut pair_send,
                    &WireMessage::PairConfirm {
                        server_fingerprint_hex: fingerprint.clone(),
                    },
                )
                .await?;
                match tokio::time::timeout(APPROVAL_TIMEOUT, read_frame(&mut pair_recv)).await {
                    Ok(Ok(Some(WireMessage::Accepted { .. }))) => {}
                    Ok(Ok(Some(WireMessage::Reject { reason }))) => {
                        bail!("access denied on the computer: {reason}")
                    }
                    Ok(Ok(_)) => bail!("unexpected pairing answer"),
                    Ok(Err(error)) => bail!("pairing stream failed: {error:#}"),
                    Err(_) => bail!("no one approved the request on the computer (timed out)"),
                }
                let _ = pair_send.finish();
            }

            let (mut send, mut recv) = connection.open_bi().await?;
            write_frame(
                &mut send,
                &WireMessage::Hello(Hello {
                    node_name: NODE_NAME.into(),
                    mode: Mode::ServerClient,
                    client_kind: ClientKind::Android,
                    lock_screen_requested: false,
                    clipboard_enabled: false,
                    clipboard_tree: false,
                    screen_geometry: None,
                    smooth_scroll: true,
                    // Honest capability: this sender DOES emit raw
                    // Pinch/PinchEnd (gated on the desktop's Accepted).
                    pinch_zoom: true,
                    motion_lane: false,
                    link_id: None,
                    udp_motion: false,
                    overshoot_entry: false,
                    // This controller does not drive the desktop drag bridge
                    // or per-peer speed sliders yet: keep the neutral/absent
                    // values so older and newer desktops both accept us.
                    drag_bridge: false,
                    pointer_speed: None,
                    scroll_speed: None,
                    pointer_speed_fine: None,
                    scroll_speed_fine: None,
                    speeds_revision: 0,
                    sender_scales_speeds: false,
                }),
            )
            .await?;
            // Capture what the desktop advertises: its logical width
            // (auto-calibration: same finger stroke = same desktop
            // fraction on every machine) and raw-pinch acceptance.
            let (desktop_width, desktop_pinch) = match read_frame(&mut recv).await? {
                Some(WireMessage::Accepted {
                    screen_geometry,
                    pinch_zoom,
                    ..
                }) => (
                    screen_geometry
                        .and_then(|geom| (640..=16384).contains(&geom.width).then_some(geom.width)),
                    pinch_zoom,
                ),
                Some(WireMessage::Reject { reason }) => bail!("session rejected: {reason}"),
                _ => bail!("unexpected session reply"),
            };
            write_frame(&mut send, &WireMessage::StateSync(InputState::default())).await?;

            let (frame_tx, mut frame_rx) = tokio::sync::mpsc::unbounded_channel::<WireMessage>();
            let session = Arc::new(Session {
                connection,
                frames: frame_tx,
                alive: AtomicBool::new(true),
            });
            {
                let writer_session = session.clone();
                let writer_controller = watcher.clone();
                let writer_fp = fingerprint.clone();
                let mut send = send;
                tokio::spawn(async move {
                    // Mirror the pump's coalescing at the writer: after
                    // a stall, queued motion frames would otherwise
                    // replay the user's OLD path at the cursor (frames
                    // are ordered and all accepted). Fold consecutive
                    // MouseMove/SmoothWheel that are already queued.
                    let mut pending: Option<WireMessage> = None;
                    loop {
                        let mut message = match pending.take() {
                            Some(message) => message,
                            None => match frame_rx.recv().await {
                                Some(message) => message,
                                None => break,
                            },
                        };
                        match &mut message {
                            WireMessage::Input(packet) => match &mut packet.event {
                                InputEvent::MouseMove { dx, dy } => {
                                    while let Ok(next) = frame_rx.try_recv() {
                                        match next {
                                            WireMessage::Input(next_packet) => {
                                                match next_packet.event {
                                                    InputEvent::MouseMove {
                                                        dx: ndx,
                                                        dy: ndy,
                                                    } => {
                                                        *dx = dx.saturating_add(ndx);
                                                        *dy = dy.saturating_add(ndy);
                                                    }
                                                    other => {
                                                        pending = Some(WireMessage::Input(
                                                            kvm_core::InputPacket {
                                                                sequence: next_packet.sequence,
                                                                event: other,
                                                            },
                                                        ));
                                                        break;
                                                    }
                                                }
                                            }
                                            other => {
                                                pending = Some(other);
                                                break;
                                            }
                                        }
                                    }
                                }
                                InputEvent::SmoothWheel { x, y } => {
                                    while let Ok(next) = frame_rx.try_recv() {
                                        match next {
                                            WireMessage::Input(next_packet) => {
                                                match next_packet.event {
                                                    InputEvent::SmoothWheel {
                                                        x: nx,
                                                        y: ny,
                                                    } => {
                                                        *x = x.saturating_add(nx);
                                                        *y = y.saturating_add(ny);
                                                    }
                                                    other => {
                                                        pending = Some(WireMessage::Input(
                                                            kvm_core::InputPacket {
                                                                sequence: next_packet.sequence,
                                                                event: other,
                                                            },
                                                        ));
                                                        break;
                                                    }
                                                }
                                            }
                                            other => {
                                                pending = Some(other);
                                                break;
                                            }
                                        }
                                    }
                                }
                                _ => {}
                            },
                            _ => {}
                        }
                        let written = tokio::time::timeout(
                            Duration::from_millis(2000),
                            write_frame(&mut send, &message),
                        )
                        .await;
                        match written {
                            Ok(Ok(())) => {}
                            _ => break,
                        }
                    }
                    writer_session.alive.store(false, Ordering::Relaxed);
                    writer_controller.on_session_lost(&writer_fp, &writer_session);
                });
            }
            let watch = session.clone();
            let watch_fp = fingerprint.clone();
            let watch_controller = watcher.clone();
            tokio::spawn(async move {
                while let Ok(Some(message)) = read_frame(&mut recv).await {
                    match message {
                        WireMessage::Ping { nonce } => {
                            let _ = watch.queue(WireMessage::Pong { nonce });
                        }
                        WireMessage::TextResult { seq, ok } => {
                            // Delivery verdict for the typing bar: record
                            // and push a snapshot so Java clears (or keeps)
                            // the field based on what the desktop confirms.
                            *watch_controller.text_result.lock().unwrap() = (seq, ok);
                            watch_controller.emit();
                        }
                        _ => {}
                    }
                }
                watch.alive.store(false, Ordering::Relaxed);
                watch_controller.on_session_lost(&watch_fp, &watch);
            });
            Ok((session, fingerprint, peer_name, desktop_width, desktop_pinch))
        });

        match result {
            Ok((session, fingerprint, peer_name, desktop_width, desktop_pinch)) => {
                let name = if known.is_some() {
                    display_name
                } else {
                    peer_name
                };
                if auto
                    && (self.auto_disconnected.load(Ordering::Relaxed)
                        || self.stopped_peers.lock().unwrap().contains(&fingerprint))
                {
                    session.close();
                    return;
                }
                if self.connect_generation.load(Ordering::Relaxed) != connect_generation {
                    // Stop was pressed while this dial was in flight
                    // (possibly a long pairing wait): honour it even for
                    // manual connects instead of resurrecting the session.
                    session.close();
                    return;
                }
                if !auto {
                    self.auto_disconnected.store(false, Ordering::Relaxed);
                    self.stopped_peers.lock().unwrap().remove(&fingerprint);
                }
                let replaced = self.sessions.lock().unwrap().insert(
                    fingerprint.clone(),
                    ConnectedDevice {
                        name: name.clone(),
                        address: address.clone(),
                        session,
                        desktop_width,
                        pinch: desktop_pinch,
                    },
                );
                if let Some(old) = replaced {
                    old.session.close();
                }
                {
                    let mut order = self.session_order.lock().unwrap();
                    order.retain(|fp| fp != &fingerprint);
                    order.push(fingerprint.clone());
                }
                // Only explicit connects (or the first-ever session)
                // steal the active target: a background auto-connect
                // completing mid-drag must not retarget the user's input
                // to another computer.
                let should_activate = !auto || self.active.lock().unwrap().is_none();
                if should_activate {
                    *self.active.lock().unwrap() = Some(fingerprint.clone());
                }
                let mut store = self.store();
                if !store.deleted.contains(&fingerprint) {
                    store.devices.retain(|d| d.fingerprint != fingerprint);
                    store.devices.insert(
                        0,
                        KnownDevice {
                            name: name.clone(),
                            address,
                            fingerprint: fingerprint.clone(),
                        },
                    );
                    store.devices.truncate(MAX_DEVICES);
                    store.save(&self.data_dir);
                }
                self.reconnecting.store(false, Ordering::Relaxed);
                if should_activate {
                    *self.connected_name.lock().unwrap() =
                        format!("{} | {}", name, short_fp(&fingerprint));
                    *self.phase.lock().unwrap() = "control".into();
                    *self.status.lock().unwrap() = format!(
                        "Live | Controlling {name} | {} connected",
                        self.connected_count()
                    );
                } else {
                    *self.status.lock().unwrap() = format!(
                        "Live | {name} connected in background | {} connected",
                        self.connected_count()
                    );
                }
                self.emit();
            }
            Err(error) => self.set_status(format!("Error | {error:#}")),
        }
    }

    fn stop(&self, fingerprint: String) {
        // Bump the connect generation first: dials still in flight
        // close themselves on completion instead of resurrecting what
        // the user just stopped.
        self.connect_generation.fetch_add(1, Ordering::Relaxed);
        let targets: Vec<String> = {
            let sessions = self.sessions.lock().unwrap();
            if fingerprint.is_empty() {
                sessions.keys().cloned().collect()
            } else {
                vec![fingerprint.clone()]
            }
        };
        if fingerprint.is_empty() {
            // Stop-all: global latch + per-peer latches for every
            // currently connected computer.
            self.auto_disconnected.store(true, Ordering::Relaxed);
            self.retry_now.lock().unwrap().clear();
            let mut stopped = self.stopped_peers.lock().unwrap();
            for target in &targets {
                stopped.insert(target.clone());
            }
        } else {
            // Single-device stop: latch only this peer (and drop its
            // queued retry) — other computers keep auto-reconnecting.
            self.stopped_peers
                .lock()
                .unwrap()
                .insert(fingerprint.clone());
            self.retry_now
                .lock()
                .unwrap()
                .retain(|fp| fp != &fingerprint);
        }
        let stops_active = self
            .active
            .lock()
            .unwrap()
            .as_ref()
            .is_some_and(|active| targets.contains(active));
        for target in &targets {
            let removed = self.sessions.lock().unwrap().remove(target);
            if let Some(device) = removed {
                device.session.close();
            }
        }
        self.session_order
            .lock()
            .unwrap()
            .retain(|fp| !targets.contains(fp));
        if !stops_active {
            self.emit();
            return;
        }
        // Fallback follows connection order (session_order), never
        // HashMap iteration order. Lock order is sessions -> session_order,
        // matching emit(), so these can never ABBA-deadlock.
        let fallback = {
            let sessions = self.sessions.lock().unwrap();
            let order = self.session_order.lock().unwrap();
            order.iter().find(|fp| sessions.contains_key(*fp)).cloned()
        };
        *self.active.lock().unwrap() = fallback.clone();
        if let Some(next) = fallback {
            self.activate(&next);
        } else {
            self.reconnecting.store(false, Ordering::Relaxed);
            *self.connected_name.lock().unwrap() = String::new();
            *self.phase.lock().unwrap() = "devices".into();
            *self.status.lock().unwrap() =
                "Idle | auto-connect resumes after restart or Connect".into();
            self.emit();
        }
    }

    fn on_session_lost(&self, fingerprint: &str, session: &Arc<Session>) {
        session.alive.store(false, Ordering::Relaxed);
        let removed = {
            let mut sessions = self.sessions.lock().unwrap();
            let same = sessions
                .get(fingerprint)
                .map(|device| Arc::ptr_eq(&device.session, session))
                .unwrap_or(false);
            if same {
                sessions.remove(fingerprint);
                true
            } else {
                false
            }
        };
        if !removed {
            return;
        }
        self.session_order
            .lock()
            .unwrap()
            .retain(|fp| fp != fingerprint);
        if !self.auto_disconnected.load(Ordering::Relaxed)
            && !self.stopped_peers.lock().unwrap().contains(fingerprint)
            && !self.store().deleted.iter().any(|fp| fp == fingerprint)
        {
            self.retry_now.lock().unwrap().push(fingerprint.to_owned());
        }
        let was_active = self.active.lock().unwrap().as_deref() == Some(fingerprint);
        if !was_active {
            self.emit();
            return;
        }
        // Connection-order fallback (see stop()).
        let fallback = {
            let sessions = self.sessions.lock().unwrap();
            let order = self.session_order.lock().unwrap();
            order.iter().find(|fp| sessions.contains_key(*fp)).cloned()
        };
        *self.active.lock().unwrap() = fallback.clone();
        if let Some(next) = fallback {
            self.activate(&next);
        } else {
            self.reconnecting.store(true, Ordering::Relaxed);
            self.set_status("Reconnecting | connection dropped | retrying...".into());
        }
    }

    fn forget(&self, fingerprint: String) {
        let mut store = self.store();
        store.devices.retain(|d| d.fingerprint != fingerprint);
        if !store.deleted.contains(&fingerprint) {
            store.deleted.push(fingerprint.clone());
        }
        store.save(&self.data_dir);
        self.retry_now
            .lock()
            .unwrap()
            .retain(|fp| fp != &fingerprint);
        if self.is_connected(&fingerprint) {
            self.stop(fingerprint.clone());
        }
        self.set_status(format!(
            "Idle | pairing deleted | {} will not auto-connect",
            short_fp(&fingerprint)
        ));
    }

    /// Returns false when no computer is live, so Java can keep the
    /// typed text instead of clearing a field whose text never sent.
    fn send_text(&self, text: String) -> bool {
        // The wire validator caps TextInput at 48 KiB and the writer
        // treats ANY write error as session-fatal: an oversize paste
        // into the field must fail the send (Java keeps the text),
        // never nuke the connection. 40k leaves JSON-escape headroom.
        if text.len() > 40_000 {
            return false;
        }
        let paste = *self.paste_mode.lock().unwrap();
        let Some(session) = self.active_session() else {
            return false;
        };
        let seq = self.text_seq.fetch_add(1, Ordering::Relaxed);
        session.queue(WireMessage::TextInput { text, paste, seq })
    }

    /// One press+release for the explicit Left/Right click buttons. Sent
    /// through the same pump as gestures, so ordering with motion is kept.
    fn click(&self, button: MouseButton) {
        let _ = self.events.send(InputEvent::MouseButton {
            button,
            pressed: true,
        });
        let _ = self.events.send(InputEvent::MouseButton {
            button,
            pressed: false,
        });
    }
}

fn short_fp(fingerprint: &str) -> String {
    fingerprint.chars().take(8).collect()
}

fn normalize_addr(address: &str) -> Result<SocketAddr> {
    let address = address.trim();
    if let Ok(addr) = address.parse::<SocketAddr>() {
        return Ok(addr);
    }
    Ok(SocketAddr::new(address.parse()?, DEFAULT_PORT))
}

/// SHA-256 of the peer's leaf certificate — the same fingerprint the desktop
/// shows in its pairing dialog.
fn peer_fingerprint(conn: &quinn::Connection) -> Result<String> {
    let identity = conn.peer_identity().context("no peer certificate")?;
    let certs = identity
        .downcast::<Vec<rustls_pki_types::CertificateDer<'static>>>()
        .map_err(|_| anyhow!("unexpected peer identity type"))?;
    let leaf = certs.first().context("empty certificate chain")?;
    let mut hasher = Sha256::new();
    hasher.update(leaf.as_ref());
    let digest: [u8; 32] = hasher.finalize().into();
    Ok(digest.iter().map(|byte| format!("{byte:02x}")).collect())
}

/// Discovery + auto-reconnect for remembered computers.
fn discovery_loop(controller: Arc<Controller>) {
    let mut last_auto: HashMap<String, Instant> = HashMap::new();
    let mut discovered: Vec<(String, String, String, bool)> = Vec::new();
    loop {
        for fingerprint in controller.retry_now.lock().unwrap().drain(..) {
            last_auto.remove(&fingerprint);
        }
        let found = controller
            .runtime
            .block_on(scan(Duration::from_millis(900)))
            .unwrap_or_default();
        let store = controller.store();
        let known: HashMap<String, KnownDevice> = store
            .devices
            .iter()
            .map(|device| (device.fingerprint.clone(), device.clone()))
            .collect();
        discovered.clear();
        for (address, ad) in found {
            if ad.kind == ClientKind::Android {
                continue;
            }
            let remembered = known.contains_key(&ad.fingerprint_hex);
            let name = known
                .get(&ad.fingerprint_hex)
                .map(|device| device.name.clone())
                .unwrap_or_else(|| ad.node_name.clone());
            discovered.push((
                name,
                address.to_string(),
                ad.fingerprint_hex.clone(),
                remembered,
            ));
            if remembered
                && !controller.is_connected(&ad.fingerprint_hex)
                && !controller
                    .stopped_peers
                    .lock()
                    .unwrap()
                    .contains(&ad.fingerprint_hex)
            {
                let due = last_auto
                    .get(&ad.fingerprint_hex)
                    .map(|at| at.elapsed() > Duration::from_secs(20))
                    .unwrap_or(true);
                if due && controller.connected_count() < MAX_DEVICES {
                    last_auto.insert(ad.fingerprint_hex.clone(), Instant::now());
                    if let Some(device) = known.get(&ad.fingerprint_hex) {
                        let c = controller.clone();
                        let device = device.clone();
                        let name = device.name.clone();
                        let live_address = address.to_string();
                        std::thread::spawn(move || {
                            c.connect(live_address, Some(device), name, true)
                        });
                    }
                }
            }
        }
        {
            let sessions = controller.sessions.lock().unwrap();
            for (fingerprint, device) in sessions.iter() {
                if !discovered.iter().any(|row| &row.2 == fingerprint) {
                    discovered.push((
                        device.name.clone(),
                        device.address.clone(),
                        fingerprint.clone(),
                        true,
                    ));
                }
            }
        }
        let rows: Vec<DeviceDto> = discovered
            .iter()
            .map(|(name, address, fingerprint, known)| DeviceDto {
                name: name.clone(),
                address: address.clone(),
                fingerprint: fingerprint.clone(),
                known: *known,
                connected: controller.is_connected(fingerprint),
            })
            .collect();
        let count = discovered.len();
        controller.set_devices(rows);
        if controller.current_phase() != "control" {
            let status = if count == 0 {
                "No computers found | make sure TheKVM is running on a Windows or Linux computer"
                    .into()
            } else {
                format!(
                    "{count} computer(s) found | {} connected | remembered devices connect automatically",
                    controller.connected_count()
                )
            };
            *controller.status.lock().unwrap() = status;
            controller.emit();
        }
        std::thread::sleep(Duration::from_millis(1200));
    }
}

// ---------------------------------------------------------------------------
// JNI surface.
// ---------------------------------------------------------------------------

static CONTROLLER: OnceLock<Arc<Controller>> = OnceLock::new();

fn controller() -> Option<Arc<Controller>> {
    CONTROLLER.get().cloned()
}

fn jstring(env: &mut JNIEnv, value: JString) -> String {
    env.get_string(&value).map(|s| s.into()).unwrap_or_default()
}

/// `Native.nativeInit(dataDir, bridge)` — create the engine and bind the
/// Java `onEvent(String)` sink. Called once from `Application.onCreate`.
#[unsafe(no_mangle)]
pub extern "system" fn Java_dev_thekvm_app_Native_nativeInit(
    mut env: JNIEnv,
    _class: JClass,
    data_dir: JString,
    bridge: JObject,
) {
    let dir = std::path::PathBuf::from(jstring(&mut env, data_dir));
    let _ = std::fs::create_dir_all(&dir);
    if let Ok(vm) = env.get_java_vm() {
        let _ = bridge::VM.set(vm);
    }
    if let Ok(global) = env.new_global_ref(&bridge) {
        let _ = bridge::SINK.set(global);
    }
    let controller = Controller::new(dir);
    controller.start();
    let _ = CONTROLLER.set(controller);
}

#[unsafe(no_mangle)]
pub extern "system" fn Java_dev_thekvm_app_Native_nativeConnect(
    mut env: JNIEnv,
    _class: JClass,
    address: JString,
    fingerprint: JString,
    name: JString,
    known: jboolean,
) {
    let Some(controller) = controller() else {
        return;
    };
    let address = jstring(&mut env, address);
    let fingerprint = jstring(&mut env, fingerprint);
    let name = jstring(&mut env, name);
    let known_device = if known != 0 && !fingerprint.is_empty() && !name.is_empty() {
        Some(KnownDevice {
            name: name.clone(),
            address: address.clone(),
            fingerprint: fingerprint.clone(),
        })
    } else {
        None
    };
    std::thread::spawn(move || controller.connect(address, known_device, name, false));
}

#[unsafe(no_mangle)]
pub extern "system" fn Java_dev_thekvm_app_Native_nativeStop(
    mut env: JNIEnv,
    _class: JClass,
    fingerprint: JString,
) {
    if let Some(controller) = controller() {
        controller.stop(jstring(&mut env, fingerprint));
    }
}

#[unsafe(no_mangle)]
pub extern "system" fn Java_dev_thekvm_app_Native_nativeSwitch(
    mut env: JNIEnv,
    _class: JClass,
    fingerprint: JString,
) {
    if let Some(controller) = controller() {
        controller.activate(&jstring(&mut env, fingerprint));
    }
}

#[unsafe(no_mangle)]
pub extern "system" fn Java_dev_thekvm_app_Native_nativeForget(
    mut env: JNIEnv,
    _class: JClass,
    fingerprint: JString,
) {
    if let Some(controller) = controller() {
        controller.forget(jstring(&mut env, fingerprint));
    }
}

#[unsafe(no_mangle)]
pub extern "system" fn Java_dev_thekvm_app_Native_nativeTrackpad(
    _env: JNIEnv,
    _class: JClass,
    kind: jint,
    x: jfloat,
    y: jfloat,
    finger: jint,
    time_ms: i64,
) {
    if let Some(controller) = controller() {
        controller.on_trackpad(kind, x, y, finger, time_ms);
    }
}

#[unsafe(no_mangle)]
pub extern "system" fn Java_dev_thekvm_app_Native_nativeGestureStart(
    _env: JNIEnv,
    _class: JClass,
    x: jfloat,
    y: jfloat,
) {
    if let Some(controller) = controller() {
        controller.gesture_start(x, y);
    }
}

#[unsafe(no_mangle)]
pub extern "system" fn Java_dev_thekvm_app_Native_nativeGestureUpdate(
    _env: JNIEnv,
    _class: JClass,
    x: jfloat,
    y: jfloat,
    scale: jfloat,
    time_ms: i64,
) {
    if let Some(controller) = controller() {
        controller.gesture_update(x, y, scale, time_ms);
    }
}

#[unsafe(no_mangle)]
pub extern "system" fn Java_dev_thekvm_app_Native_nativeGestureEnd(_env: JNIEnv, _class: JClass) {
    if let Some(controller) = controller() {
        controller.gesture_end();
    }
}

#[unsafe(no_mangle)]
pub extern "system" fn Java_dev_thekvm_app_Native_nativeSetPointerSpeed(
    _env: JNIEnv,
    _class: JClass,
    value: jfloat,
) {
    if let Some(controller) = controller() {
        controller.set_pointer_gain(value);
    }
}

#[unsafe(no_mangle)]
pub extern "system" fn Java_dev_thekvm_app_Native_nativeSetDensity(
    _env: JNIEnv,
    _class: JClass,
    density: jfloat,
) {
    if let Some(controller) = controller() {
        controller.set_density(density);
    }
}

#[unsafe(no_mangle)]
pub extern "system" fn Java_dev_thekvm_app_Native_nativeSetPadSize(
    _env: JNIEnv,
    _class: JClass,
    width_dp: jfloat,
    height_dp: jfloat,
) {
    if let Some(controller) = controller() {
        controller.set_pad_size(width_dp, height_dp);
    }
}

#[unsafe(no_mangle)]
pub extern "system" fn Java_dev_thekvm_app_Native_nativeSetScrollSpeed(
    _env: JNIEnv,
    _class: JClass,
    value: jfloat,
) {
    if let Some(controller) = controller() {
        controller.set_scroll_gain(value);
    }
}

#[unsafe(no_mangle)]
pub extern "system" fn Java_dev_thekvm_app_Native_nativeSetNaturalScroll(
    _env: JNIEnv,
    _class: JClass,
    value: jboolean,
) {
    if let Some(controller) = controller() {
        controller.set_natural_scroll(value != 0);
    }
}

#[unsafe(no_mangle)]
pub extern "system" fn Java_dev_thekvm_app_Native_nativeCycleRotation(
    _env: JNIEnv,
    _class: JClass,
) {
    if let Some(controller) = controller() {
        controller.cycle_rotation();
    }
}

#[unsafe(no_mangle)]
pub extern "system" fn Java_dev_thekvm_app_Native_nativeSetRotation(
    _env: JNIEnv,
    _class: JClass,
    rotation: jint,
) {
    if let Some(controller) = controller() {
        controller.set_rotation(rotation);
    }
}

#[unsafe(no_mangle)]
pub extern "system" fn Java_dev_thekvm_app_Native_nativeSetPasteMode(
    _env: JNIEnv,
    _class: JClass,
    value: jboolean,
) {
    if let Some(controller) = controller() {
        controller.set_paste_mode(value != 0);
    }
}

#[unsafe(no_mangle)]
pub extern "system" fn Java_dev_thekvm_app_Native_nativeSendText(
    mut env: JNIEnv,
    _class: JClass,
    text: JString,
) -> jboolean {
    match controller() {
        Some(controller) => controller.send_text(jstring(&mut env, text)) as jboolean,
        None => 0,
    }
}

/// `direction`: +1 next computer, -1 previous (two-finger swipe crossing
/// and the header Prev/Next buttons share this path).
#[unsafe(no_mangle)]
pub extern "system" fn Java_dev_thekvm_app_Native_nativeSwitchNext(
    _env: JNIEnv,
    _class: JClass,
    direction: jint,
) {
    if let Some(controller) = controller() {
        controller.switch_relative(if direction < 0 { -1 } else { 1 });
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn boost_is_calm_slow_and_capped_fast() {
        assert_eq!(accel_boost(0.0), 1.0);
        // Deliberate strokes (~14 cm/s = 900 dp/s) stay unboosted.
        assert_eq!(accel_boost(900.0), 1.0);
        assert!(accel_boost(2_150.0) > 1.4 && accel_boost(2_150.0) < 1.6);
        assert_eq!(accel_boost(100_000.0), 1.6);
    }

    #[test]
    fn crossing_swipe_needs_long_sideways_travel() {
        // Fingers sweep left -> cross to the next computer (+1).
        assert_eq!(swipe_cross_direction(-180.0, 10.0), 1);
        // Fingers sweep right -> previous (-1).
        assert_eq!(swipe_cross_direction(180.0, -10.0), -1);
        // Short travel is a scroll wiggle, not a crossing.
        assert_eq!(swipe_cross_direction(-60.0, 0.0), 0);
        // Mostly-vertical travel scrolls; it must never cross.
        assert_eq!(swipe_cross_direction(-200.0, 180.0), 0);
        assert_eq!(swipe_cross_direction(0.0, -400.0), 0);
    }
}

/// `button`: 1 = right, anything else = left.
#[unsafe(no_mangle)]
pub extern "system" fn Java_dev_thekvm_app_Native_nativeClick(
    _env: JNIEnv,
    _class: JClass,
    button: jint,
) {
    if let Some(controller) = controller() {
        let button = if button == 1 {
            MouseButton::Right
        } else {
            MouseButton::Left
        };
        controller.click(button);
    }
}
