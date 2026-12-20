//! TheKVM Android controller: Slint UI + the real TheKVM QUIC stack.
//!
//! Android is controller-only: it drives Windows/Linux desktops and can
//! never capture or control another Android device. Pairing is purely
//! Allow/Deny on the desktop (no typed code). Several desktops can stay
//! connected at once; the active one receives all input until switched.

// On non-Android hosts this crate is compiled only so workspace tests and
// clippy can check it; everything is driven from `android_main`, so
// without that entry point the controller reads as dead code.
#![cfg_attr(not(target_os = "android"), allow(dead_code))]

slint::include_modules!();

// Only the Android entry point needs the activity handle; gating it lets
// the crate compile (and its tests run) on desktop hosts in CI.
use anyhow::{anyhow, bail, Context, Result};
#[cfg(target_os = "android")]
use kvm_core::InputPacket;
use kvm_core::{ClientKind, InputEvent, InputState, Mode, MouseButton};
use kvm_protocol::discovery::scan;
use kvm_protocol::pairing::Identity;
use kvm_protocol::transport;
use kvm_protocol::wire::{read_frame, write_frame, Hello, MeshConfig, MeshScreen, WireMessage};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
#[cfg(target_os = "android")]
use slint::android::android_activity::AndroidApp;
#[cfg(target_os = "android")]
use slint::{ComponentHandle, Model};
use slint::{Global, ModelRc, SharedString, VecModel, Weak};
use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};

const NODE_NAME: &str = "Android controller";
const MAX_DEVICES: usize = 15;
const DEFAULT_PORT: u16 = 42110;
/// Long enough for a human to notice the desktop card and click Allow.
const APPROVAL_TIMEOUT: Duration = Duration::from_secs(180);

/// A tap is a press shorter than this that moved less than `TAP_MAX_MOVE`.
/// Anything longer or further is a cursor drag, never a click.
const TAP_MAX_MS: u128 = 320;
const TAP_MAX_MOVE: f32 = 10.0;
/// Press-and-hold: after this long with the finger down the left button
/// latches so the next motion drags or selects text — the trackpad
/// behaviour of keeping the button down instead of clicking on release.
const DRAG_HOLD_MS: u64 = 300;
/// Short guard before a tap's click is emitted. A second finger arriving
/// (or a two-finger gesture starting) cancels it, so a scroll or pinch
/// never leaves a stray left click behind.
const CLICK_GUARD_MS: u64 = 70;

#[derive(Clone, Serialize, Deserialize)]
struct KnownDevice {
    name: String,
    address: String,
    fingerprint: String,
}

#[derive(Clone, Serialize, Deserialize)]
struct GridEntry {
    name: String,
    fingerprint: String,
    col: i32,
    row: i32,
}

#[derive(Default, Serialize, Deserialize)]
struct Store {
    devices: Vec<KnownDevice>,
    paste_mode: bool,
    horizontal_mode: bool,
    /// Fingerprints explicitly deleted by the user. A deleted pairing is
    /// never restored to the auto-connect list, even after a restart.
    #[serde(default)]
    deleted: Vec<String>,
    #[serde(default = "default_true")]
    dark_mode: bool,
    #[serde(default)]
    multi_node: bool,
    #[serde(default = "default_mesh_mode")]
    mesh_mode: String,
    #[serde(default)]
    mesh_grid: Vec<GridEntry>,
    /// Trackpad gain applied to finger movement (1.0 = one desktop pixel
    /// per CSS pixel). Persisted so the feel survives a restart.
    #[serde(default = "default_pointer_speed")]
    pointer_speed: f32,
    /// Two-finger scroll gain.
    #[serde(default = "default_scroll_speed")]
    scroll_speed: f32,
    /// Natural = content follows the fingers (the platform default).
    #[serde(default = "default_true")]
    natural_scroll: bool,
    /// Quarter turns applied to finger deltas: 0/1/2/3 => 0/90/180/270°.
    /// Needed when the phone is held sideways but the UI stays upright.
    #[serde(default)]
    rotation: i32,
}

fn default_true() -> bool {
    true
}

fn default_pointer_speed() -> f32 {
    1.4
}

fn default_scroll_speed() -> f32 {
    1.0
}

fn rotation_label(quarter_turns: i32) -> &'static str {
    match quarter_turns & 3 {
        1 => "90°",
        2 => "180°",
        3 => "270°",
        _ => "0°",
    }
}

fn default_mesh_mode() -> String {
    "bidirectional".to_owned()
}

impl Store {
    fn load(dir: &std::path::Path) -> Self {
        std::fs::read_to_string(dir.join("android-devices.json"))
            .ok()
            .and_then(|text| serde_json::from_str(&text).ok())
            .unwrap_or_default()
    }
    fn save(&self, dir: &std::path::Path) {
        if let Ok(text) = serde_json::to_string_pretty(self) {
            let _ = std::fs::write(dir.join("android-devices.json"), text);
        }
    }
}

struct Session {
    connection: quinn::Connection,
    /// Every frame for this session (input AND Ping replies) goes through
    /// this one channel to the single writer task that owns the stream.
    /// The old design shared an async mutex between the input pump and
    /// the Ping watcher: one stalled Pong write held the lock forever,
    /// the pump's lock wait had no timeout, and touch frames silently
    /// stopped after the first movement.
    frames: tokio::sync::mpsc::UnboundedSender<WireMessage>,
    /// Set false by the writer/reader the moment the session dies, so
    /// senders fail fast instead of queueing into a dead channel.
    alive: AtomicBool,
}

impl Session {
    /// Close the underlying QUIC connection. Dropping our Arc alone leaves
    /// the peer's inbound link alive, which lets it dial back into us after
    /// a manual Disconnect — the one-way "they can enter, we cannot" state.
    fn close(&self) {
        self.alive.store(false, Ordering::Relaxed);
        self.connection
            .close(quinn::VarInt::from_u32(0), b"manual disconnect");
    }

    /// Queue one input frame. False means the session is dead and the
    /// caller should evict + reconnect instead of dropping the event
    /// into a black hole.
    fn queue(&self, message: WireMessage) -> bool {
        self.alive.load(Ordering::Relaxed) && self.frames.send(message).is_ok()
    }

    /// Push the whole multi-node arrangement to this desktop on its own
    /// stream, so it never interleaves with ordered input frames.
    async fn send_mesh(&self, mesh: MeshConfig) -> Result<()> {
        let (mut send, _recv) = self.connection.open_bi().await?;
        write_frame(&mut send, &WireMessage::MeshConfig(mesh)).await?;
        send.finish()?;
        Ok(())
    }
}

struct ConnectedDevice {
    name: String,
    address: String,
    session: Arc<Session>,
}

#[derive(Default)]
struct TouchState {
    points: HashMap<i32, (f32, f32)>,
    down_at: Option<Instant>,
    moved: f32,
    multi: bool,
    /// True once a press-and-hold has turned the gesture into a button drag.
    dragging: bool,
    /// Sub-pixel motion carried between touch reports. Without this,
    /// `(delta * gain) as i32` truncates slow drags to zero on every event,
    /// so the cursor moves once and then appears dead.
    frac_dx: f32,
    frac_dy: f32,
}

struct GestureState {
    active: bool,
    last_center: (f32, f32),
    last_scale: f32,
    started_at: Instant,
    moved: f32,
    frac_x: f32,
    frac_y: f32,
}

impl Default for GestureState {
    fn default() -> Self {
        Self {
            active: false,
            last_center: (0.0, 0.0),
            last_scale: 1.0,
            started_at: Instant::now(),
            moved: 0.0,
            frac_x: 0.0,
            frac_y: 0.0,
        }
    }
}

struct Controller {
    runtime: tokio::runtime::Runtime,
    data_dir: std::path::PathBuf,
    sessions: Mutex<HashMap<String, ConnectedDevice>>,
    active: Mutex<Option<String>>,
    touch: Arc<Mutex<TouchState>>,
    gesture: Mutex<GestureState>,
    events: tokio::sync::mpsc::UnboundedSender<InputEvent>,
    paste_mode: Mutex<bool>,
    horizontal_mode: Mutex<bool>,
    /// Trackpad gain (desktop pixels per CSS pixel).
    pointer_speed: Mutex<f32>,
    /// Two-finger scroll gain.
    scroll_speed: Mutex<f32>,
    natural_scroll: Mutex<bool>,
    /// Quarter turns applied to finger deltas (0..3).
    rotation: Mutex<i32>,
    /// Invalidates a deferred click when a second finger arrives, so a
    /// two-finger gesture never leaves a stray left click behind.
    click_gen: Arc<AtomicU64>,
    /// Invalidates the press-and-hold timer of a stale gesture.
    hold_gen: Arc<AtomicU64>,
    /// True while a multi-finger gesture is in progress; suppresses the
    /// stray left click Slint synthesizes when a second finger arrives.
    multi_finger: Arc<AtomicBool>,
    /// Fingerprints whose session died and should reconnect on the next poll.
    retry_now: Mutex<Vec<String>>,
    /// Connect attempts currently in flight (fingerprint, or address for
    /// first contact). Without this, auto-connect respawned a second —
    /// then third — attempt while the first was still waiting for the
    /// desktop Allow click; the sessions replaced each other, the
    /// desktop closed the loser, and the UI flipped between the
    /// trackpad and the device list every few seconds.
    connecting: Mutex<std::collections::HashSet<String>>,
    /// One process-wide input sequence. It must never reset when a
    /// session reconnects: the desktop deduplicates by sequence, so a
    /// restarted counter reads as stale/replayed frames and the new
    /// session's touches are dropped until it catches up.
    next_sequence: AtomicU64,
    /// Current UI phase as last set, so background events (a lost
    /// background session, a discovery refresh) never yank the user
    /// out of the trackpad or settings screen they are looking at.
    phase: Mutex<String>,
    /// Latched by any manual Disconnect/Stop. Cleared only by a fresh app
    /// process (or an explicit Connect by the user). While set, NO automatic
    /// reconnect — outgoing or incoming — is attempted.
    auto_disconnected: AtomicBool,
    /// Fingerprint selected in the grid popup for tap-to-place.
    pending_device: Mutex<String>,
    /// Fingerprint currently being dragged in the grid popup.
    dragging: Mutex<String>,
    /// Last discovery snapshot, used to rebuild the grid popup model.
    discovered_rows: Mutex<Vec<(String, String, String, bool)>>,
    ui: OnceLock<Weak<App>>,
    // Live diagnostics: touch events received vs frames actually written.
    touch_count: AtomicU64,
    frame_count: AtomicU64,
    gesture_count: AtomicU64,
    last_delta: Mutex<(i32, i32)>,
}

impl Controller {
    fn notify_ui(&self, apply: impl FnOnce(&App) + Send + 'static) {
        let Some(ui) = self.ui.get() else { return };
        let ui = ui.clone();
        let _ = slint::invoke_from_event_loop(move || {
            if let Some(ui) = ui.upgrade() {
                apply(&ui);
            }
        });
    }

    fn set_phase(&self, phase: &str) {
        *self.phase.lock().unwrap() = phase.to_owned();
        let value = SharedString::from(phase);
        self.notify_ui(move |ui| ui.set_phase(value));
    }

    fn current_phase(&self) -> String {
        self.phase.lock().unwrap().clone()
    }

    fn set_status(&self, status: String) {
        let value = SharedString::from(status);
        self.notify_ui(move |ui| ui.set_status(value));
    }

    fn set_connected_name(&self, name: String) {
        let value = SharedString::from(name);
        self.notify_ui(move |ui| ui.set_connected_name(value));
    }

    fn set_reconnecting(&self, reconnecting: bool) {
        self.notify_ui(move |ui| ui.set_reconnecting(reconnecting));
    }

    fn publish_diag(&self) {
        let touch = self.touch_count.load(Ordering::Relaxed);
        let frames = self.frame_count.load(Ordering::Relaxed);
        let (dx, dy) = *self.last_delta.lock().unwrap();
        let gestures = self.gesture_count.load(Ordering::Relaxed);
        let line = format!("touch {touch} · sent {frames} · gest {gestures} · last {dx},{dy}");
        self.notify_ui(move |ui| ui.set_touch_debug(SharedString::from(line)));
    }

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

    /// Rebuild the remembered list so connection indicators stay current.
    fn refresh_remembered(&self) {
        let sessions = self.sessions.lock().unwrap();
        let rows: Vec<KnownItem> = self
            .store()
            .devices
            .into_iter()
            .map(|device| KnownItem {
                name: SharedString::from(device.name),
                fingerprint: SharedString::from(device.fingerprint.clone()),
                connected: sessions.contains_key(&device.fingerprint),
            })
            .collect();
        self.notify_ui(move |ui| {
            ui.set_remembered(ModelRc::new(VecModel::from(rows)));
        });
    }

    fn activate(&self, fingerprint: &str) {
        let device = {
            let sessions = self.sessions.lock().unwrap();
            sessions.get(fingerprint).map(|device| device.name.clone())
        };
        let Some(name) = device else { return };
        *self.active.lock().unwrap() = Some(fingerprint.to_owned());
        self.set_reconnecting(false);
        self.set_connected_name(format!("{} · {}", name, short_fp(fingerprint)));
        self.set_phase("control");
        self.set_status(format!(
            "Live · Controlling {} · {} connected",
            name,
            self.connected_count()
        ));
    }

    /// Rotate a delta by the configured quarter turns. 0 = as drawn;
    /// 1/2/3 = 90°/180°/270°. When the activity itself rotates, the UI
    /// coordinates already follow the screen, so 0 is the correct default;
    /// the setting exists for grips where the UI stays upright.
    fn rotate(&self, dx: f32, dy: f32) -> (f32, f32) {
        match *self.rotation.lock().unwrap() & 3 {
            1 => (dy, -dx),
            2 => (-dx, -dy),
            3 => (-dy, dx),
            _ => (dx, dy),
        }
    }

    fn pointer_gain(&self) -> f32 {
        *self.pointer_speed.lock().unwrap()
    }

    fn scroll_gain(&self) -> f32 {
        *self.scroll_speed.lock().unwrap()
    }

    /// Emit one click after a short guard. The guard exists because Slint
    /// synthesises a release for the primary finger when a second finger
    /// lands; cancelling on the second finger keeps two-finger gestures
    /// click-free. `click_gen` makes the cancellation deterministic
    /// instead of racing an arbitrary sleep.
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

    /// Start the press-and-hold timer for a fresh single-finger touch.
    /// If the finger is still down, still alone, and has not travelled
    /// like a cursor drag when the timer fires, latch the left button so
    /// the next motion selects/drags. Releasing then produces a normal
    /// click at the resting position.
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
            if state.points.len() == 1 && !state.dragging && state.moved < TAP_MAX_MOVE {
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

    // ---- Persistent feel settings ----
    fn set_pointer_gain(&self, value: f32) {
        let value = value.clamp(0.4, 4.0);
        *self.pointer_speed.lock().unwrap() = value;
        let mut store = self.store();
        store.pointer_speed = value;
        store.save(&self.data_dir);
        self.notify_ui(move |ui| ui.set_pointer_speed(value));
    }

    fn set_scroll_gain(&self, value: f32) {
        let value = value.clamp(0.4, 4.0);
        *self.scroll_speed.lock().unwrap() = value;
        let mut store = self.store();
        store.scroll_speed = value;
        store.save(&self.data_dir);
        self.notify_ui(move |ui| ui.set_scroll_speed(value));
    }

    fn set_natural_scroll(&self, value: bool) {
        *self.natural_scroll.lock().unwrap() = value;
        let mut store = self.store();
        store.natural_scroll = value;
        store.save(&self.data_dir);
        self.notify_ui(move |ui| ui.set_natural_scroll(value));
    }

    fn cycle_rotation(&self) {
        let next = {
            let mut r = self.rotation.lock().unwrap();
            *r = (*r + 1) & 3;
            *r
        };
        // Odd quarter turns are the "side" grip: the typing bar goes
        // single-line as before, but the delta transform now follows the
        // same setting so it cannot disagree with the layout.
        let side = next % 2 == 1;
        *self.horizontal_mode.lock().unwrap() = side;
        let mut store = self.store();
        store.rotation = next;
        store.horizontal_mode = side;
        store.save(&self.data_dir);
        let label = SharedString::from(rotation_label(next));
        self.notify_ui(move |ui| {
            ui.set_rotation_label(label);
            ui.set_horizontal_mode(side);
        });
    }

    fn on_trackpad(&self, kind: i32, x: f32, y: f32, finger: i32) {
        let count = self.touch_count.fetch_add(1, Ordering::Relaxed) + 1;
        if self.active_session().is_none() {
            return;
        }
        let mut touch = self.touch.lock().unwrap();
        match kind {
            0 => {
                if touch.points.is_empty() {
                    touch.down_at = Some(Instant::now());
                    touch.moved = 0.0;
                    touch.frac_dx = 0.0;
                    touch.frac_dy = 0.0;
                    touch.multi = false;
                    touch.dragging = false;
                    // A fresh primary down always starts a clean gesture:
                    // a stale multi flag from a two-finger gesture whose
                    // end was swallowed must never mute this one.
                    self.multi_finger.store(false, Ordering::Relaxed);
                    self.arm_hold();
                } else if touch.points.contains_key(&finger) {
                    // Duplicate down with no matching up (the pointer was
                    // taken by the two-finger gesture handler): start over
                    // instead of treating this as a second finger, which
                    // would suppress every move until the next up.
                    touch.points.clear();
                    touch.down_at = Some(Instant::now());
                    touch.moved = 0.0;
                    touch.frac_dx = 0.0;
                    touch.frac_dy = 0.0;
                    touch.multi = false;
                    touch.dragging = false;
                    self.multi_finger.store(false, Ordering::Relaxed);
                    self.arm_hold();
                } else {
                    // Second finger: this is a scroll/pinch, never a click.
                    touch.multi = true;
                    self.multi_finger.store(true, Ordering::Relaxed);
                    self.cancel_pending();
                    // A hold may already have latched the left button; do
                    // not leave the desktop stuck mid-drag.
                    self.release_drag(&mut touch);
                }
                touch.points.insert(finger, (x, y));
            }
            2 => {
                let old = match touch.points.get(&finger).copied() {
                    Some(pos) => pos,
                    None => {
                        touch.down_at.get_or_insert_with(Instant::now);
                        touch.points.insert(finger, (x, y));
                        return;
                    }
                };
                let dx = x - old.0;
                let dy = y - old.1;
                touch.moved += dx.abs() + dy.abs();
                touch.points.insert(finger, (x, y));

                // Exactly one finger and no second finger seen: move the
                // pointer. Rotation, gain and the sub-pixel carry all live
                // here so slow drags stay smooth instead of truncating.
                if touch.points.len() == 1 && !self.multi_finger.load(Ordering::Relaxed) {
                    let (rx, ry) = self.rotate(dx, dy);
                    let gain = self.pointer_gain();
                    let want_x = rx * gain + touch.frac_dx;
                    let want_y = ry * gain + touch.frac_dy;
                    let out_dx = want_x.trunc() as i32;
                    let out_dy = want_y.trunc() as i32;
                    touch.frac_dx = want_x - out_dx as f32;
                    touch.frac_dy = want_y - out_dy as f32;
                    *self.last_delta.lock().unwrap() = (out_dx, out_dy);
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
                    // The press-and-hold already pressed the button;
                    // lifting finishes the drag (and is a click if the
                    // finger never moved).
                    self.release_drag(&mut touch);
                } else {
                    let tap = touch
                        .down_at
                        .map(|at| {
                            at.elapsed().as_millis() < TAP_MAX_MS && touch.moved < TAP_MAX_MOVE
                        })
                        .unwrap_or(false);
                    // A tap is one click; two quick taps become a double
                    // click at the OS, exactly like a mouse. Two-finger
                    // right-click is produced by gesture_end.
                    if tap && !touch.multi && !self.multi_finger.load(Ordering::Relaxed) {
                        self.deferred_click(MouseButton::Left);
                    }
                }
                touch.points.remove(&finger);
                if touch.points.is_empty() {
                    touch.down_at = None;
                    touch.multi = false;
                    // Invalidate the hold timer for the gesture that just
                    // ended so it cannot press a button after the lift.
                    self.hold_gen.fetch_add(1, Ordering::SeqCst);
                }
            }
            _ => {
                self.release_drag(&mut touch);
                touch.points.clear();
                touch.down_at = None;
                touch.multi = false;
                self.multi_finger.store(false, Ordering::Relaxed);
                self.cancel_pending();
            }
        }
        if count.is_multiple_of(8) {
            self.publish_diag();
        }
    }

    // ---- Two-finger gestures: centre movement scrolls, scale zooms ----
    fn gesture_start(&self, x: f32, y: f32) {
        let mut g = self.gesture.lock().unwrap();
        g.active = true;
        g.last_center = (x, y);
        g.last_scale = 1.0;
        g.started_at = Instant::now();
        g.moved = 0.0;
        g.frac_x = 0.0;
        g.frac_y = 0.0;
        self.multi_finger.store(true, Ordering::Relaxed);
        // A scroll/pinch is not a click: cancel the tap click and the hold.
        self.cancel_pending();
    }

    fn gesture_update(&self, x: f32, y: f32, scale: f32) {
        let count = self.gesture_count.fetch_add(1, Ordering::Relaxed) + 1;
        if count.is_multiple_of(6) {
            self.publish_diag();
        }
        let (dx, dy, zoom) = {
            let mut g = self.gesture.lock().unwrap();
            if !g.active {
                return;
            }
            let dx = x - g.last_center.0;
            let dy = y - g.last_center.1;
            g.moved += dx.abs() + dy.abs();
            g.last_center = (x, y);
            // Slint scale is cumulative; convert the change to 120ths.
            let zoom = (scale - g.last_scale) * 240.0;
            g.last_scale = scale;
            (dx, dy, zoom)
        };
        let (rx, ry) = self.rotate(dx, dy);
        let gain = self.scroll_gain();
        let natural = *self.natural_scroll.lock().unwrap();
        // Natural scrolling: content follows the fingers (wheel deltas are
        // the opposite sign). The sub-pixel carry keeps slow two-finger
        // scrolls from truncating to zero.
        let want_x = if natural { -rx } else { rx } * gain;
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
        if sx != 0 || sy != 0 {
            let _ = self.events.send(InputEvent::SmoothWheel { x: sx, y: sy });
        }
        if zoom.abs() >= 1.0 {
            let _ = self.events.send(InputEvent::Pinch { delta: zoom as i32 });
        }
    }

    fn gesture_end(&self) {
        let (quick, still) = {
            let mut g = self.gesture.lock().unwrap();
            if !g.active {
                return;
            }
            g.active = false;
            (
                g.started_at.elapsed() < Duration::from_millis(320),
                g.moved < 16.0,
            )
        };
        // A quick two-finger tap is a right click.
        if quick && still {
            let _ = self.events.send(InputEvent::MouseButton {
                button: MouseButton::Right,
                pressed: true,
            });
            let _ = self.events.send(InputEvent::MouseButton {
                button: MouseButton::Right,
                pressed: false,
            });
        }
        // Always release the synthetic Ctrl held by a pinch expansion.
        let _ = self.events.send(InputEvent::PinchEnd);
        // The two-finger gesture handler takes the pointers away from the
        // trackpad TouchArea, so a finger that was already down may never
        // receive its own `up`. Clear the single-finger state here; without
        // this the next one-finger drag sees a non-empty point set, marks
        // itself multi, and every move is suppressed — the "cursor moves
        // once, then a second gesture does nothing" failure.
        {
            let mut touch = self.touch.lock().unwrap();
            touch.points.clear();
            touch.down_at = None;
            touch.multi = false;
            touch.dragging = false;
            touch.frac_dx = 0.0;
            touch.frac_dy = 0.0;
        }
        self.cancel_pending();
        self.multi_finger.store(false, Ordering::Relaxed);
    }

    /// Connect to one desktop. `known = None` means first contact: complete
    /// the desktop's Allow/Deny ceremony before opening the input stream.
    fn connect(
        self: Arc<Self>,
        address: String,
        known: Option<KnownDevice>,
        display_name: String,
        auto: bool,
    ) {
        let fingerprint_hint = known.as_ref().map(|device| device.fingerprint.clone());
        // A manual Disconnect latches "no automatic reconnect" for this
        // process. Explicit Connect (auto = false) is the only way to re-arm
        // it short of restarting the app.
        if auto && self.auto_disconnected.load(Ordering::Relaxed) {
            return;
        }
        if let Some(hint) = &fingerprint_hint {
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
                "Error · Already connected to the maximum of {MAX_DEVICES} computers"
            ));
            return;
        }
        // One attempt per computer at a time. A pairing wait can last
        // minutes (a human must click Allow); auto-connect must not
        // spawn parallel attempts that replace each other's sessions.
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
        let result: Result<(Arc<Session>, String, String)> = self.runtime.block_on(async {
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
                // ---- Allow/Deny ceremony (no typed code anywhere) ----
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
                // The challenge fingerprint must be the one in the TLS cert.
                let tls_fingerprint = peer_fingerprint(&connection)?;
                if fingerprint != tls_fingerprint {
                    bail!("the computer's identity changed during pairing");
                }

                // Confirm our side, then wait for the human to click Allow
                // on the desktop. The desktop sends Accepted only after that.
                self.set_status(format!(
                    "Connecting · Allow access on {peer_name} to continue…"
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

            // ---- Input session on a fresh stream of the same connection ----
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
                    pinch_zoom: false,
                    motion_lane: false,
                    link_id: None,
                    udp_motion: false,
                    overshoot_entry: true,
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
            match read_frame(&mut recv).await? {
                Some(WireMessage::Accepted { .. }) => {}
                Some(WireMessage::Reject { reason }) => bail!("session rejected: {reason}"),
                _ => bail!("unexpected session reply"),
            }
            write_frame(&mut send, &WireMessage::StateSync(InputState::default())).await?;

            // One writer task owns the send stream. Input frames, Ping
            // replies and typed text all queue through `frames`, so no
            // lock can ever be held across a stalled network write.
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
                    while let Some(message) = frame_rx.recv().await {
                        let written = tokio::time::timeout(
                            Duration::from_millis(2000),
                            write_frame(&mut send, &message),
                        )
                        .await;
                        match written {
                            Ok(Ok(())) => {
                                writer_controller
                                    .frame_count
                                    .fetch_add(1, Ordering::Relaxed);
                            }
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
                    if let WireMessage::Ping { nonce } = message {
                        // Queue the Pong through the writer; never write
                        // to the stream from here.
                        let _ = watch.queue(WireMessage::Pong { nonce });
                    }
                }
                // Stream closed: the desktop ended the session. Drop the
                // stale entry so discovery reconnects instead of wedging.
                watch.alive.store(false, Ordering::Relaxed);
                watch_controller.on_session_lost(&watch_fp, &watch);
            });
            Ok((session, fingerprint, peer_name))
        });

        match result {
            Ok((session, fingerprint, peer_name)) => {
                let name = if known.is_some() {
                    display_name
                } else {
                    peer_name
                };
                // An in-flight auto-connect may finish after a manual Stop.
                // Never resurrect a session or re-arm auto-connect in that
                // case — close it and leave the Disconnect intact.
                if auto && self.auto_disconnected.load(Ordering::Relaxed) {
                    session.close();
                    return;
                }
                if !auto {
                    // An explicit Connect is fresh user intent: auto-connect
                    // is allowed again from here on.
                    self.auto_disconnected.store(false, Ordering::Relaxed);
                }
                // Replacing a live session (should not happen with the
                // in-flight guard, but belt and braces): close the old
                // connection so the desktop never holds two links from
                // this phone and arbitrates between them.
                let replaced = self.sessions.lock().unwrap().insert(
                    fingerprint.clone(),
                    ConnectedDevice {
                        name: name.clone(),
                        address: address.clone(),
                        session,
                    },
                );
                if let Some(old) = replaced {
                    old.session.close();
                }
                *self.active.lock().unwrap() = Some(fingerprint.clone());
                let mut store = self.store();
                // A deleted pairing can be used manually but is NEVER
                // written back to the auto-connect list.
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
                self.set_reconnecting(false);
                self.set_connected_name(format!("{} · {}", name, short_fp(&fingerprint)));
                self.set_phase("control");
                self.set_status(format!(
                    "Live · Controlling {name} · {} connected",
                    self.connected_count()
                ));
                self.refresh_remembered();
            }
            Err(error) => self.set_status(format!("Error · {error:#}")),
        }
    }

    /// Stop one device (empty fingerprint = the active one) and either fall
    /// back to another live session or return to the Devices page.
    fn stop(&self, fingerprint: String) {
        // A deliberate Disconnect means: stay disconnected until the user
        // reconnects explicitly or restarts the app. Latch it BEFORE closing
        // anything so watcher-driven reconnects see it.
        self.auto_disconnected.store(true, Ordering::Relaxed);
        self.retry_now.lock().unwrap().clear();
        let targets: Vec<String> = {
            let sessions = self.sessions.lock().unwrap();
            if fingerprint.is_empty() {
                sessions.keys().cloned().collect()
            } else {
                vec![fingerprint]
            }
        };
        // Stopping a background computer must not switch the active one
        // or move the user between screens; only an active stop does.
        let stops_active = self
            .active
            .lock()
            .unwrap()
            .as_ref()
            .is_some_and(|active| targets.contains(active));
        for target in &targets {
            let removed = self.sessions.lock().unwrap().remove(target);
            if let Some(device) = removed {
                // Dropping our Arc is not enough: close the QUIC connection
                // so the peer cannot dial back into a half-dead link.
                device.session.close();
            }
        }
        self.refresh_remembered();
        if !stops_active {
            return;
        }
        let fallback = {
            let sessions = self.sessions.lock().unwrap();
            sessions.keys().next().cloned()
        };
        *self.active.lock().unwrap() = fallback.clone();
        if let Some(next) = fallback {
            self.activate(&next);
        } else {
            self.set_reconnecting(false);
            self.set_connected_name(String::new());
            self.set_phase("devices");
            self.set_status("Idle · auto-connect resumes after restart or Connect".into());
        }
    }

    /// Called when a session's writer or reader dies.
    /// Only removes the entry if it is still the same session object, so a
    /// reconnect that already happened is never torn down by a stale watcher.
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
        if !self.auto_disconnected.load(Ordering::Relaxed)
            && !self.store().deleted.iter().any(|fp| fp == fingerprint)
        {
            self.retry_now.lock().unwrap().push(fingerprint.to_owned());
        }
        self.refresh_remembered();
        // A background computer dying must never touch what the user is
        // looking at or which computer is active.
        let was_active = self.active.lock().unwrap().as_deref() == Some(fingerprint);
        if !was_active {
            return;
        }
        let fallback = self.sessions.lock().unwrap().keys().next().cloned();
        *self.active.lock().unwrap() = fallback.clone();
        if let Some(next) = fallback {
            self.activate(&next);
        } else {
            // Stay on the trackpad and say what is happening; discovery
            // retries within a poll and the reconnect restores Live.
            // Throwing the user back to Devices on every transient drop
            // was the visible "glitching between sections" bug.
            self.set_reconnecting(true);
            self.set_status("Reconnecting · connection dropped — retrying…".into());
        }
    }

    /// Delete a pairing permanently. The peer is removed from the
    /// auto-connect list and tombstoned so neither an in-flight connect nor
    /// a session-drop retry can restore it, now or after a restart.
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
        } else {
            self.refresh_remembered();
        }
        self.set_status(format!(
            "Idle · pairing deleted · {} will not auto-connect",
            short_fp(&fingerprint)
        ));
    }

    /// Rebuild the grid popup's machine list from discovery + saved cells.
    fn publish_grid(&self, discovered: &[(String, String, String, bool)]) {
        *self.discovered_rows.lock().unwrap() = discovered.to_vec();
        let store = self.store();
        let mut rows: Vec<GridNode> = Vec::new();
        for (name, _, fingerprint, _) in discovered {
            if rows
                .iter()
                .any(|row| row.fingerprint.as_str() == fingerprint)
            {
                continue;
            }
            let cell = store
                .mesh_grid
                .iter()
                .find(|entry| entry.fingerprint == *fingerprint);
            rows.push(GridNode {
                name: SharedString::from(name.clone()),
                fingerprint: SharedString::from(fingerprint.clone()),
                col: cell.map(|entry| entry.col).unwrap_or(-1),
                row: cell.map(|entry| entry.row).unwrap_or(-1),
            });
        }
        for entry in &store.mesh_grid {
            if !rows
                .iter()
                .any(|row| row.fingerprint.as_str() == entry.fingerprint)
            {
                rows.push(GridNode {
                    name: SharedString::from(entry.name.clone()),
                    fingerprint: SharedString::from(entry.fingerprint.clone()),
                    col: entry.col,
                    row: entry.row,
                });
            }
        }
        self.notify_ui(move |ui| ui.set_grid_nodes(ModelRc::new(VecModel::from(rows))));
    }

    fn refresh_grid(&self) {
        let rows = self.discovered_rows.lock().unwrap().clone();
        self.publish_grid(&rows);
    }

    fn toggle_theme(&self) {
        let mut store = self.store();
        store.dark_mode = !store.dark_mode;
        store.save(&self.data_dir);
        let dark = store.dark_mode;
        self.notify_ui(move |ui| {
            Theme::get(ui).set_dark(dark);
            ui.set_dark_mode(dark);
        });
    }

    fn toggle_multi_node(&self) {
        let mut store = self.store();
        store.multi_node = !store.multi_node;
        store.save(&self.data_dir);
        let enabled = store.multi_node;
        self.notify_ui(move |ui| ui.set_multi_node(enabled));
        self.refresh_grid();
    }

    fn set_mesh_mode(&self, mode: String) {
        if !matches!(
            mode.as_str(),
            "bidirectional" | "server_client" | "client_only"
        ) {
            return;
        }
        let mut store = self.store();
        store.mesh_mode = mode.clone();
        store.save(&self.data_dir);
        self.notify_ui(move |ui| ui.set_mesh_mode(SharedString::from(mode)));
    }

    fn grid_device_tap(&self, fingerprint: String) {
        let mut pending = self.pending_device.lock().unwrap();
        *pending = if *pending == fingerprint {
            String::new()
        } else {
            fingerprint.clone()
        };
        let value = pending.clone();
        drop(pending);
        self.notify_ui(move |ui| ui.set_pending_device(SharedString::from(value)));
    }

    fn grid_cell_down(&self, col: i32, row: i32) {
        if !(0..5).contains(&col) || !(0..3).contains(&row) {
            return;
        }
        let store = self.store();
        let occupant = store
            .mesh_grid
            .iter()
            .find(|entry| entry.col == col && entry.row == row)
            .map(|entry| entry.fingerprint.clone());
        if let Some(fingerprint) = occupant {
            *self.dragging.lock().unwrap() = fingerprint.clone();
            let fp = SharedString::from(fingerprint);
            self.notify_ui(move |ui| {
                ui.set_drag_fingerprint(fp);
                ui.set_drag_active(true);
            });
        } else {
            let pending = self.pending_device.lock().unwrap().clone();
            if !pending.is_empty() {
                self.place_node(&pending, col, row);
                *self.pending_device.lock().unwrap() = String::new();
                self.notify_ui(|ui| ui.set_pending_device(SharedString::from("")));
            }
        }
        let (c, r) = (col, row);
        self.notify_ui(move |ui| {
            ui.set_hover_col(c);
            ui.set_hover_row(r);
        });
    }

    fn grid_cell_move(&self, col: i32, row: i32) {
        if self.dragging.lock().unwrap().is_empty() {
            return;
        }
        self.notify_ui(move |ui| {
            ui.set_hover_col(col);
            ui.set_hover_row(row);
        });
    }

    fn grid_cell_up(&self, col: i32, row: i32) {
        let fingerprint = std::mem::take(&mut *self.dragging.lock().unwrap());
        self.notify_ui(|ui| ui.set_drag_active(false));
        if fingerprint.is_empty() || !(0..5).contains(&col) || !(0..3).contains(&row) {
            self.refresh_grid();
            return;
        }
        self.place_node(&fingerprint, col, row);
    }

    /// Place one machine in a cell, evicting whatever occupied it so every
    /// cell holds at most one machine.
    fn place_node(&self, fingerprint: &str, col: i32, row: i32) {
        let mut store = self.store();
        let name = store
            .mesh_grid
            .iter()
            .find(|entry| entry.fingerprint == fingerprint)
            .map(|entry| entry.name.clone())
            .or_else(|| {
                self.discovered_rows
                    .lock()
                    .unwrap()
                    .iter()
                    .find(|row| row.2 == fingerprint)
                    .map(|row| row.0.clone())
            })
            .unwrap_or_else(|| short_fp(fingerprint));
        store.mesh_grid.retain(|entry| {
            !(entry.fingerprint == fingerprint) && !(entry.col == col && entry.row == row)
        });
        if store.mesh_grid.len() >= 15 {
            self.set_status("Error · The grid holds at most 15 computers".into());
            return;
        }
        store.mesh_grid.push(GridEntry {
            name,
            fingerprint: fingerprint.to_owned(),
            col,
            row,
        });
        store.save(&self.data_dir);
        self.refresh_grid();
    }

    fn remove_grid_node(&self, fingerprint: String) {
        let mut store = self.store();
        store
            .mesh_grid
            .retain(|entry| entry.fingerprint != fingerprint);
        store.save(&self.data_dir);
        *self.dragging.lock().unwrap() = String::new();
        *self.pending_device.lock().unwrap() = String::new();
        self.notify_ui(|ui| {
            ui.set_drag_active(false);
            ui.set_pending_device(SharedString::from(""));
        });
        self.refresh_grid();
    }

    /// Apply the grid to every connected desktop. Each one rebuilds its
    /// layout from the same placements, so adjacent cells cross into each
    /// other and the right edge wraps to the left edge of its row.
    fn apply_mesh(self: Arc<Self>) {
        let store = self.store();
        let screens: Vec<MeshScreen> = store
            .mesh_grid
            .iter()
            .map(|entry| MeshScreen {
                fingerprint_hex: entry.fingerprint.to_ascii_lowercase(),
                node_name: entry.name.clone(),
                col: entry.col,
                row: entry.row,
                // Grid entries carry no address in this legacy engine;
                // receivers resolve neighbours from their peer books.
                address: None,
            })
            .collect();
        let mesh = MeshConfig {
            mode: store.mesh_mode.clone(),
            screens,
            horizontal_edges: true,
            vertical_edges: true,
            wrap_edges: true,
        };
        self.notify_ui(|ui| ui.set_mesh_applying(true));
        let controller = self.clone();
        std::thread::spawn(move || {
            let sessions: Vec<Arc<Session>> = controller
                .sessions
                .lock()
                .unwrap()
                .values()
                .map(|device| device.session.clone())
                .collect();
            let mut applied = 0usize;
            let mut failed = 0usize;
            for session in sessions {
                match controller.runtime.block_on(session.send_mesh(mesh.clone())) {
                    Ok(()) => applied += 1,
                    Err(error) => {
                        failed += 1;
                        tracing::warn!(%error, "mesh config push failed");
                    }
                }
            }
            let status = if applied == 0 {
                "Grid saved locally — connect a computer to apply it everywhere".to_owned()
            } else {
                format!(
                    "Grid applied to {applied} computer(s){}, right edge wraps around",
                    if failed > 0 {
                        format!(" · {failed} failed")
                    } else {
                        String::new()
                    }
                )
            };
            controller.set_status(status);
            controller.notify_ui(|ui| ui.set_mesh_applying(false));
        });
    }

    fn send_text(&self, text: String) {
        let paste = *self.paste_mode.lock().unwrap();
        let Some(session) = self.active_session() else {
            return;
        };
        // Through the session's single writer like every other frame:
        // no second lock holder can ever stall typing or touch.
        session.queue(WireMessage::TextInput { text, paste, seq: 0 });
    }
}

fn short_fp(fingerprint: &str) -> String {
    fingerprint.chars().take(8).collect()
}

fn normalize_addr(address: &str) -> Result<std::net::SocketAddr> {
    let address = address.trim();
    if let Ok(addr) = address.parse::<std::net::SocketAddr>() {
        return Ok(addr);
    }
    Ok(std::net::SocketAddr::new(address.parse()?, DEFAULT_PORT))
}

/// SHA-256 of the peer's leaf certificate — same fingerprint the desktop uses.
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

#[cfg(target_os = "android")]
#[unsafe(no_mangle)]
fn android_main(app: AndroidApp) {
    let data_dir = app
        .internal_data_path()
        .unwrap_or_else(|| std::path::PathBuf::from("/data/local/tmp/thekvm"));
    let _ = std::fs::create_dir_all(&data_dir);

    let runtime = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()
        .expect("tokio runtime");

    let (event_tx, mut event_rx) = tokio::sync::mpsc::unbounded_channel::<InputEvent>();
    let store = Store::load(&data_dir);

    // Slint's backend drives input itself; the trackpad TouchArea in the UI
    // delivers every motion event to `on_trackpad` via the Rust callback.
    slint::android::init(app).expect("Slint Android backend");

    let ui = App::new().expect("create UI");
    let controller = Arc::new(Controller {
        runtime,
        data_dir: data_dir.clone(),
        sessions: Mutex::new(HashMap::new()),
        active: Mutex::new(None),
        touch: Arc::new(Mutex::new(TouchState::default())),
        gesture: Mutex::new(GestureState::default()),
        events: event_tx,
        paste_mode: Mutex::new(store.paste_mode),
        horizontal_mode: Mutex::new(store.horizontal_mode),
        pointer_speed: Mutex::new(store.pointer_speed.clamp(0.4, 4.0)),
        scroll_speed: Mutex::new(store.scroll_speed.clamp(0.4, 4.0)),
        natural_scroll: Mutex::new(store.natural_scroll),
        rotation: Mutex::new(store.rotation.rem_euclid(4)),
        click_gen: Arc::new(AtomicU64::new(0)),
        hold_gen: Arc::new(AtomicU64::new(0)),
        multi_finger: Arc::new(AtomicBool::new(false)),
        retry_now: Mutex::new(Vec::new()),
        connecting: Mutex::new(std::collections::HashSet::new()),
        next_sequence: AtomicU64::new(1),
        phase: Mutex::new("devices".to_string()),
        auto_disconnected: AtomicBool::new(false),
        pending_device: Mutex::new(String::new()),
        dragging: Mutex::new(String::new()),
        discovered_rows: Mutex::new(Vec::new()),
        ui: OnceLock::new(),
        touch_count: AtomicU64::new(0),
        frame_count: AtomicU64::new(0),
        gesture_count: AtomicU64::new(0),
        last_delta: Mutex::new((0, 0)),
    });
    controller.ui.set(ui.as_weak()).ok();

    // Input frames go to the ACTIVE desktop only, queued onto that
    // session's single writer task (which owns the stream and counts
    // frames actually written). The pump itself never touches the
    // network, so it can never stall behind a dead connection: a
    // failed queue means the session is dead — evict and reconnect.
    let pump = controller.clone();
    controller.runtime.spawn(async move {
        while let Some(event) = event_rx.recv().await {
            let Some((fingerprint, session)) = pump.active_entry() else {
                continue;
            };
            let sequence = pump.next_sequence.fetch_add(1, Ordering::Relaxed);
            if !session.queue(WireMessage::Input(InputPacket { sequence, event })) {
                pump.on_session_lost(&fingerprint, &session);
            }
        }
    });

    // The receiver expires an input lease after ~45s of no inbound input.
    // A zero-delta motion frame is harmless to inject and keeps the session
    // alive while the phone is idle (reading the screen, typing, switching).
    let keepalive = controller.clone();
    let keepalive_tx = keepalive.events.clone();
    controller.runtime.spawn(async move {
        loop {
            tokio::time::sleep(Duration::from_secs(20)).await;
            if keepalive.active_session().is_some() {
                let _ = keepalive_tx.send(InputEvent::MouseMove { dx: 0, dy: 0 });
            }
        }
    });

    let discovery = controller.clone();
    std::thread::spawn(move || discovery_loop(discovery));

    ui.on_connect_selected({
        let controller = controller.clone();
        move || {
            let view = controller.ui.get().unwrap().upgrade().unwrap();
            let index = view.get_selected();
            let devices = view.get_devices();
            if index < 0 || index as usize >= devices.row_count() {
                return;
            }
            let device = devices.row_data(index as usize).unwrap();
            let address = device.address.to_string();
            let fingerprint = device.fingerprint.to_string();
            let name = device.name.to_string();
            let known = controller
                .store()
                .devices
                .into_iter()
                .find(|entry| entry.fingerprint == fingerprint);
            controller.set_status("Connecting…".into());
            let controller = controller.clone();
            std::thread::spawn(move || controller.connect(address, known, name, false));
        }
    });
    ui.on_toggle_theme({
        let c = controller.clone();
        move || c.toggle_theme()
    });
    ui.on_toggle_multi_node({
        let c = controller.clone();
        move || c.toggle_multi_node()
    });
    ui.on_set_mesh_mode({
        let c = controller.clone();
        move |mode| c.set_mesh_mode(mode.to_string())
    });
    ui.on_open_mesh_grid({
        let c = controller.clone();
        move || {
            c.refresh_grid();
            c.notify_ui(|ui| ui.set_grid_open(true));
        }
    });
    ui.on_close_mesh_grid({
        let c = controller.clone();
        move || c.notify_ui(|ui| ui.set_grid_open(false))
    });
    ui.on_grid_device_tap({
        let c = controller.clone();
        move |fp| c.grid_device_tap(fp.to_string())
    });
    ui.on_grid_cell_down({
        let c = controller.clone();
        move |col, row| c.grid_cell_down(col, row)
    });
    ui.on_grid_cell_move({
        let c = controller.clone();
        move |col, row| c.grid_cell_move(col, row)
    });
    ui.on_grid_cell_up({
        let c = controller.clone();
        move |col, row| c.grid_cell_up(col, row)
    });
    ui.on_apply_mesh({
        let c = controller.clone();
        move || {
            let c = c.clone();
            c.apply_mesh();
        }
    });
    ui.on_remove_grid_node({
        let c = controller.clone();
        move |fp| c.remove_grid_node(fp.to_string())
    });
    ui.on_disconnect({
        let c = controller.clone();
        move || c.stop(String::new())
    });
    ui.on_stop_device({
        let c = controller.clone();
        move |fp| c.stop(fp.to_string())
    });
    ui.on_switch_device({
        let c = controller.clone();
        move |fp| c.activate(&fp.to_string())
    });
    ui.on_open_devices({
        let c = controller.clone();
        move || {
            c.set_connected_name(
                c.active
                    .lock()
                    .unwrap()
                    .as_ref()
                    .and_then(|fp| c.sessions.lock().unwrap().get(fp).map(|d| d.name.clone()))
                    .unwrap_or_default(),
            );
            c.set_phase("devices");
        }
    });
    ui.on_open_settings({
        let c = controller.clone();
        move || c.set_phase("settings")
    });
    ui.on_back({
        let c = controller.clone();
        move || {
            let phase = if c.active_session().is_some() {
                "control"
            } else {
                "devices"
            };
            c.set_phase(phase);
        }
    });
    ui.on_forget({
        let c = controller.clone();
        move |fp| c.forget(fp.to_string())
    });
    ui.on_toggle_paste({
        let c = controller.clone();
        move || {
            let value = {
                let mut paste = c.paste_mode.lock().unwrap();
                *paste = !*paste;
                *paste
            };
            let mut store = c.store();
            store.paste_mode = value;
            store.save(&c.data_dir);
            c.notify_ui(move |ui| ui.set_paste_mode(value));
        }
    });
    ui.on_send_text({
        let c = controller.clone();
        move |text| c.send_text(text.to_string())
    });
    ui.on_trackpad_event({
        let c = controller.clone();
        move |kind, x, y, finger| c.on_trackpad(kind, x, y, finger)
    });
    ui.on_gesture_start({
        let c = controller.clone();
        move |x, y| c.gesture_start(x, y)
    });
    ui.on_gesture_update({
        let c = controller.clone();
        move |x, y, scale| c.gesture_update(x, y, scale)
    });
    ui.on_gesture_end({
        let c = controller.clone();
        move || c.gesture_end()
    });
    ui.on_toggle_horizontal({
        let c = controller.clone();
        move || {
            let value = {
                let mut mode = c.horizontal_mode.lock().unwrap();
                *mode = !*mode;
                *mode
            };
            let mut store = c.store();
            store.horizontal_mode = value;
            store.save(&c.data_dir);
            c.notify_ui(move |ui| ui.set_horizontal_mode(value));
        }
    });
    ui.on_adjust_pointer_speed({
        let c = controller.clone();
        move |delta| {
            let value = c.pointer_gain() + delta;
            c.set_pointer_gain(value);
        }
    });
    ui.on_adjust_scroll_speed({
        let c = controller.clone();
        move |delta| {
            let value = c.scroll_gain() + delta;
            c.set_scroll_gain(value);
        }
    });
    ui.on_toggle_natural_scroll({
        let c = controller.clone();
        move || {
            let value = !*c.natural_scroll.lock().unwrap();
            c.set_natural_scroll(value);
        }
    });
    ui.on_cycle_rotation({
        let c = controller.clone();
        move || c.cycle_rotation()
    });

    Theme::get(&ui).set_dark(store.dark_mode);
    ui.set_dark_mode(store.dark_mode);
    ui.set_multi_node(store.multi_node);
    ui.set_mesh_mode(SharedString::from(store.mesh_mode.clone()));
    controller.refresh_grid();
    ui.set_paste_mode(store.paste_mode);
    ui.set_horizontal_mode(store.horizontal_mode);
    ui.set_pointer_speed(store.pointer_speed.clamp(0.4, 4.0));
    ui.set_scroll_speed(store.scroll_speed.clamp(0.4, 4.0));
    ui.set_natural_scroll(store.natural_scroll);
    ui.set_rotation_label(SharedString::from(rotation_label(store.rotation)));
    ui.set_phase(SharedString::from("devices"));
    ui.set_status("Discovered · scanning for computers…".into());
    controller.refresh_remembered();

    ui.run().expect("run UI");
}

fn discovery_loop(controller: Arc<Controller>) {
    let mut last_auto: HashMap<String, Instant> = HashMap::new();
    let mut discovered: Vec<(String, String, String, bool)> = Vec::new();
    loop {
        // A dropped session should retry immediately, not after the 20s backoff.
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

            if remembered && !controller.is_connected(&ad.fingerprint_hex) {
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
                        // Use the address from THIS discovery, not possibly
                        // stale persisted data (DHCP / network changes).
                        let live_address = address.to_string();
                        std::thread::spawn(move || {
                            c.connect(live_address, Some(device), name, true)
                        });
                    }
                }
            }
        }

        // Include live sessions whose advertisement has not arrived yet.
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

        controller.publish_grid(&discovered);
        let count = discovered.len();
        let rows: Vec<(String, String, String, bool)> = discovered.clone();
        let connected: Vec<bool> = rows
            .iter()
            .map(|row| controller.is_connected(&row.2))
            .collect();
        // While the user is on the trackpad, the Live/Reconnecting
        // status owns the line; discovery must not repaint it every
        // couple of seconds (the visible status flicker).
        if controller.current_phase() != "control" {
            let status = if count == 0 {
                "No computers found — make sure TheKVM is running on a Windows or Linux computer"
                    .into()
            } else {
                format!(
                    "{count} computer(s) found · {} connected · remembered devices connect automatically",
                    controller.connected_count()
                )
            };
            controller.set_status(status);
        }
        controller.notify_ui(move |ui| {
            let items: Vec<DeviceItem> = rows
                .iter()
                .enumerate()
                .map(
                    |(index, (name, address, fingerprint, remembered))| DeviceItem {
                        name: SharedString::from(name.clone()),
                        address: SharedString::from(address.clone()),
                        fingerprint: SharedString::from(fingerprint.clone()),
                        known: *remembered,
                        connected: connected[index],
                    },
                )
                .collect();
            ui.set_devices(ModelRc::new(VecModel::from(items)));
        });
        std::thread::sleep(Duration::from_millis(1200));
    }
}
