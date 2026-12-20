//! XInput2 raw capture for logged-in X11 sessions.
//!
//! X11 does not impose Wayland's compositor boundary, so a user-session
//! daemon can subscribe to XI2 raw events without opening `/dev/input`. The
//! backend grabs all master devices only while a topology session is active;
//! in local mode it observes raw input and leaves the normal X11 event path
//! untouched. HID usages use the standard X11 keycode-to-evdev offset, which
//! preserves physical keys rather than translating through the local layout.
//!
//! DUAL-SCROLL CONTRACT (Linux half) — read before touching set_exclusive,
//! GrabKind, or ignored_sources. While this machine drives a peer, scroll
//! must reach ONLY the peer. The active grab (see set_exclusive) diverts
//! local delivery into the grab window; WITHOUT the hold, every scroll
//! applies locally AND remotely (dual scroll). The own-device filter (see
//! ignored_sources) drops our own uinput injector's echo so a received
//! drive is never re-captured and sent back (that loop reads as dual
//! scroll from the other side, plus a drive fight). Removing either half
//! reopens one of those shapes. The Windows half lives in capture.rs
//! (DUAL-SCROLL CONTRACT there).

use crate::{capture::CaptureBackend, PlatformError};
use kvm_core::{InputEvent, KeyEvent, MouseButton};
use std::collections::{HashMap, HashSet};
use std::os::fd::AsRawFd;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::Duration;
use x11rb::connection::Connection;
use x11rb::protocol::xfixes::ConnectionExt as XFixesConnectionExt;
use x11rb::protocol::xinput::{self, ConnectionExt as XInputConnectionExt};
use x11rb::protocol::xproto::{self, ConnectionExt as XprotoConnectionExt};
use x11rb::rust_connection::RustConnection;

// XIAllDevices (0), NOT XIAllMasterDevices (1): raw button releases and
// libinput tap-to-click releases are only delivered to an all-devices raw
// selection on Xorg. Subscribing to masters alone observed presses but lost
// releases, stranding Left in CapturedState and breaking tap/double-tap and
// leaving a held button in every handoff StateSync. Selecting all devices
// emits both a slave copy (deviceid == sourceid) and a master copy
// (deviceid != sourceid); keep only the slave copy so each physical event is
// processed exactly once.
const ALL_RAW_DEVICES: u16 = 0;
const FIXED_POINT_SCALE: f64 = 4_294_967_296.0;

/// Own-device (injector echo) set refresh cadence (see
/// [`X11Capture::refresh_own_sources`]): the receiver injector's uinput
/// slaves are created per inbound session, long after this backend, so a
/// numeric slave id first seen as physical can later be reused by our own
/// injector. Re-resolving the name set every few seconds keeps the echo
/// filter honest without a per-event X round trip.
const OWN_SOURCE_REFRESH: Duration = Duration::from_secs(3);

/// Blocking adapter around XInput2's raw event stream.
pub struct X11Capture {
    connection: RustConnection,
    root: xproto::Window,
    exclusive: bool,
    /// Which suppression hold is active while exclusive (see
    /// set_exclusive): the XI2 active grab where servers accept it, else
    /// Deskflow-style core pointer+keyboard grabs.
    grab_kind: GrabKind,
    /// XI device selectors this backend actually holds while
    /// grab_kind is Xi (see xi_grab_sweep): Mint's Xorg answers
    /// XIUngrabDevice for never-held abstract selectors with BadValue,
    /// so release must target exactly these, never the full sweep.
    grab_held: Vec<u16>,
    motion_x: f64,
    motion_y: f64,
    /// Invisible override-redirect input-only window that owns grabbed
    /// core events while driving (see GrabKind::Core): the grab targets
    /// this window so the grabbed stream has somewhere to be read from.
    /// Grabbing root suppresses equally well, but then nobody receives.
    grab_window: xproto::Window,
    /// Last grabbed-core pointer position (root coords): relative steps
    /// derive from successive MotionNotify events. Reset on every grab
    /// engage so a stale position can never teleport the cursor. Doubles
    /// as the recenter-cage sensor (see maybe_recenter_cage).
    core_last: Option<(i16, i16)>,
    /// Root pixel dims (measured once at creation): the recenter cage
    /// and edge math work in these, never in fallback dims.
    screen_dims: (u16, u16),
    /// Swallowing a cage warp's echo (see maybe_recenter_cage): events
    /// remaining to anchor-but-never-emit. A radius check would eat an
    /// unbounded fling that starts right at the warp; a small count
    /// swallows the warp echo plus in-flight pre-warp positions and
    /// then resumes with a correct anchor either way.
    cage_quiet: u8,
    /// The cage warp target while `cage_quiet` is active: the first
    /// arrival landing near it proves the warp echo has been consumed,
    /// so the quiet window clears immediately instead of burning the
    /// remaining count on genuine motion (near-edge micro-freezes).
    cage_target: Option<(i16, i16)>,
    /// Slave-device ids owned by our own uinput injector ("TheKVM Virtual
    /// Mouse/Keyboard"). Raw events carry only numeric source ids, so the
    /// set is resolved by device name and refreshed periodically: the
    /// injector creates its devices per receiver session, which can postdate
    /// this capture backend.
    ignored_sources: Vec<xinput::DeviceId>,
    /// Slave-device ids EVER observed on this backend (own or physical):
    /// a never-seen id triggers exactly one own-device re-query (see
    /// is_own_source), so hot steady-state costs nothing and a device born
    /// after the last refresh leaks at most one event instead of seconds
    /// of them. Bounded (cleared past 512 — re-queries heal).
    seen_sources: HashSet<xinput::DeviceId>,
    last_source_refresh: std::time::Instant,
    /// XI2 smooth-scroll valuators per slave device (axis number +
    /// 120ths per raw unit): trackpads whose scroll classes carry
    /// NO_EMULATION emit no button 4-7 events at all, so without this
    /// map two-finger scroll is uncapturable in every grab kind. Keyed
    /// by source id (valuator layouts differ per device); refreshed
    /// with the own-device set. Empty on servers without scroll
    /// classes — the button path below is untouched.
    scroll_axes: HashMap<xinput::DeviceId, Vec<ScrollAxis>>,
    /// Per-slave-device motion semantics for XI raw reports: true when
    /// the device's axis-0 valuator is Absolute (Xwayland pointers,
    /// tablets, touchscreens — raw axes carry screen POSITIONS, not
    /// deltas), false for Relative (classic Xorg mice/trackpads —
    /// deltas). Feeding positions in as deltas would integrate screen
    /// coords as giant flings; ignoring them drops every move. Resolved
    /// at creation and per never-seen source (see is_own_source);
    /// unknown sources default Relative (today's behavior). Bounded
    /// with seen_sources.
    motion_absolute: HashMap<xinput::DeviceId, bool>,
    /// Last absolute pointer position per absolute-motion source (see
    /// above): consecutive positions difference into the relative steps
    /// the router integrates. Seeded on first sight (anchor-only,
    /// emits nothing) so a stale position can never teleport the
    /// cursor. Cleared with motion_absolute past the bound.
    abs_pos: HashMap<xinput::DeviceId, (f64, f64)>,
    /// Fractional 120ths remainder per (device, scroll axis): raw
    /// valuator deltas arrive fractional, and truncating each event
    /// would eat slow scrolls whole.
    scroll_bank: HashMap<(xinput::DeviceId, usize), f64>,
    /// Per-device scroll-phase axis lock (see ScrollPhase): horizontal
    /// pans stop leaking vertical cross-talk into the peer (and vice
    /// versa), matching the Windows PTP tap's lock gesture-for-gesture.
    scroll_phase: HashMap<xinput::DeviceId, ScrollPhase>,
    /// Inbound-diverted arrivals already warned about (see
    /// INBOUND_DIVERTED): the journal line fires at most once per
    /// window while the shape persists, never per event.
    diverted_seen: u64,
    last_divert_warn: Option<std::time::Instant>,
    /// Whether the server answered XFixes version negotiation (probed
    /// once at creation): gates cursor hiding, which has no fallback.
    xfixes_cursor: bool,
    /// Whether we currently hold one XFixes hide on the root cursor.
    /// Hide/show counts are strictly paired here (hide only when false,
    /// show only when true) across every engage/release path plus Drop,
    /// so a failed show retries on the next release instead of leaking
    /// an invisible cursor.
    cursor_hidden: bool,
    /// Left-pointer cursor passed to a core grab. Cursor 0 tells the
    /// server to leave the shape alone, which inherits a watch/hourglass
    /// from whatever was busy at engage. Allocated once, freed on drop.
    grab_cursor: u32,
    /// First grab-engage failure of the current run (see next_event):
    /// a transiently held pointer (compositor popup, racing release
    /// flush) must NOT nuke the backend — capture keeps flowing
    /// ungrabbed and the engage retries with backoff, failing only
    /// after seconds of continuous refusal (a genuinely wedged
    /// server), which is what earns a backend rebuild.
    grab_retry_since: Option<std::time::Instant>,
    /// Last engage-failure journal line: one loud warn per run, then
    /// quiet retries — a contested grab must not flood the journal at
    /// poll rate while it clears.
    last_grab_warn: Option<std::time::Instant>,
    /// Read-only multitouch gesture tap (see mt_pinch): X11 hides
    /// trackpad touches behind relative motion, so pinch spread arrives
    /// from the evdev tap, never from the X stream. Empty when no MT
    /// node is usable — pinch unavailable, everything else intact.
    mt_pinch: crate::mt_pinch::MtPinchTap,
    /// Typematic hold-repeat state (HID usage -> press/last-repeat stamps).
    /// X11 servers differ on whether a held key re-presses via XI raw: some
    /// emit repeats, some emit a single press and rely on the local toolkit
    /// to repeat. A Windows receiver never auto-repeats an injected hold, so
    /// a single-press server would delete exactly one char per Backspace hold
    /// remotely. This map synthesizes repeats for the silent case while
    /// staying quiet when the server already repeats (each observed re-press
    /// refreshes the stamp, so synthesis never doubles it). Modifiers never
    /// repeat by OS convention and are excluded at emission time.
    held_keys: HashMap<u16, (std::time::Instant, std::time::Instant)>,
    /// Motion derived from a raw report that ALSO carried a whole
    /// scroll detent: the wheel returns first, the pointer step is
    /// queued here and emitted by the next next_event call instead of
    /// being discarded (scroll-while-moving drift was lost at report
    /// rate). Bounded: past the cap the extra step drops, motion is
    /// superseded by the next report anyway.
    pending_events: std::collections::VecDeque<InputEvent>,
    /// Evdev capture + EVIOCGRAB fallback while an external X grab
    /// (lock screen) refuses our XI/Core grabs.
    evdev_fallback: Option<crate::evdev_capture::EvdevCapture>,
}

/// Initial hold before the first synthesized repeat, then the steady rate.
/// Matches desktop typematic feel (~500ms delay, ~30Hz repeat).
const REPEAT_INITIAL_DELAY: Duration = Duration::from_millis(500);
const REPEAT_INTERVAL: Duration = Duration::from_millis(33);

/// True for USB HID modifier usages, which never auto-repeat by OS convention.
fn is_modifier_usage(usage: u16) -> bool {
    (0xe0..=0xe7).contains(&usage)
}

/// Next synthesized hold-repeat due now, if any: the most recently pressed
/// non-modifier still held past the initial delay whose last repeat (observed
/// or synthesized) is older than the interval. Pure over the stamp map so the
/// selection rule is unit-tested without X hardware.
fn due_repeat(
    held: &HashMap<u16, (std::time::Instant, std::time::Instant)>,
    now: std::time::Instant,
) -> Option<u16> {
    let mut best: Option<(u16, std::time::Instant)> = None;
    for (usage, (pressed_at, last_repeat)) in held {
        if is_modifier_usage(*usage) {
            continue;
        }
        if now.duration_since(*pressed_at) < REPEAT_INITIAL_DELAY {
            continue;
        }
        if now.duration_since(*last_repeat) < REPEAT_INTERVAL {
            continue;
        }
        let newer = best.is_none_or(|(_, at)| *pressed_at > at);
        if newer {
            best = Some((*usage, *pressed_at));
        }
    }
    best.map(|(usage, _)| usage)
}

/// True when an XI device name is one of our own virtual injector devices.
/// Mirrors the evdev backend's name filter: the receiver injects through
/// uinput, the X server attaches that device to the master pointer, and
/// without this filter capture re-reads its own injected input and forwards
/// it back — a phantom second driver.
fn is_own_device_name(name: &[u8]) -> bool {
    String::from_utf8_lossy(name)
        .to_ascii_lowercase()
        .contains("thekvm")
}

/// Backend receipt census for X11: what the server actually delivered
/// past the own-device filter (raw key/button/motion/wheel arrivals).
/// Read by the daemon into the journal: separates "the X server never
/// delivered" (all zero while the user pushes) from "delivered but not
/// routed". The Windows hook/RAW split has no meaning here, so motion
/// fills the move slot and raw slots stay zero.
static XI_KEY: AtomicU64 = AtomicU64::new(0);
static XI_BUTTON: AtomicU64 = AtomicU64::new(0);
static XI_MOTION: AtomicU64 = AtomicU64::new(0);
static XI_WHEEL: AtomicU64 = AtomicU64::new(0);
/// Raw arrivals from our own virtual injector devices while a local
/// drive grab is held (see translate): the peer is driving us, but an
/// active XI grab diverts every pointer event into our invisible grab
/// window. The topology child watches this counter and auto-yields the
/// outbound drive when it grows (see inbound_diverted_count).
static INBOUND_DIVERTED: AtomicU64 = AtomicU64::new(0);
/// Raw arrivals from our own virtual injector devices while local capture
/// is UNGRABBED: the peer is driving us through the receiver injector
/// (relative or absolute virtual pointer/keyboard) while this machine is
/// not driving out. Consumed only by `NativeReclaim` (see
/// `capture::inbound_echo_count`); never by the outbound auto-yield's
/// divert baseline.
static INBOUND_ECHO: AtomicU64 = AtomicU64::new(0);

pub(crate) fn census() -> (u64, u64, u64, u64) {
    (
        XI_KEY.load(Ordering::Relaxed),
        XI_BUTTON.load(Ordering::Relaxed),
        XI_MOTION.load(Ordering::Relaxed),
        XI_WHEEL.load(Ordering::Relaxed),
    )
}

/// Inbound-drive signal for the topology child: arrivals from our own
/// virtual injector while grabbed mean the peer is driving us right now.
/// The child snapshots this when a drive starts and yields (parks the
/// outbound drive, releases the grab) when it grows — otherwise the peer
/// cursor stays invisible and its clicks land in our grab window until
/// the local mouse physically returns home.
pub fn inbound_diverted_count() -> u64 {
    INBOUND_DIVERTED.load(Ordering::Relaxed)
}

/// Inbound peer-echo census for native-presence reclaim: own-injector raw
/// arrivals observed while local capture is ungrabbed. Separate from
/// [`inbound_diverted_count`] so the outbound auto-yield signal never moves
/// ungrabbed (the round-16 crossing-warp regression).
pub fn inbound_echo_count() -> u64 {
    INBOUND_ECHO.load(Ordering::Relaxed)
}

/// Resolve our own slave-device ids via XIQueryDevice (0 = all devices).
/// `None` means enumeration failed: the caller keeps its previous set, so
/// capture never degrades because one query hiccuped.
fn query_own_sources(connection: &RustConnection) -> Option<Vec<xinput::DeviceId>> {
    let reply = connection
        // 0 is XIAllDevices: enumerate every slave device on the server.
        .xinput_xi_query_device(0u16)
        .map_err(|error| format!("query XInput2 devices: {error}"))
        .and_then(|cookie| {
            cookie
                .reply()
                .map_err(|error| format!("read XInput2 devices: {error}"))
        });
    match reply {
        Ok(reply) => Some(
            reply
                .infos
                .iter()
                .filter(|info| is_own_device_name(&info.name))
                .map(|info| info.deviceid)
                .collect(),
        ),
        Err(error) => {
            tracing::debug!(%error, "XInput2 device enumeration unavailable; echo filter unchanged");
            None
        }
    }
}

/// One XI2 smooth-scroll valuator: which raw axis carries it, which
/// direction it scrolls, and how many 120ths one raw unit earns (120 /
/// increment — robust to detent-unit and pixel-distance conventions).
#[derive(Debug, Clone, Copy)]
struct ScrollAxis {
    axis: usize,
    horizontal: bool,
    units_120ths: f64,
}

/// Dominant axis owned by a locked XI scroll phase.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ScrollLock {
    X,
    Y,
}

/// Per-device scroll-phase verdict (the axis lock): two-finger gestures
/// wobble, and forwarding the wobble raw scrolls the peer diagonally.
/// Once one axis proves dominance the phase locks to it and the other
/// axis is dropped until the gesture pauses (300ms idle starts a fresh
/// verdict). Genuine diagonals never prove dominance and pass through.
struct ScrollPhase {
    gest_x: f64,
    gest_y: f64,
    lock: Option<ScrollLock>,
    last: std::time::Instant,
}

/// Resolve smooth-scroll valuators via XIQueryDevice (0 = all devices).
/// Devices without scroll classes simply contribute nothing; a failed
/// query keeps the previous map (same contract as query_own_sources).
fn query_scroll_axes(connection: &RustConnection) -> HashMap<xinput::DeviceId, Vec<ScrollAxis>> {
    let mut axes = HashMap::new();
    let Ok(reply) = connection
        .xinput_xi_query_device(0u16)
        .map_err(|error| format!("query XInput2 scroll classes: {error}"))
        .and_then(|cookie| {
            cookie
                .reply()
                .map_err(|error| format!("read XInput2 scroll classes: {error}"))
        })
    else {
        return axes;
    };
    for info in &reply.infos {
        let mut device_axes = Vec::new();
        for class in &info.classes {
            let xinput::DeviceClassData::Scroll(scroll) = &class.data else {
                continue;
            };
            let increment = f64::from(scroll.increment.integral)
                + f64::from(scroll.increment.frac) / FIXED_POINT_SCALE;
            // A zero increment would divide by zero below: fall back to
            // one-detent-per-unit (the common detent convention).
            let units_120ths = if increment > 0.0 {
                120.0 / increment
            } else {
                120.0
            };
            device_axes.push(ScrollAxis {
                axis: scroll.number as usize,
                horizontal: scroll.scroll_type == xinput::ScrollType::HORIZONTAL,
                units_120ths,
            });
        }
        if !device_axes.is_empty() {
            axes.insert(info.deviceid, device_axes);
        }
    }
    axes
}

/// Resolve which slave devices report ABSOLUTE axis-0 motion (see
/// motion_absolute): Xwayland pointers/tablets carry screen positions in
/// raw valuators, classic Xorg devices carry deltas. A failed query
/// returns empty (the caller merges non-destructively), so an X outage
/// can never flip live semantics mid-drive.
fn query_absolute_motion_sources(connection: &RustConnection) -> HashMap<xinput::DeviceId, bool> {
    let mut modes = HashMap::new();
    let Ok(reply) = connection
        .xinput_xi_query_device(0u16)
        .map_err(|error| format!("query XInput2 valuator modes: {error}"))
        .and_then(|cookie| {
            cookie
                .reply()
                .map_err(|error| format!("read XInput2 valuator modes: {error}"))
        })
    else {
        return modes;
    };
    for info in &reply.infos {
        for class in &info.classes {
            let xinput::DeviceClassData::Valuator(valuator) = &class.data else {
                continue;
            };
            // Axis 0 is the pointer x: its mode names the device's motion
            // semantics (absolute pointers report both axes absolute).
            if valuator.number == 0 {
                modes.insert(
                    info.deviceid,
                    valuator.mode == xinput::ValuatorMode::ABSOLUTE,
                );
            }
        }
    }
    modes
}

/// A single-axis jump past this is a warp/teleport (entry placement,
/// resolution change, device reset) — never a physical move. Absolute
/// reports arrive per-motion-tick; no hand covers thousands of px in
/// one tick. Re-anchor instead of flinging the peer.
const ABSOLUTE_TELEPORT_PX: f64 = 2048.0;

/// One absolute-pointer raw report as a relative step: the first
/// sighting anchors (None — no delta exists yet), later reports
/// difference. Warps re-anchor silently (see ABSOLUTE_TELEPORT_PX) and
/// non-finite input keeps the old anchor. Pure for tests; fractional
/// accumulation lives with the caller's banks.
fn absolute_delta(last: Option<(f64, f64)>, x: f64, y: f64) -> (Option<(f64, f64)>, (f64, f64)) {
    if !x.is_finite() || !y.is_finite() {
        return (None, last.unwrap_or((x, y)));
    }
    let anchor = (x, y);
    let Some((lx, ly)) = last else {
        return (None, anchor);
    };
    let dx = x - lx;
    let dy = y - ly;
    if dx.abs() > ABSOLUTE_TELEPORT_PX || dy.abs() > ABSOLUTE_TELEPORT_PX {
        return (None, anchor);
    }
    if dx == 0.0 && dy == 0.0 {
        return (None, anchor);
    }
    (Some((dx, dy)), anchor)
}

/// Whether one XInput2 raw event copy belongs to the physical slave device.
/// With an all-devices raw selection Xorg delivers a slave copy
/// (`deviceid == sourceid`) and, for presses/motions, a master copy
/// (`deviceid != sourceid`). Releases are only guaranteed on the slave copy,
/// so accepting both would double events and accepting only the master copy
/// loses releases and strands button state. Pure for tests.
fn accept_raw_slave_copy(deviceid: xinput::DeviceId, sourceid: xinput::DeviceId) -> bool {
    deviceid == sourceid
}

/// Query the X server for the primary (Left) pointer button state on the
/// local display. Used at handoff to guard StateSync against a stale held
/// button if a release was ever missed by the capture backend. Returns None
/// when no X display/XQueryPointer is available (Wayland, headless service),
/// in which case the caller keeps its captured state unchanged.
#[cfg(target_os = "linux")]
pub fn primary_button_down() -> Option<bool> {
    use x11rb::connection::Connection;
    use x11rb::protocol::xproto::{ConnectionExt as _, KeyButMask};
    let (connection, screen) = x11rb::connect(None).ok()?;
    let root = connection.setup().roots.get(screen)?.root;
    let reply = connection.query_pointer(root).ok()?.reply().ok()?;
    Some(reply.mask.contains(KeyButMask::BUTTON1))
}

/// Derive SmoothWheel 120ths from one raw motion's scroll valuators.
/// Pure apart from the bank/lock maps: fractional deltas accumulate across
/// events (slow scrolls survive), whole 120ths emit. Sign convention
/// (repo-wide canonical): SmoothWheel.y positive = up/away, x positive =
/// right. XI valuators report fingers down/right as positive deltas, so
/// vertical negates (button 5/down = -120, button 4/up = +120) while
/// horizontal stays right-positive (button 7/right = +120, button
/// 6/left = -120) — matching evdev REL_HWHEEL_HI_RES, Wayland, and the
/// Windows PTP/HWHEEL paths. Returns None when no scroll valuator on
/// this device moved a whole unit yet.
///
/// Both axes always forward: a dominant-axis lock that zeroes the wobble
/// axis killed horizontal scroll whenever a pan had any vertical finger
/// wobble (the same failure class fixed on Windows PTP). Gesture intent
/// is still tracked for phase segmentation, but neither axis is ever
/// gated, banked away, or discarded.
fn derive_scroll_wheel(
    sourceid: xinput::DeviceId,
    mask: &[u32],
    values: &[xinput::Fp3232],
    axes: &[ScrollAxis],
    banks: &mut HashMap<(xinput::DeviceId, usize), f64>,
    phases: &mut HashMap<xinput::DeviceId, ScrollPhase>,
) -> Option<InputEvent> {
    // Intent totals: the lock reads the gesture, never one frame.
    let mut intent_x = 0.0f64;
    let mut intent_y = 0.0f64;
    for axis in axes {
        let Some(delta) = axis_value(mask, values, axis.axis) else {
            continue;
        };
        if delta == 0.0 {
            continue;
        }
        let scaled = delta * axis.units_120ths;
        if axis.horizontal {
            intent_x += scaled;
        } else {
            intent_y += scaled;
        }
    }
    if intent_x == 0.0 && intent_y == 0.0 {
        return None;
    }
    // N.B. entry first, clock second: Instant is not Copy, so the
    // construction clock must not be the same binding the verdict
    // below moves around.
    phases.entry(sourceid).or_insert_with(|| ScrollPhase {
        gest_x: 0.0,
        gest_y: 0.0,
        lock: None,
        last: std::time::Instant::now(),
    });
    let now = std::time::Instant::now();
    let phase = phases.get_mut(&sourceid)?;
    if now.duration_since(phase.last).as_millis() > 300 {
        phase.gest_x = 0.0;
        phase.gest_y = 0.0;
        phase.lock = None;
    }
    phase.last = now;
    phase.gest_x += intent_x.abs();
    phase.gest_y += intent_y.abs();
    // Phase segmentation only (gest totals reset after a 300ms pause so a
    // resumed gesture re-proves intent). The verdict is recorded but NEVER
    // gates emission: both axes flow on every event.
    const LOCK_MIN_X_120THS: f64 = 60.0;
    const LOCK_MIN_Y_120THS: f64 = 120.0;
    const LOCK_RATIO: f64 = 2.0;
    if phase.lock.is_none() {
        if phase.gest_x >= LOCK_MIN_X_120THS && phase.gest_x >= phase.gest_y * LOCK_RATIO {
            phase.lock = Some(ScrollLock::X);
        } else if phase.gest_y >= LOCK_MIN_Y_120THS && phase.gest_y >= phase.gest_x * LOCK_RATIO {
            phase.lock = Some(ScrollLock::Y);
        }
    }
    let mut wheel_x = 0i32;
    let mut wheel_y = 0i32;
    for axis in axes {
        let Some(delta) = axis_value(mask, values, axis.axis) else {
            continue;
        };
        if delta == 0.0 {
            continue;
        }
        let bank = banks.entry((sourceid, axis.axis)).or_insert(0.0);
        let whole = take_integer(bank, delta * axis.units_120ths);
        if axis.horizontal {
            // Right-positive (see the sign convention above): a positive
            // XI horizontal delta is fingers moving right.
            wheel_x += whole;
        } else {
            wheel_y -= whole;
        }
    }
    (wheel_x != 0 || wheel_y != 0).then_some(InputEvent::SmoothWheel {
        x: wheel_x,
        y: wheel_y,
    })
}

/// Which hold suppresses local delivery while driving remotely.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
enum GrabKind {
    #[default]
    None,
    /// XI2 active grab of all master devices (precise raw-device
    /// semantics) — where the server accepts it.
    Xi,
    /// Core pointer+keyboard grabs, Deskflow X11 parity: proven live
    /// against servers that refuse XIGrabDevice wholesale while
    /// XGrabPointer succeeds. Raw XI event selection is unaffected by
    /// either hold, so capture keeps flowing either way.
    Core,
    /// Kernel EVIOCGRAB fallback used when another client (a lock
    /// screen / screensaver) already owns the X pointer+keyboard grab.
    /// XI2/Core grabs are refused in that state, which used to fail the
    /// crossing and tear down the link at the login/lock screen. The
    /// evdev backend owns capture and suppression while active.
    Evdev,
}

/// Recenter target when the grabbed-core cursor crowds an edge: the
/// screen center, or None when comfortably inside. Pure for tests.
/// Core MotionNotify deltas derive from successive POSITIONS, so once
/// the (hidden, still-roaming) local cursor parks at an edge, further
/// physical motion toward that edge reports identical coords — zero
/// deltas — and the driven cursor pins at a phantom border mid-roam
/// (the "cannot move beyond a certain line" stuck shape). Raw XI
/// motion never pins (true device deltas), which is why only the Core
/// hold needs this FPS-style cage.
fn recenter_point_if_near_edge(
    last: (i16, i16),
    dims: (u16, u16),
    margin: i16,
) -> Option<(i16, i16)> {
    let (width, height) = (dims.0 as i32, dims.1 as i32);
    let (x, y) = (i32::from(last.0), i32::from(last.1));
    let near = x < i32::from(margin)
        || y < i32::from(margin)
        || x > width.saturating_sub(i32::from(margin))
        || y > height.saturating_sub(i32::from(margin));
    near.then(|| {
        (
            (width / 2).clamp(0, i32::from(i16::MAX)) as i16,
            (height / 2).clamp(0, i32::from(i16::MAX)) as i16,
        )
    })
}

impl X11Capture {
    pub fn create() -> Result<Self, PlatformError> {
        let (connection, screen) = x11rb::connect(None)
            .map_err(|error| PlatformError::Capture(format!("connect to X11: {error}")))?;
        let root = connection
            .setup()
            .roots
            .get(screen)
            .ok_or_else(|| PlatformError::Capture("X11 screen does not exist".into()))?
            .root;

        connection
            .xinput_xi_query_version(2, 0)
            .map_err(|error| PlatformError::Capture(format!("query XInput2 version: {error}")))?
            .reply()
            .map_err(|error| PlatformError::Capture(format!("read XInput2 version: {error}")))?;

        let masks = [xinput::EventMask {
            deviceid: ALL_RAW_DEVICES,
            mask: vec![xinput::XIEventMask::from(raw_mask())],
        }];
        connection
            .xinput_xi_select_events(root, &masks)
            .map_err(|error| PlatformError::Capture(format!("select XInput2 raw events: {error}")))?
            .check()
            .map_err(|error| {
                PlatformError::Capture(format!("select XInput2 raw events: {error}"))
            })?;
        connection
            .flush()
            .map_err(|error| PlatformError::Capture(format!("flush XInput2 setup: {error}")))?;

        // XFixes cursor hide/show for drives (best-effort, probed once):
        // grabs redirect EVENTS but the visible cursor keeps roaming, so
        // without hiding every drive shows two live cursors. A server
        // without XFixes simply keeps the visible cursor (fail-open).
        let xfixes_cursor = connection
            .xfixes_query_version(5, 0)
            .map_err(|error| format!("query XFixes version: {error}"))
            .and_then(|cookie| {
                cookie
                    .reply()
                    .map_err(|error| format!("read XFixes version: {error}"))
            })
            .map(|_| true)
            .unwrap_or_else(|error| {
                tracing::debug!(%error, "XFixes unavailable; local cursor stays visible while driving");
                false
            });

        let ignored_sources = query_own_sources(&connection).unwrap_or_default();
        tracing::info!(
            ignored = ignored_sources.len(),
            "X11 capture armed; own injector devices excluded from capture"
        );
        let scroll_axes = query_scroll_axes(&connection);
        // Motion semantics per device (see motion_absolute): Xwayland
        // absolute pointers must difference, classic devices pass deltas.
        // Same best-effort contract as the scroll map above.
        let motion_absolute = query_absolute_motion_sources(&connection);
        tracing::info!(
            devices = scroll_axes.len(),
            axes = scroll_axes.values().map(Vec::len).sum::<usize>(),
            "X11 smooth-scroll valuators resolved (trackpads without button emulation scroll through these)"
        );
        let setup = connection.setup();
        let screen_info = setup
            .roots
            .get(screen)
            .ok_or_else(|| PlatformError::Capture("X11 screen does not exist".into()))?;
        // Copy out: the setup borrow must end before `connection`
        // moves into Self below.
        let screen_dims = (screen_info.width_in_pixels, screen_info.height_in_pixels);
        // Invisible grab window (see the field): input-only,
        // override-redirect, mapped but zero pixels on screen.
        let grab_window = connection
            .generate_id()
            .map_err(|error| PlatformError::Capture(format!("allocate grab window id: {error}")))?;
        connection
            .create_window(
                x11rb::COPY_DEPTH_FROM_PARENT,
                grab_window,
                root,
                -10,
                -10,
                1,
                1,
                0,
                xproto::WindowClass::INPUT_ONLY,
                x11rb::COPY_FROM_PARENT,
                &xproto::CreateWindowAux::new().override_redirect(1),
            )
            .map_err(|error| PlatformError::Capture(format!("create grab window: {error}")))?
            .check()
            .map_err(|error| PlatformError::Capture(format!("create grab window: {error}")))?;
        connection
            .map_window(grab_window)
            .map_err(|error| PlatformError::Capture(format!("map grab window: {error}")))?
            .check()
            .map_err(|error| PlatformError::Capture(format!("map grab window: {error}")))?;
        let mut capture = Self {
            connection,
            root,
            exclusive: false,
            grab_kind: GrabKind::None,
            grab_held: Vec::new(),
            motion_x: 0.0,
            motion_y: 0.0,
            grab_window,
            core_last: None,
            ignored_sources,
            seen_sources: HashSet::new(),
            last_source_refresh: std::time::Instant::now(),
            scroll_axes,
            motion_absolute,
            abs_pos: HashMap::new(),
            scroll_bank: HashMap::new(),
            scroll_phase: HashMap::new(),
            diverted_seen: 0,
            last_divert_warn: None,
            screen_dims,
            cage_quiet: 0,
            cage_target: None,
            xfixes_cursor,
            cursor_hidden: false,
            grab_cursor: 0,
            grab_retry_since: None,
            last_grab_warn: None,
            // Best-effort by construction (see MtPinchTap::open): an
            // empty tap only disables pinch, never capture startup.
            mt_pinch: crate::mt_pinch::MtPinchTap::open(),
            held_keys: HashMap::new(),
            pending_events: std::collections::VecDeque::new(),
            evdev_fallback: None,
        };
        let left_ptr = capture.ensure_left_ptr();
        if left_ptr != 0 {
            let _ = capture.connection.change_window_attributes(
                capture.grab_window,
                &xproto::ChangeWindowAttributesAux::new().cursor(left_ptr),
            );
            let _ = capture.connection.flush();
        }
        Ok(capture)
    }

    /// FPS-style recenter cage for the Core hold (see
    /// recenter_point_if_near_edge): when the hidden local cursor
    /// crowds an edge, warp it back to center, so position-derived
    /// deltas never pin at a phantom border. The warp's own MotionNotify
    /// (plus any in-flight pre-warp events) is swallowed by the quiet
    /// count below — anchoring to the warp point directly would turn
    /// those in-flight edge coords into a giant phantom fling. The
    /// cursor is XFixes-hidden while driving, so the teleport is
    /// invisible. Best-effort: a failed warp just retries next poll —
    /// capture never dies for the cage.
    fn maybe_recenter_cage(&mut self) {
        const CAGE_MARGIN_PX: i16 = 64;
        let Some(last) = self.core_last else {
            return;
        };
        let Some(point) = recenter_point_if_near_edge(last, self.screen_dims, CAGE_MARGIN_PX)
        else {
            return;
        };
        let warped = self
            .connection
            .warp_pointer(x11rb::NONE, self.root, 0, 0, 0, 0, point.0, point.1)
            .map_err(|error| format!("cage warp send: {error}"))
            .and_then(|cookie| {
                cookie
                    .check()
                    .map_err(|error| format!("cage warp check: {error}"))
            })
            .and_then(|()| {
                self.connection
                    .flush()
                    .map_err(|error| format!("cage warp flush: {error}"))
            });
        match warped {
            Ok(()) => {
                // Do NOT re-anchor here (see above): swallow the next
                // few arrivals (warp echo + in-flight pre-warp edge
                // positions) while the anchor keeps tracking, then
                // resume jump-free either way.
                self.cage_quiet = 3;
                self.cage_target = Some(point);
                tracing::debug!(from = ?last, to = ?point, "core capture cage recentered the hidden cursor");
            }
            Err(error) => {
                tracing::debug!(%error, "core capture cage warp failed; retrying next poll");
            }
        }
    }

    /// XC_left_ptr from the cursor font. Failure leaves 0, and the core
    /// grab then keeps today's "don't change the cursor" behavior — which
    /// inherits a watch/hourglass from whatever was busy at engage. Loud
    /// on failure (warn, once per backend): a silent 0 is exactly how the
    /// hourglass survives "fixed" grabs with nothing in the journal.
    fn ensure_left_ptr(&mut self) -> u32 {
        if self.grab_cursor != 0 {
            return self.grab_cursor;
        }
        const XC_LEFT_PTR: u16 = 68;
        let Ok(cursor) = self.connection.generate_id() else {
            tracing::warn!("grab cursor id unavailable; core grab keeps the busy cursor shape");
            return 0;
        };
        let Ok(font) = self.connection.generate_id() else {
            tracing::warn!(
                "grab cursor font id unavailable; core grab keeps the busy cursor shape"
            );
            return 0;
        };
        // `open_font` fails with a connection error; `check` fails with a
        // reply error. Keep those apart so the fallback stays "no cursor".
        let opened = match self.connection.open_font(font, b"cursor") {
            Ok(cookie) => cookie.check().is_ok(),
            Err(_) => false,
        };
        if !opened {
            tracing::warn!("X cursor font unavailable; core grab keeps the busy cursor shape");
            return 0;
        }
        let created = match self.connection.create_glyph_cursor(
            cursor,
            font,
            font,
            XC_LEFT_PTR,
            XC_LEFT_PTR + 1,
            0,
            0,
            0,
            0xffff,
            0xffff,
            0xffff,
        ) {
            Ok(cookie) => cookie.check().is_ok(),
            Err(_) => false,
        };
        if let Ok(cookie) = self.connection.close_font(font) {
            let _ = cookie.check();
        }
        if !created {
            tracing::warn!(
                "left-pointer cursor creation failed; core grab keeps the busy cursor shape"
            );
            return 0;
        }
        self.grab_cursor = cursor;
        cursor
    }

    /// Hide the local pointer for the drive (see the engage path).
    /// Strictly paired with show_cursor via cursor_hidden: at most one
    /// outstanding hide per backend, so counts can never leak upward.
    fn hide_cursor(&mut self) {
        if self.cursor_hidden || !self.xfixes_cursor {
            return;
        }
        let hidden = self
            .connection
            .xfixes_hide_cursor(self.root)
            .map_err(|error| format!("send XFixes hide cursor: {error}"))
            .and_then(|cookie| {
                cookie
                    .check()
                    .map_err(|error| format!("hide X cursor: {error}"))
            })
            .map(|()| true)
            .unwrap_or_else(|error| {
                tracing::warn!(%error, "local cursor stays visible while driving");
                false
            });
        self.cursor_hidden = hidden;
    }

    /// Restore the local pointer after the drive (see the release path).
    /// A failed show keeps the flag so the next release re-tries; every
    /// path (including Drop) funnels here.
    fn show_cursor(&mut self) {
        if !self.cursor_hidden {
            return;
        }
        if self
            .connection
            .xfixes_show_cursor(self.root)
            .map_err(|error| format!("send XFixes show cursor: {error}"))
            .and_then(|cookie| {
                cookie
                    .check()
                    .map_err(|error| format!("show X cursor: {error}"))
            })
            .is_err()
        {
            tracing::warn!("local cursor restore failed; will retry on next release");
            return;
        }
        self.cursor_hidden = false;
    }

    fn track_press(&mut self, usage: u16) {
        let now = std::time::Instant::now();
        // An observed re-press refreshes the repeat stamp (see held_keys):
        // servers that already repeat keep synthesis quiet, silent servers
        // let synthesis fire. First press seeds both stamps.
        self.held_keys
            .entry(usage)
            .and_modify(|(_, last)| *last = now)
            .or_insert((now, now));
    }

    fn track_release(&mut self, usage: u16) {
        self.held_keys.remove(&usage);
    }

    fn track_key_event(&mut self, event: Option<InputEvent>) -> Option<InputEvent> {
        if let Some(InputEvent::Key(key)) = event {
            if key.pressed {
                self.track_press(key.usage);
            } else {
                self.track_release(key.usage);
            }
            return Some(InputEvent::Key(key));
        }
        event
    }

    /// Synthesized typematic repeat due now, if any (see held_keys). Advances
    /// the stamp so the next repeat paces at REPEAT_INTERVAL. Returns the
    /// InputEvent to emit, or None when nothing is due.
    fn take_due_repeat(&mut self, now: std::time::Instant) -> Option<InputEvent> {
        let usage = due_repeat(&self.held_keys, now)?;
        if let Some((_, last)) = self.held_keys.get_mut(&usage) {
            *last = now;
        }
        Some(InputEvent::Key(KeyEvent {
            usage,
            pressed: true,
            // Synthetic hold repeat by construction (see due_repeat):
            // tagged so the wire tells live holds from stranded ones.
            repeat: true,
        }))
    }

    /// Own-injector echo filter with query-on-miss. Slave-device ids churn
    /// per receiver session while the periodic refresh runs every few
    /// seconds; without this, freshly injected input is re-captured and
    /// forwarded back for the whole window — read on the peer as dual
    /// scroll (our own echo is injected locally and scrolls local apps:
    /// the echo tag only stops capture, never delivery) plus a drive
    /// fight. Pure steady-state cost is two set lookups per event; one X
    /// round trip per device birth. Order matters: the refreshed own-set
    /// is checked first, so a reused id that changed owners is still
    /// caught by the refresh (a physical id reused by a dead own device
    /// can drop at most until the next refresh — rare and self-healing).
    fn is_own_source(&mut self, sourceid: xinput::DeviceId) -> bool {
        if self.ignored_sources.contains(&sourceid) {
            return true;
        }
        if self.seen_sources.contains(&sourceid) {
            return false;
        }
        // Never-seen id (device birth or first event): re-resolve once. On a
        // failed query keep the previous set but do NOT pin the id as seen —
        // otherwise a query that ran before the injector's uinput slave
        // existed would mark the id "physical" forever and re-capture our own
        // echo (dual scroll from the other side). Leaving it unseen retries
        // on the next event, and the periodic refresh below catches it too.
        if let Some(fresh) = query_own_sources(&self.connection) {
            self.ignored_sources = fresh;
            let refreshed_axes = query_scroll_axes(&self.connection);
            if !refreshed_axes.is_empty() {
                self.scroll_axes = refreshed_axes;
            }
            self.last_source_refresh = std::time::Instant::now();
            if self.seen_sources.len() > 512 {
                self.seen_sources.clear();
            }
            self.seen_sources.insert(sourceid);
        }
        self.ignored_sources.contains(&sourceid)
    }

    /// Periodic own-device re-resolve (see [`OWN_SOURCE_REFRESH`]): the name
    /// lookup must be re-run while driving because the receiver injector's
    /// uinput slaves are born after this backend and per session. Without it
    /// a numeric slave id first seen as physical would be treated as physical
    /// forever, so our own injected scroll would be re-captured and sent back
    /// (the dual-scroll-from-the-other-side loop). Best effort: a failed query
    /// keeps the previous set and the next tick retries.
    fn refresh_own_sources(&mut self) {
        self.last_source_refresh = std::time::Instant::now();
        if let Some(fresh) = query_own_sources(&self.connection) {
            self.ignored_sources = fresh;
        }
        let refreshed_axes = query_scroll_axes(&self.connection);
        if !refreshed_axes.is_empty() {
            self.scroll_axes = refreshed_axes;
        }
    }

    /// Pointer-motion derivation for one XI raw report: relative deltas
    /// banked sub-pixel; absolute sources (Xwayland pointers, tablets)
    /// differenced against their last reported position. Returns None
    /// under a Core grab (the core stream owns motion there, so nothing
    /// double-counts) and for zero steps.
    fn raw_motion_event(
        &mut self,
        event: &x11rb::protocol::xinput::RawMotionEvent,
    ) -> Option<InputEvent> {
        if self.grab_kind == GrabKind::Core {
            return None;
        }
        XI_MOTION.fetch_add(1, Ordering::Relaxed);
        // Never-seen motion source: resolve its semantics once
        // (a failed query keeps the Relative default — today's
        // behavior — and the next new device retries). Merged,
        // never flipped: a device's mode cannot change at
        // runtime, so a live entry is never overwritten.
        if !self.motion_absolute.contains_key(&event.sourceid) {
            for (id, absolute) in query_absolute_motion_sources(&self.connection) {
                self.motion_absolute.entry(id).or_insert(absolute);
            }
            if self.motion_absolute.len() > 512 {
                self.motion_absolute.clear();
                self.abs_pos.clear();
            }
            if self
                .motion_absolute
                .get(&event.sourceid)
                .copied()
                .unwrap_or(false)
            {
                static FIRST_ABSOLUTE: std::sync::Once = std::sync::Once::new();
                FIRST_ABSOLUTE.call_once(|| {
                    tracing::info!(
                        source = event.sourceid,
                        "x11 absolute-motion source detected; raw positions difference into crossing deltas"
                    );
                });
            }
        }
        let absolute = self
            .motion_absolute
            .get(&event.sourceid)
            .copied()
            .unwrap_or(false);
        let raw_dx = axis_value(&event.valuator_mask, &event.axisvalues_raw, 0);
        let raw_dy = axis_value(&event.valuator_mask, &event.axisvalues_raw, 1);
        // Xwayland absolute pointers (see motion_absolute): raw
        // axes 0/1 carry screen POSITIONS. Differencing
        // consecutive reports yields the same relative steps
        // classic servers deliver directly; feeding positions in
        // as deltas would integrate screen coords as giant
        // flings, and ignoring them drops every move.
        let (dx, dy) = if absolute {
            match (raw_dx, raw_dy) {
                (Some(x), Some(y)) => {
                    let last = self.abs_pos.get(&event.sourceid).copied();
                    let (delta, anchor) = absolute_delta(last, x, y);
                    self.abs_pos.insert(event.sourceid, anchor);
                    match delta {
                        Some((fdx, fdy)) => (
                            take_integer(&mut self.motion_x, fdx),
                            take_integer(&mut self.motion_y, fdy),
                        ),
                        None => (0, 0),
                    }
                }
                _ => (0, 0),
            }
        } else {
            (
                raw_dx
                    .map(|value| take_integer(&mut self.motion_x, value))
                    .unwrap_or(0),
                raw_dy
                    .map(|value| take_integer(&mut self.motion_y, value))
                    .unwrap_or(0),
            )
        };
        if dx == 0 && dy == 0 {
            // Counted, but quiet when the axes are present: a
            // stationary absolute report or sub-pixel banking is
            // normal tracking, not lost motion. Axes ABSENT is the
            // wedge (device speaks valuators we never read) and
            // stays loud, rate-limited, until motion flows again.
            if raw_dx.is_none() && raw_dy.is_none() {
                static ZERO_TOTAL: AtomicU64 = AtomicU64::new(0);
                static ZERO_LAST_LOG: std::sync::OnceLock<
                    std::sync::Mutex<Option<std::time::Instant>>,
                > = std::sync::OnceLock::new();
                let total = ZERO_TOTAL.fetch_add(1, Ordering::Relaxed) + 1;
                let slot = ZERO_LAST_LOG.get_or_init(|| std::sync::Mutex::new(None));
                if let Ok(mut at) = slot.lock() {
                    let now = std::time::Instant::now();
                    if at.is_none_or(|when| {
                        now.duration_since(when) >= std::time::Duration::from_secs(60)
                    }) {
                        *at = Some(now);
                        tracing::info!(
                            total,
                            source = event.sourceid,
                            absolute,
                            mask_words = event.valuator_mask.len(),
                            "x11 raw motion carries no usable axes; edge pushes cannot cross while this is all the server delivers"
                        );
                    }
                }
            }
            return None;
        }
        if crate::trace::input_trace_enabled() {
            tracing::info!(source = event.sourceid, absolute, mask = ?event.valuator_mask, raw_dx, raw_dy, dx, dy, grab = ?self.grab_kind, "input trace: x11 raw motion");
        }
        Some(InputEvent::MouseMove { dx, dy })
    }

    fn translate(&mut self, event: x11rb::protocol::Event) -> Option<InputEvent> {
        // Raw events from an XIAllDevices selection arrive twice for
        // presses/motion: the slave copy (deviceid == sourceid) and a master
        // copy (deviceid != sourceid). Releases/tap-to-click releases are
        // only delivered on the slave copy on Xorg, so dropping the master
        // duplicate both prevents double delivery and guarantees every
        // press has its release. See accept_raw_slave_copy.
        let raw_ids = match &event {
            x11rb::protocol::Event::XinputRawKeyPress(e) => Some((e.deviceid, e.sourceid)),
            x11rb::protocol::Event::XinputRawKeyRelease(e) => Some((e.deviceid, e.sourceid)),
            x11rb::protocol::Event::XinputRawButtonPress(e) => Some((e.deviceid, e.sourceid)),
            x11rb::protocol::Event::XinputRawButtonRelease(e) => Some((e.deviceid, e.sourceid)),
            x11rb::protocol::Event::XinputRawMotion(e) => Some((e.deviceid, e.sourceid)),
            _ => None,
        };
        if let Some((deviceid, sourceid)) = raw_ids {
            if !accept_raw_slave_copy(deviceid, sourceid) {
                if crate::trace::input_trace_enabled() {
                    tracing::info!(deviceid, sourceid, "input trace: x11 raw master duplicate dropped");
                }
                return None;
            }
        }
        // Periodic own-device re-resolve (see OWN_SOURCE_REFRESH): the
        // injector's uinput slaves are born after this backend, so the name
        // set must be refreshed while driving or our own injected scroll
        // would be re-captured and sent back (dual scroll from our side).
        if self.last_source_refresh.elapsed() >= OWN_SOURCE_REFRESH {
            self.refresh_own_sources();
        }
        // Inbound-drive visibility while grabbed (see INBOUND_DIVERTED):
        // our own virtual injector devices keep emitting raw events into
        // a grabbed server; they land in the grab window instead of
        // moving the local cursor, which reads as "the peer drives but
        // nothing moves here". Count them so the journal names the
        // shape; the existing arms below still drop them as own-echo.
        // Query-on-miss (see is_own_source): fresh own devices count
        // from their first event, so the auto-yield works inside the
        // refresh window too.
        // Count own-injector arrivals in two separate buckets (see
        // capture::OwnEventCensus):
        //  * grabbed: the original divert semantics (outbound auto-yield
        //    signal). Counting ungrabbed arrivals here made the homecoming
        //    warp and our own injector startup frames look like "the peer
        //    is driving us" and bounced control home right after a crossing
        //    (round-16 regression);
        //  * ungrabbed: peer echo for NativeReclaim. The receiver injects
        //    through our own virtual devices while local capture is
        //    passive; without this the UI-present desktop could never tell
        //    that the peer is actively driving us and local human input
        //    could not reclaim control.
        // Query-on-miss (see is_own_source) resolves fresh own devices
        // first, so echo counts from the injector's first event.
        if let Some(source) = raw_source_id(&event) {
            if self.is_own_source(source) {
                match crate::capture::own_event_census(self.grab_kind != GrabKind::None) {
                    crate::capture::OwnEventCensus::Diverted => {
                        INBOUND_DIVERTED.fetch_add(1, Ordering::Relaxed);
                    }
                    crate::capture::OwnEventCensus::Echo => {
                        INBOUND_ECHO.fetch_add(1, Ordering::Relaxed);
                    }
                }
            }
        }
        match event {
            x11rb::protocol::Event::XinputRawKeyPress(event) => {
                // Core-grabbed: this server stops XI raw delivery under
                // our own core grab, and the grabbed core stream below is
                // the live tap — reading both would double-deliver where
                // a server provides both.
                if self.grab_kind == GrabKind::Core {
                    return None;
                }
                if self.is_own_source(event.sourceid) {
                    return None;
                }
                XI_KEY.fetch_add(1, Ordering::Relaxed);
                let decoded = key_event(event.detail, true);
                if crate::trace::input_trace_enabled() {
                    tracing::info!(source = event.sourceid, detail = event.detail, pressed = true, grab = ?self.grab_kind, mapped = ?decoded, "input trace: x11 raw key press");
                }
                self.track_key_event(decoded)
            }
            x11rb::protocol::Event::XinputRawKeyRelease(event) => {
                if self.grab_kind == GrabKind::Core {
                    return None;
                }
                if self.is_own_source(event.sourceid) {
                    return None;
                }
                XI_KEY.fetch_add(1, Ordering::Relaxed);
                let decoded = key_event(event.detail, false);
                if crate::trace::input_trace_enabled() {
                    tracing::info!(source = event.sourceid, detail = event.detail, pressed = false, grab = ?self.grab_kind, mapped = ?decoded, "input trace: x11 raw key release");
                }
                self.track_key_event(decoded)
            }
            x11rb::protocol::Event::XinputRawButtonPress(event) => {
                if self.grab_kind == GrabKind::Core {
                    if crate::trace::input_trace_enabled() {
                        tracing::info!(source = event.sourceid, detail = event.detail, pressed = true, grab = ?self.grab_kind, "input trace: x11 raw button dropped (core grab owns stream)");
                    }
                    return None;
                }
                if self.is_own_source(event.sourceid) {
                    if crate::trace::input_trace_enabled() {
                        tracing::info!(source = event.sourceid, detail = event.detail, pressed = true, grab = ?self.grab_kind, "input trace: x11 raw button dropped (own source)");
                    }
                    return None;
                }
                let out = count_button_event(button_event(event.detail, true));
                if crate::trace::input_trace_enabled() {
                    tracing::info!(source = event.sourceid, detail = event.detail, pressed = true, grab = ?self.grab_kind, mapped = ?out, "input trace: x11 raw button press");
                }
                out
            }
            x11rb::protocol::Event::XinputRawButtonRelease(event) => {
                if self.grab_kind == GrabKind::Core {
                    if crate::trace::input_trace_enabled() {
                        tracing::info!(source = event.sourceid, detail = event.detail, pressed = false, grab = ?self.grab_kind, "input trace: x11 raw button dropped (core grab owns stream)");
                    }
                    return None;
                }
                if self.is_own_source(event.sourceid) {
                    if crate::trace::input_trace_enabled() {
                        tracing::info!(source = event.sourceid, detail = event.detail, pressed = false, grab = ?self.grab_kind, "input trace: x11 raw button dropped (own source)");
                    }
                    return None;
                }
                let out = count_button_event(button_event(event.detail, false));
                if crate::trace::input_trace_enabled() {
                    tracing::info!(source = event.sourceid, detail = event.detail, pressed = false, grab = ?self.grab_kind, mapped = ?out, "input trace: x11 raw button release");
                }
                out
            }
            x11rb::protocol::Event::XinputRawMotion(event) => {
                if self.is_own_source(event.sourceid) {
                    return None;
                }
                // Smooth-scroll valuators run BEFORE the Core-grab
                // early-out below: servers that deliver raw events
                // under a core grab keep smooth resolution while
                // driving (the core stream alone would quantize every
                // glide to whole detent button clicks). Pointer motion
                // still stops at the Core check — the core stream owns
                // it there, so nothing double-counts.
                // Smooth-scroll valuators FIRST: a scroll gesture carries
                // no pointer motion, and motion derivation below yields
                // nothing for it — but when BOTH move in one report, the
                // wheel returns first and the pointer step queues in
                // pending_events instead of being discarded with the
                // report (scroll-while-moving drift). Disjoint field
                // borrows: the axes map reads while only the bank writes.
                let wheel = match self.scroll_axes.get(&event.sourceid) {
                    Some(axes) => derive_scroll_wheel(
                        event.sourceid,
                        &event.valuator_mask,
                        &event.axisvalues_raw,
                        axes,
                        &mut self.scroll_bank,
                        &mut self.scroll_phase,
                    ),
                    None => None,
                };
                if wheel.is_some() {
                    if crate::trace::input_trace_enabled() {
                        tracing::info!(source = event.sourceid, wheel = ?wheel, "input trace: x11 smooth-scroll derived");
                    }
                    static FIRST_SMOOTH: std::sync::Once = std::sync::Once::new();
                    FIRST_SMOOTH.call_once(|| {
                        tracing::info!(
                            source = event.sourceid,
                            "x11 smooth-scroll valuator derived into wheel events"
                        );
                    });
                    if self.pending_events.len() < 8 {
                        if let Some(motion) = self.raw_motion_event(&event) {
                            self.pending_events.push_back(motion);
                        }
                    }
                    return count_button_event(wheel);
                }
                self.raw_motion_event(&event)
            }
            // Grabbed-core stream (see GrabKind::Core): live ONLY while
            // core-grabbed. Core events carry no source id, so no
            // own-device filter applies — while driving, the receiver
            // injector is idle on this machine, so everything grabbed is
            // physical user input by construction.
            x11rb::protocol::Event::MotionNotify(event) => {
                if self.grab_kind != GrabKind::Core {
                    return None;
                }
                XI_MOTION.fetch_add(1, Ordering::Relaxed);
                // Cage-warp echo swallow (see maybe_recenter_cage):
                // anchor to the warp's own arrival (and any in-flight
                // pre-warp positions), emit nothing, for a few events.
                // Without this the anchor reset turns edge coords into
                // a phantom fling; the count (not a radius) bounds the
                // loss even if the user flings straight out of the warp.
                if self.cage_quiet > 0 {
                    self.core_last = Some((event.root_x, event.root_y));
                    // Settled early-out: an arrival near the warp target
                    // means the echo (and any pre-warp in-flight events
                    // ahead of it) has been consumed and the anchor is
                    // now the warped position — genuine motion from here
                    // derives correctly, so stop burning the remaining
                    // quiet count on real user movement at the edge.
                    let settled = self.cage_target.is_some_and(|(tx, ty)| {
                        (event.root_x - tx).abs() <= 32 && (event.root_y - ty).abs() <= 32
                    });
                    if settled {
                        self.cage_quiet = 0;
                        self.cage_target = None;
                    } else {
                        self.cage_quiet -= 1;
                        if self.cage_quiet == 0 {
                            self.cage_target = None;
                        }
                    }
                    return None;
                }
                let anchor = self.core_last.replace((event.root_x, event.root_y));
                let (last_x, last_y) = anchor?;
                let (dx, dy) = core_motion_step((last_x, last_y), (event.root_x, event.root_y));
                let dx = take_integer(&mut self.motion_x, dx as f64);
                let dy = take_integer(&mut self.motion_y, dy as f64);
                (dx != 0 || dy != 0).then_some(InputEvent::MouseMove { dx, dy })
            }
            x11rb::protocol::Event::ButtonPress(event) => {
                if self.grab_kind != GrabKind::Core {
                    if crate::trace::input_trace_enabled() {
                        tracing::info!(detail = event.detail, pressed = true, grab = ?self.grab_kind, "input trace: x11 core button ignored (not core-grabbed)");
                    }
                    return None;
                }
                let out = count_button_event(button_event(u32::from(event.detail), true));
                if crate::trace::input_trace_enabled() {
                    tracing::info!(detail = event.detail, pressed = true, grab = ?self.grab_kind, mapped = ?out, "input trace: x11 core button press");
                }
                out
            }
            x11rb::protocol::Event::ButtonRelease(event) => {
                if self.grab_kind != GrabKind::Core {
                    if crate::trace::input_trace_enabled() {
                        tracing::info!(detail = event.detail, pressed = false, grab = ?self.grab_kind, "input trace: x11 core button ignored (not core-grabbed)");
                    }
                    return None;
                }
                let out = count_button_event(button_event(u32::from(event.detail), false));
                if crate::trace::input_trace_enabled() {
                    tracing::info!(detail = event.detail, pressed = false, grab = ?self.grab_kind, mapped = ?out, "input trace: x11 core button release");
                }
                out
            }
            x11rb::protocol::Event::KeyPress(event) => {
                if self.grab_kind != GrabKind::Core {
                    return None;
                }
                XI_KEY.fetch_add(1, Ordering::Relaxed);
                let decoded = key_event(u32::from(event.detail), true);
                self.track_key_event(decoded)
            }
            x11rb::protocol::Event::KeyRelease(event) => {
                if self.grab_kind != GrabKind::Core {
                    return None;
                }
                XI_KEY.fetch_add(1, Ordering::Relaxed);
                let decoded = key_event(u32::from(event.detail), false);
                self.track_key_event(decoded)
            }
            _ => None,
        }
    }
}

impl CaptureBackend for X11Capture {
    fn next_event(
        &mut self,
        stop: &AtomicBool,
        exclusive: &AtomicBool,
        release: &AtomicBool,
    ) -> Result<InputEvent, PlatformError> {
        let mut pollfds = Vec::with_capacity(8);
        loop {
            if stop.load(Ordering::Acquire) {
                return Err(PlatformError::Capture("capture stopped".into()));
            }
            if self.grab_kind == GrabKind::Evdev {
                if stop.load(Ordering::Acquire) {
                    return Err(PlatformError::Capture("capture stopped".into()));
                }
                if release.swap(false, Ordering::AcqRel)
                    || !exclusive.load(Ordering::Acquire)
                {
                    self.release()?;
                    continue;
                }
                if let Some(fallback) = self.evdev_fallback.as_mut() {
                    let grab = AtomicBool::new(true);
                    let no_release = AtomicBool::new(false);
                    return fallback.next_event(stop, &grab, &no_release);
                }
                self.grab_kind = GrabKind::None;
                self.exclusive = false;
            }
            if let Some(gesture) = self.mt_pinch.take_pending() {
                return Ok(gesture);
            }
            if let Some(event) = self.pending_events.pop_front() {
                return Ok(event);
            }
            // Typematic hold-repeat (see held_keys): X servers that emit a
            // single press per hold would otherwise starve Windows receivers
            // (one char per Backspace hold). Servers that already repeat
            // refresh the stamp on each observed re-press, so this stays
            // quiet for them and never doubles.
            if let Some(repeat) = self.take_due_repeat(std::time::Instant::now()) {
                XI_KEY.fetch_add(1, Ordering::Relaxed);
                return Ok(repeat);
            }
            if release.swap(false, Ordering::AcqRel) {
                self.release()?;
            }
            let desired_exclusive = exclusive.load(Ordering::Acquire);
            if desired_exclusive != self.exclusive {
                let should_try = !desired_exclusive
                    || self
                        .grab_retry_since
                        .is_none_or(|last| last.elapsed() >= Duration::from_millis(250));
                if should_try {
                    match self.set_exclusive(desired_exclusive) {
                        Ok(()) => {
                            self.grab_retry_since = None;
                        }
                        Err(error) => {
                            if !desired_exclusive {
                                return Err(error);
                            }
                            let now = std::time::Instant::now();
                            self.grab_retry_since = Some(now);
                            let due = self
                                .last_grab_warn
                                .map(|when| {
                                    now.duration_since(when) > std::time::Duration::from_secs(5)
                                })
                                .unwrap_or(true);
                            if due {
                                self.last_grab_warn = Some(now);
                                tracing::warn!(%error, "drive grab refused; capturing ungrabbed and retrying");
                            }
                        }
                    }
                }
            } else {
                self.grab_retry_since = None;
            }
            // The cage runs while core-grabbed (see maybe_recenter_cage):
            // cheap integer compares mid-screen, one warp per edge visit.
            if self.grab_kind == GrabKind::Core {
                self.maybe_recenter_cage();
            }
            // Inbound-drive diversion report (see INBOUND_DIVERTED): new
            // arrivals only, at most one journal line per window, so a
            // simultaneous remote drive is diagnosable, not silent.
            let diverted = INBOUND_DIVERTED.load(Ordering::Relaxed);
            if diverted > self.diverted_seen {
                self.diverted_seen = diverted;
                let due = self
                    .last_divert_warn
                    .map(|when| when.elapsed() > std::time::Duration::from_secs(30))
                    .unwrap_or(true);
                if due {
                    self.last_divert_warn = Some(std::time::Instant::now());
                    tracing::warn!(
                        diverted,
                        "inbound remote input is being diverted by our local drive grab; auto-yielding our drive so the peer cursor can move here"
                    );
                }
            }
            while let Some(event) = self
                .connection
                .poll_for_event()
                .map_err(|error| PlatformError::Capture(format!("poll XInput2 events: {error}")))?
            {
                if let Some(event) = self.translate(event) {
                    return Ok(event);
                }
            }

            // Sleep in kernel `poll()` across the X11 socket, the transition
            // wake eventfd, and any multitouch tap fds: 0% CPU when idle and
            // 0ms wake latency when input or `set_exclusive` arrives.
            pollfds.clear();
            pollfds.push(libc::pollfd {
                fd: self.connection.stream().as_raw_fd(),
                events: libc::POLLIN,
                revents: 0,
            });
            let wake_index = if let Some(wfd) = crate::capture::capture_wake_fd() {
                let idx = pollfds.len();
                pollfds.push(libc::pollfd {
                    fd: wfd,
                    events: libc::POLLIN,
                    revents: 0,
                });
                Some(idx)
            } else {
                None
            };
            let mt_base = pollfds.len();
            self.mt_pinch.append_pollfds(&mut pollfds);

            let timeout_ms = if !self.held_keys.is_empty() { 16 } else { 100 };
            let rc = unsafe { libc::poll(pollfds.as_mut_ptr(), pollfds.len() as _, timeout_ms) };
            if rc > 0 {
                if let Some(idx) = wake_index {
                    if pollfds[idx].revents & libc::POLLIN != 0 {
                        crate::capture::drain_capture_wake();
                    }
                }
                if pollfds.len() > mt_base {
                    if let Some(gesture) = self.mt_pinch.poll_ready(&pollfds[mt_base..]) {
                        return Ok(gesture);
                    }
                }
            }
        }
    }

    fn set_exclusive(&mut self, exclusive: bool) -> Result<(), PlatformError> {
        if exclusive == self.exclusive {
            return Ok(());
        }
        if exclusive {
            let cursor = self.ensure_left_ptr();
            match xi_grab_sweep(&self.connection, self.grab_window, cursor) {
                Ok(held) => {
                    self.grab_held = held;
                    self.grab_kind = GrabKind::Xi;
                }
                Err(xi_error) => {
                    tracing::info!(%xi_error, "XIGrabDevice refused; falling back to core pointer+keyboard grab");
                    self.grab_kind = GrabKind::None;
                    let mut attempts = 0;
                    let mut core_error_last = None;
                    loop {
                        match core_grab(&self.connection, self.grab_window, cursor) {
                            Ok(()) => {
                                self.grab_kind = GrabKind::Core;
                                break;
                            }
                            Err(core_error) => {
                                attempts += 1;
                                core_error_last = Some(core_error);
                                if attempts >= 2 {
                                    break;
                                }
                                std::thread::sleep(std::time::Duration::from_millis(15));
                            }
                        }
                    }
                    if self.grab_kind == GrabKind::None {
                        // Another client owns the X grab (typical at a
                        // lock screen / screensaver). X11 grabs are
                        // refused; fall back to kernel EVIOCGRAB via
                        // the evdev backend so capture, suppression and
                        // forwarding keep working while locked.
                        let fallback = crate::evdev_capture::EvdevCapture::create()
                            .and_then(|mut capture| {
                                capture.set_exclusive(true)?;
                                Ok(capture)
                            });
                        match fallback {
                            Ok(capture) => {
                                self.evdev_fallback = Some(capture);
                                self.grab_kind = GrabKind::Evdev;
                                tracing::info!(
                                    "X11 grab refused (another client holds it, e.g. lock screen); using evdev EVIOCGRAB fallback"
                                );
                            }
                            Err(evdev_error) => {
                                tracing::warn!(
                                    %evdev_error,
                                    "evdev fallback also unavailable after X grab refusal"
                                );
                                if let Some(error) = core_error_last {
                                    return Err(error);
                                }
                                return Err(PlatformError::Capture(
                                    "input suppression grab refused".into(),
                                ));
                            }
                        }
                    }
                }
            }
            // Fresh anchor for grabbed-core relative steps (see
            // translate): without this the first step after engage
            // teleports from a stale position.
            self.core_last = None;
            self.cage_quiet = 0;
            self.cage_target = None;
            // The grab suppresses local DELIVERY, not the visible
            // cursor: hide it so the drive shows exactly one pointer
            // (on the peer). Best-effort — a failed hide warns and the
            // drive proceeds with dual cursors rather than no drive.
            self.hide_cursor();
            tracing::info!(grab = ?self.grab_kind, "X11 local suppression engaged");
        } else {
            // Kind-matched release: ungrab ONLY the hold we actually own.
            // The old code attempted BOTH paths unconditionally, but on
            // servers that refuse XIGrabDevice outright (BadValue on every
            // XI grab call, live-proven on Mint Xorg) the XI ungrab fails
            // too — poisoning an otherwise successful core release into a
            // reported failure, which threw capture into rebuild churn with
            // suppression bookkeeping stuck (the freeze-with-visible-cursor
            // shape). Ungrabbing a non-held XI selector is a server-side
            // no-op, so the sweep below is safe by construction; the core
            // hold still releases only when actually held.
            let previous = self.grab_kind;
            self.grab_kind = GrabKind::None;
            // Release exactly what the sweep holds (see grab_held):
            // Mint's Xorg fails XIUngrabDevice for never-held abstract
            // selectors, and the old full-sweep release turned that
            // harmless refusal into a failed release plus a backend
            // rebuild (a blind window) on every drive end. An empty
            // held set with an Xi kind cannot happen through engage;
            // sweep then, exactly like before, so a hold is never
            // stranded by an empty record.
            let held = std::mem::take(&mut self.grab_held);
            let released = match previous {
                GrabKind::Xi if !held.is_empty() => xi_ungrab_selectors(&self.connection, &held),
                GrabKind::Xi => xi_ungrab_selectors(&self.connection, &XI_UNGRAB_SWEEP),
                GrabKind::Core => core_ungrab(&self.connection),
                GrabKind::Evdev => {
                    if let Some(mut fallback) = self.evdev_fallback.take() {
                        let _ = fallback.set_exclusive(false);
                    }
                    Ok(())
                }
                GrabKind::None => Ok(()),
            };
            released?;
            // Release the drive cursor hide (paired with the engage
            // above): runs on every release path, including Drop via
            // release(), so no path strands an invisible cursor. A
            // failed show keeps the flag set so the next release (or
            // Drop) retries instead of leaking the hide.
            self.show_cursor();
            // INFO, not debug: engage/release pairing is the whole
            // stuck-suppression (click-dead freeze) diagnosis — an
            // engage without a matching release in the journal names
            // the leaked hold instead of another mystery.
            tracing::info!(previous = ?previous, "X11 local suppression released");
        }
        self.connection.flush().map_err(|error| {
            PlatformError::Capture(format!("flush XInput2 grab state: {error}"))
        })?;
        self.exclusive = exclusive;
        if exclusive {
            // The peer provisions its injector around handoff time, so a
            // device born seconds ago may not be excluded yet: re-learn
            // own devices NOW instead of inside the 5s window, or the
            // first injected motion is re-captured as a phantom drive.
            self.last_source_refresh = std::time::Instant::now();
            if let Some(refreshed) = query_own_sources(&self.connection) {
                self.ignored_sources = refreshed;
            }
        }
        Ok(())
    }

    fn release(&mut self) -> Result<(), PlatformError> {
        if self.exclusive {
            self.set_exclusive(false)?;
        }
        Ok(())
    }
}

impl Drop for X11Capture {
    fn drop(&mut self) {
        let _ = self.set_exclusive(false);
        if self.grab_cursor != 0 {
            let _ = self
                .connection
                .free_cursor(self.grab_cursor)
                .map(|cookie| cookie.check());
            self.grab_cursor = 0;
        }
    }
}

fn key_event(detail: u32, pressed: bool) -> Option<InputEvent> {
    let keycode = u8::try_from(detail).ok()?;
    let evdev_code = keycode.checked_sub(8)?;
    crate::evdev_capture::hid_from_evdev(u16::from(evdev_code)).map(|usage| {
        InputEvent::Key(KeyEvent {
            usage,
            pressed,
            // Raw X11 carries no repeat flag; record() tags
            // presses-while-held as repeats.
            repeat: false,
        })
    })
}

fn raw_mask() -> u32 {
    u32::from(xinput::XIEventMask::RAW_KEY_PRESS)
        | u32::from(xinput::XIEventMask::RAW_KEY_RELEASE)
        | u32::from(xinput::XIEventMask::RAW_BUTTON_PRESS)
        | u32::from(xinput::XIEventMask::RAW_BUTTON_RELEASE)
        | u32::from(xinput::XIEventMask::RAW_MOTION)
}

/// XI2 device selectors tried in order (see xi_grab): XIAllDevices
/// first (the whole tree in one hold), then XIAllMasterDevices (the
/// historical selector), then each concrete master (some servers
/// refuse the abstract selectors while accepting real device ids).
/// Ungrabbing a non-held selector is a server-side no-op, so release
/// sweeps all four unconditionally instead of tracking which armed.
const XI_GRAB_SINGLETONS: [u16; 2] = [0, 1];
const XI_GRAB_MASTER_PAIR: [u16; 2] = [2, 3];
const XI_UNGRAB_SWEEP: [u16; 4] = [0, 1, 2, 3];

/// Master pointer/keyboard device ids from one XIQueryDevice reply,
/// sorted + deduped. Pure for tests: the sweep must grab the REAL
/// masters (ids are server-assigned, not invariably 2/3).
fn master_device_ids(infos: &[xinput::XIDeviceInfo]) -> Vec<u16> {
    let mut ids: Vec<u16> = infos
        .iter()
        .filter(|info| {
            info.type_ == xinput::DeviceType::MASTER_POINTER
                || info.type_ == xinput::DeviceType::MASTER_KEYBOARD
        })
        .map(|info| info.deviceid)
        .collect();
    ids.sort_unstable();
    ids.dedup();
    ids
}

/// Enumerate the server's master devices (XIQueryDevice on XIAllDevices).
/// Empty on any failure — callers fall back to the historical [2, 3].
fn query_master_devices(connection: &RustConnection) -> Vec<u16> {
    let reply = connection
        .xinput_xi_query_device(0u16)
        .map_err(|error| format!("query XInput2 masters: {error}"))
        .and_then(|cookie| {
            cookie
                .reply()
                .map_err(|error| format!("read XInput2 masters: {error}"))
        });
    match reply {
        Ok(reply) => master_device_ids(&reply.infos),
        Err(error) => {
            tracing::debug!(%error, "XInput2 master enumeration unavailable; using fallback ids");
            Vec::new()
        }
    }
}

/// All-or-none grab of one selector set under one mask variant: a
/// partial hold (pointer grabbed, keyboard refused) leaks local keys
/// while driving, so any refusal unwinds the whole set before the
/// caller advances to the next strategy.
fn try_grab_set(
    connection: &RustConnection,
    grab_window: xproto::Window,
    cursor: u32,
    selectors: &[u16],
    cooked_only: bool,
) -> Result<Vec<u16>, String> {
    for deviceid in selectors {
        if let Err(error) = xi_grab(connection, grab_window, *deviceid, cursor, cooked_only) {
            let _ = xi_ungrab_selectors(connection, selectors);
            return Err(format!("{selectors:?} cooked_only={cooked_only}: {error}"));
        }
    }
    Ok(selectors.to_vec())
}

/// XI2 active grab of all master devices (raw-device semantics). Free
/// function so the capture trait keeps only the backend interface.
/// The grab targets OUR OWN invisible window, never root: a
/// root-windowed grab is refused outright on strict servers, and raw
/// XI delivery (including smooth-scroll valuators) keeps flowing
/// under an XI hold, which a core hold kills. Core stays the fallback
/// for servers that refuse XI grabs outright.
///
/// The mask pairs RAW classes (our capture feed — raw events bypass
/// grabs by XI2 design, so they keep flowing to our root selection)
/// with the COOKED pointer/key classes: an active grab redirects
/// matching cooked events to the grab window (which selects nothing, so
/// they die there) instead of delivering them to local apps. A raw-only
/// mask would capture fine but leak every local click/scroll while
/// driving — the scroll-applies-locally class. Servers that refuse the
/// wider mask fall back to the core grab, which blocks everything
/// anyway, so widening can only help, never hurt.
fn xi_grab(
    connection: &RustConnection,
    grab_window: xproto::Window,
    deviceid: u16,
    cursor: u32,
    cooked_only: bool,
) -> Result<(), PlatformError> {
    // Cooked-only retry: strict servers reject RAW classes inside an
    // active-grab mask (BadValue) while accepting the same grab with
    // cooked classes alone. Raw events keep flowing to our root-window
    // selection either way (raw delivery bypasses grabs by XI2 design),
    // so a cooked-only hold still captures everything AND suppresses
    // local delivery — strictly better than the core-grab fallback,
    // which kills raw delivery (and smooth valuators) entirely.
    let cooked = u32::from(xinput::XIEventMask::BUTTON_PRESS)
        | u32::from(xinput::XIEventMask::BUTTON_RELEASE)
        | u32::from(xinput::XIEventMask::MOTION)
        | u32::from(xinput::XIEventMask::KEY_PRESS)
        | u32::from(xinput::XIEventMask::KEY_RELEASE);
    let mask = [if cooked_only {
        cooked
    } else {
        raw_mask() | cooked
    }];
    let status = connection
        .xinput_xi_grab_device(
            grab_window,
            0u32,
            cursor,
            deviceid,
            xproto::GrabMode::ASYNC,
            xproto::GrabMode::ASYNC,
            xinput::GrabOwner::NO_OWNER,
            &mask,
        )
        .map_err(|error| PlatformError::Capture(format!("grab XInput2 devices: {error}")))?
        .reply()
        .map_err(|error| PlatformError::Capture(format!("read XInput2 grab status: {error}")))?
        .status;
    if status != xproto::GrabStatus::SUCCESS {
        return Err(PlatformError::Capture(format!(
            "XInput2 device grab was rejected ({status:?})"
        )));
    }
    Ok(())
}

/// Try every XI device selector in order, returning the held selectors
/// on the first armed hold. A partial concrete-master pair (pointer
/// grabbed, keyboard refused or vice versa) is unwound before the next
/// attempt: a half hold would leak local keys while driving. Errors
/// join into one message so the journal names every refused
/// selector, not just the last.
fn xi_grab_sweep(
    connection: &RustConnection,
    grab_window: xproto::Window,
    cursor: u32,
) -> Result<Vec<u16>, PlatformError> {
    let mut refusals = Vec::new();
    // Real master ids from the server (never assume 2/3); the hardcoded
    // pair stays as the enumeration-failure fallback.
    let masters = query_master_devices(connection);
    let master_set: Vec<u16> = if masters.is_empty() {
        XI_GRAB_MASTER_PAIR.to_vec()
    } else {
        masters
    };
    // Strategy ladder: abstract selectors, then concrete masters —
    // each first with the full RAW+cooked mask, then cooked-only for
    // servers that refuse RAW classes inside an active grab mask.
    for cooked_only in [false, true] {
        for deviceid in XI_GRAB_SINGLETONS {
            match xi_grab(connection, grab_window, deviceid, cursor, cooked_only) {
                Ok(()) => return Ok(vec![deviceid]),
                Err(error) => {
                    tracing::debug!(deviceid, cooked_only, %error, "XI grab selector refused");
                    refusals.push(format!("{deviceid} cooked_only={cooked_only}: {error}"));
                }
            }
        }
        match try_grab_set(connection, grab_window, cursor, &master_set, cooked_only) {
            Ok(held) => return Ok(held),
            Err(error) => {
                tracing::debug!(%error, "XI concrete-master grab refused");
                refusals.push(error);
            }
        }
    }
    // Unwind anything a partial attempt may have armed (best-effort,
    // sweep includes both enumerated and historical ids).
    let mut sweep: Vec<u16> = XI_UNGRAB_SWEEP.to_vec();
    for id in &master_set {
        if !sweep.contains(id) {
            sweep.push(*id);
        }
    }
    let _ = xi_ungrab_selectors(connection, &sweep);
    Err(PlatformError::Capture(format!(
        "XInput2 device grab was rejected ({})",
        refusals.join("; ")
    )))
}
/// Release exactly the XI selectors a sweep holds (see grab_held):
/// best-effort per selector, errors collected into one message so a
/// half-released hold can never strand suppression silently. Callers
/// pass only held selectors — never the full sweep — because servers
/// like Mint's Xorg refuse XIUngrabDevice for never-held selectors
/// and that refusal must not fail the release of the held ones.
fn xi_ungrab_selectors(connection: &RustConnection, held: &[u16]) -> Result<(), PlatformError> {
    let mut failures = Vec::new();
    for deviceid in held {
        let deviceid = *deviceid;
        if let Err(error) = connection
            .xinput_xi_ungrab_device(0u32, deviceid)
            .map_err(|error| format!("XInput2 ungrab send: {error:?}"))
            .and_then(|cookie| {
                cookie
                    .check()
                    .map_err(|error| format!("XInput2 ungrab check: {error:?}"))
            })
        {
            failures.push(format!("{deviceid}: {error}"));
        }
    }
    if failures.is_empty() {
        Ok(())
    } else {
        Err(PlatformError::Capture(format!(
            "release XI grab (held selectors): {}",
            failures.join("; ")
        )))
    }
}

/// Deskflow-parity core grabs (pointer + keyboard), Async/Async with no
/// event owner: local apps receive nothing while held. The grab targets
/// our own invisible window (not root) so the grabbed core stream has a
/// reader: this server stops XI raw delivery under our own core grab,
/// which made XI-only capture go deaf the instant a drive opened (every
/// freeze-with-visible-cursor). The XI raw selection underneath is left
/// in place; translate() reads exactly one source per grab kind, so no
/// server can double-deliver.
fn core_grab(
    connection: &RustConnection,
    grab_window: xproto::Window,
    cursor: u32,
) -> Result<(), PlatformError> {
    let pointer = connection
        .grab_pointer(
            false,
            grab_window,
            xproto::EventMask::BUTTON_PRESS
                | xproto::EventMask::BUTTON_RELEASE
                | xproto::EventMask::POINTER_MOTION,
            xproto::GrabMode::ASYNC,
            xproto::GrabMode::ASYNC,
            0u32,
            cursor,
            0u32,
        )
        .map_err(|error| PlatformError::Capture(format!("grab core pointer: {error}")))?
        .reply()
        .map_err(|error| PlatformError::Capture(format!("read core pointer grab status: {error}")))?
        .status;
    if pointer != xproto::GrabStatus::SUCCESS {
        return Err(PlatformError::Capture(format!(
            "core pointer grab was rejected ({pointer:?})"
        )));
    }
    let keyboard = connection
        .grab_keyboard(
            false,
            grab_window,
            0u32,
            xproto::GrabMode::ASYNC,
            xproto::GrabMode::ASYNC,
        )
        .map_err(|error| PlatformError::Capture(format!("grab core keyboard: {error}")))?
        .reply()
        .map_err(|error| {
            PlatformError::Capture(format!("read core keyboard grab status: {error}"))
        })?
        .status;
    if keyboard != xproto::GrabStatus::SUCCESS {
        let _ = connection.ungrab_pointer(0u32).map(|cookie| cookie.check());
        return Err(PlatformError::Capture(format!(
            "core keyboard grab was rejected ({keyboard:?})"
        )));
    }
    Ok(())
}

/// Release a core hold (pointer first, then keyboard).
fn core_ungrab(connection: &RustConnection) -> Result<(), PlatformError> {
    connection
        .ungrab_pointer(0u32)
        .map_err(|error| PlatformError::Capture(format!("ungrab core pointer: {error}")))?
        .check()
        .map_err(|error| PlatformError::Capture(format!("ungrab core pointer: {error}")))?;
    connection
        .ungrab_keyboard(0u32)
        .map_err(|error| PlatformError::Capture(format!("ungrab core keyboard: {error}")))?
        .check()
        .map_err(|error| PlatformError::Capture(format!("ungrab core keyboard: {error}")))?;
    Ok(())
}

fn button_event(detail: u32, pressed: bool) -> Option<InputEvent> {
    match detail {
        1 => Some(InputEvent::MouseButton {
            button: MouseButton::Left,
            pressed,
        }),
        2 => Some(InputEvent::MouseButton {
            button: MouseButton::Middle,
            pressed,
        }),
        3 => Some(InputEvent::MouseButton {
            button: MouseButton::Right,
            pressed,
        }),
        // X11 reports scroll as detent button clicks: one click is one
        // detent is 120 smooth units, so old peers get their exact detent
        // back through the sender-side downgrade.
        4..=7 if pressed => Some(InputEvent::SmoothWheel {
            // X11: 4=up, 5=down, 6=left, 7=right. Canonical wire signs:
            // y positive = up, x positive = right.
            x: match detail {
                6 => -120,
                7 => 120,
                _ => 0,
            },
            y: match detail {
                4 => 120,
                5 => -120,
                _ => 0,
            },
        }),
        8 => Some(InputEvent::MouseButton {
            button: MouseButton::Back,
            pressed,
        }),
        9 => Some(InputEvent::MouseButton {
            button: MouseButton::Forward,
            pressed,
        }),
        _ => None,
    }
}

/// Census wrapper for translated button arrivals: wheel clicks (4-7)
/// count as wheel, everything else as buttons. Pure counter, no logic.
fn count_button_event(event: Option<InputEvent>) -> Option<InputEvent> {
    match event {
        Some(InputEvent::SmoothWheel { .. }) => {
            XI_WHEEL.fetch_add(1, Ordering::Relaxed);
        }
        Some(_) => {
            XI_BUTTON.fetch_add(1, Ordering::Relaxed);
        }
        None => {}
    }
    event
}

fn axis_value(mask: &[u32], values: &[xinput::Fp3232], axis: usize) -> Option<f64> {
    let word = axis / 32;
    let bit = axis % 32;
    let mask_word = *mask.get(word)?;
    if mask_word & (1 << bit) == 0 {
        return None;
    }
    let index = mask
        .iter()
        .take(word)
        .map(|value| value.count_ones() as usize)
        .sum::<usize>()
        + (mask_word & ((1 << bit) - 1)).count_ones() as usize;
    let value = values.get(index)?;
    Some(value.integral as f64 + f64::from(value.frac) / FIXED_POINT_SCALE)
}

/// Source slave id of XI2 raw events (the only stream carrying one);
/// core/grabbed events have none. Used to spot our own injector's
/// traffic while grabbed (see translate).
fn raw_source_id(event: &x11rb::protocol::Event) -> Option<xinput::DeviceId> {
    match event {
        x11rb::protocol::Event::XinputRawKeyPress(event) => Some(event.sourceid),
        x11rb::protocol::Event::XinputRawKeyRelease(event) => Some(event.sourceid),
        x11rb::protocol::Event::XinputRawButtonPress(event) => Some(event.sourceid),
        x11rb::protocol::Event::XinputRawButtonRelease(event) => Some(event.sourceid),
        x11rb::protocol::Event::XinputRawMotion(event) => Some(event.sourceid),
        _ => None,
    }
}

/// Relative step between two grabbed-core pointer positions (root
/// coords, y down). Pure: pins the sign convention the drive router
/// depends on (right/down positive, matching XI raw deltas).
fn core_motion_step(last: (i16, i16), current: (i16, i16)) -> (i32, i32) {
    (
        i32::from(current.0) - i32::from(last.0),
        i32::from(current.1) - i32::from(last.1),
    )
}

fn take_integer(remainder: &mut f64, value: f64) -> i32 {
    if !value.is_finite() {
        return 0;
    }
    let total = (*remainder + value).clamp(-(i32::MAX as f64), i32::MAX as f64);
    let whole = total.trunc();
    *remainder = total - whole;
    whole as i32
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn absolute_reports_difference_into_relative_steps() {
        // First sighting anchors without emitting: no delta exists yet.
        let (delta, anchor) = absolute_delta(None, 4063.0, 990.0);
        assert_eq!(delta, None);
        assert_eq!(anchor, (4063.0, 990.0));
        // A held push differences into router-sized steps.
        let (delta, anchor) = absolute_delta(Some(anchor), 4073.0, 990.0);
        assert_eq!(delta, Some((10.0, 0.0)));
        assert_eq!(anchor, (4073.0, 990.0));
        // Fractional positions survive (the caller banks them).
        let (delta, anchor) = absolute_delta(Some(anchor), 4073.5, 990.25);
        assert_eq!(delta, Some((0.5, 0.25)));
        assert_eq!(anchor, (4073.5, 990.25));
        // A stationary report is silence, not motion.
        let (delta, anchor) = absolute_delta(Some(anchor), 4073.5, 990.25);
        assert_eq!(delta, None);
        assert_eq!(anchor, (4073.5, 990.25));
    }

    #[test]
    fn absolute_warps_reanchor_instead_of_flinging() {
        // Entry placement / resolution change: thousands of px in one
        // report re-anchors, emitting nothing.
        let (delta, anchor) = absolute_delta(Some((100.0, 100.0)), 4000.0, 100.0);
        assert_eq!(delta, None);
        assert_eq!(anchor, (4000.0, 100.0));
        // Motion resumes from the new anchor immediately.
        let (delta, _) = absolute_delta(Some(anchor), 4010.0, 100.0);
        assert_eq!(delta, Some((10.0, 0.0)));
        // Non-finite input keeps the old anchor.
        let (delta, anchor) = absolute_delta(Some((50.0, 50.0)), f64::NAN, 50.0);
        assert_eq!(delta, None);
        assert_eq!(anchor, (50.0, 50.0));
    }

    #[test]
    fn raw_all_devices_accepts_only_slave_copy() {
        // XIAllDevices (0), never XIAllMasterDevices (1): masters drop the
        // releases and strand Left across handoffs.
        assert_eq!(super::ALL_RAW_DEVICES, 0);
        // Xorg emits a slave copy (deviceid == sourceid) plus a master copy
        // (deviceid != sourceid); releases only reliably arrive on the slave.
        assert!(super::accept_raw_slave_copy(28, 28));
        assert!(!super::accept_raw_slave_copy(2, 28));
        assert!(super::accept_raw_slave_copy(4, 4));
        assert!(!super::accept_raw_slave_copy(2, 4));
        // A full press/release pair from the physical slave survives the
        // filter exactly once per edge; master duplicates are discarded.
        let events = [(28, 28), (2, 28), (28, 28), (2, 28)];
        let kept: Vec<_> = events
            .into_iter()
            .filter(|&(deviceid, sourceid)| super::accept_raw_slave_copy(deviceid, sourceid))
            .collect();
        assert_eq!(kept, vec![(28, 28), (28, 28)]);
    }

    #[test]
    fn maps_x11_buttons_and_wheels() {
        assert_eq!(
            button_event(1, true),
            Some(InputEvent::MouseButton {
                button: MouseButton::Left,
                pressed: true,
            })
        );
        assert_eq!(
            button_event(4, true),
            Some(InputEvent::SmoothWheel { x: 0, y: 120 })
        );
        assert_eq!(button_event(4, false), None);
        assert_eq!(
            button_event(9, false),
            Some(InputEvent::MouseButton {
                button: MouseButton::Forward,
                pressed: false,
            })
        );
    }

    #[test]
    fn smooth_valuator_deltas_derive_signed_wheels() {
        // Trackpads without button emulation scroll purely through XI2
        // scroll valuators: +1 vertical unit is one detent DOWN
        // (button-5 parity, -120), horizontal mirrors on x. Sign and
        // banking pin here so an inversion or a dropped slow scroll
        // fails the gate instead of shipping silently unscrolled.
        use super::{derive_scroll_wheel, ScrollAxis};
        use std::collections::HashMap;
        let vertical = vec![ScrollAxis {
            axis: 2,
            horizontal: false,
            units_120ths: 120.0,
        }];
        let mut banks = HashMap::new();
        let mut phases = HashMap::new();
        let mask = [0b100u32];
        let one = xinput::Fp3232 {
            integral: 1,
            frac: 0,
        };
        assert_eq!(
            derive_scroll_wheel(13, &mask, &[one], &vertical, &mut banks, &mut phases),
            Some(InputEvent::SmoothWheel { x: 0, y: -120 })
        );
        // Sub-detent fractions bank across events (1/256-unit ticks =
        // 0.46875 120ths each: silent, silent, then -1 on the third).
        let tick = xinput::Fp3232 {
            integral: 0,
            frac: 16_777_216,
        };
        let mut banks = HashMap::new();
        let mut phases = HashMap::new();
        assert_eq!(
            derive_scroll_wheel(13, &mask, &[tick], &vertical, &mut banks, &mut phases),
            None
        );
        assert_eq!(
            derive_scroll_wheel(13, &mask, &[tick], &vertical, &mut banks, &mut phases),
            None
        );
        assert_eq!(
            derive_scroll_wheel(13, &mask, &[tick], &vertical, &mut banks, &mut phases),
            Some(InputEvent::SmoothWheel { x: 0, y: -1 })
        );
        // Horizontal valuators drive x right-positive (canonical wire
        // sign; evdev/Wayland/Windows all agree).
        let horizontal = vec![ScrollAxis {
            axis: 3,
            horizontal: true,
            units_120ths: 120.0,
        }];
        let mut banks = HashMap::new();
        let mut phases = HashMap::new();
        let hmask = [0b1000u32];
        assert_eq!(
            derive_scroll_wheel(13, &hmask, &[one], &horizontal, &mut banks, &mut phases),
            Some(InputEvent::SmoothWheel { x: 120, y: 0 })
        );
        // Axes the device never advertised contribute nothing.
        assert_eq!(
            derive_scroll_wheel(13, &hmask, &[one], &vertical, &mut banks, &mut phases),
            None
        );
    }

    #[test]
    fn horizontal_scroll_keeps_both_axes_through_vertical_wobble() {
        // Both axes always forward: a horizontal pan with vertical
        // wobble must emit x AND the wobble, never zero the x (or the
        // y) axis for the rest of the gesture.
        use super::{derive_scroll_wheel, ScrollAxis};
        use std::collections::HashMap;
        // XInput valuators 2 and 3 deliver X then Y in ascending axis
        // order, so axis 2 IS the horizontal one here. The fixture used
        // to declare them the other way round (2 vertical, 3
        // horizontal) while feeding [x_one, y_wobble] and expecting an
        // x-dominant result, which cannot hold: the values landed on the
        // opposite axes and the assertion compared y against x. It only
        // ever ran on Linux, and CI never reached it because the fmt
        // gate failed first.
        let axes = vec![
            ScrollAxis {
                axis: 2,
                horizontal: true,
                units_120ths: 120.0,
            },
            ScrollAxis {
                axis: 3,
                horizontal: false,
                units_120ths: 120.0,
            },
        ];
        let mut banks = HashMap::new();
        let mut phases = HashMap::new();
        // Valuator bits 2 and 3 set: values arrive in ascending axis
        // order (x first, then y).
        let mask = [0b1100u32];
        let x_one = xinput::Fp3232 {
            integral: 1,
            frac: 0,
        };
        // 0.25 units vertical wobble per event (30 120ths, exactly
        // representable so the banking pins deterministically).
        let y_wobble = xinput::Fp3232 {
            integral: 0,
            frac: 1_073_741_824,
        };
        // Every frame forwards both axes: x one detent (120), y the
        // 0.25-unit wobble (30).
        for _ in 0..4 {
            assert_eq!(
                derive_scroll_wheel(
                    13,
                    &mask,
                    &[x_one, y_wobble],
                    &axes,
                    &mut banks,
                    &mut phases
                ),
                Some(InputEvent::SmoothWheel { x: 120, y: -30 })
            );
        }
        // A true 1:1 diagonal on another device forwards both at once.
        let mut banks = HashMap::new();
        let mut phases = HashMap::new();
        for _ in 0..5 {
            assert_eq!(
                derive_scroll_wheel(14, &mask, &[x_one, x_one], &axes, &mut banks, &mut phases),
                Some(InputEvent::SmoothWheel { x: 120, y: -120 })
            );
        }
    }

    #[test]
    fn half_detent_horizontal_forwards_both_axes() {
        // A half-detent horizontal intent (60 120ths) plus 0.25-unit
        // wobble forwards both axes immediately — no lock, no gating.
        use super::{derive_scroll_wheel, ScrollAxis};
        use std::collections::HashMap;
        let axes = vec![
            ScrollAxis {
                axis: 2,
                horizontal: true,
                units_120ths: 120.0,
            },
            ScrollAxis {
                axis: 3,
                horizontal: false,
                units_120ths: 120.0,
            },
        ];
        let mask = [0b1100u32];
        let x_half = xinput::Fp3232 {
            integral: 0,
            frac: 2_147_483_648,
        };
        let y_wobble = xinput::Fp3232 {
            integral: 0,
            frac: 1_073_741_824,
        };
        let mut banks = HashMap::new();
        let mut phases = HashMap::new();
        for _ in 0..3 {
            assert_eq!(
                derive_scroll_wheel(
                    13,
                    &mask,
                    &[x_half, y_wobble],
                    &axes,
                    &mut banks,
                    &mut phases
                ),
                Some(InputEvent::SmoothWheel { x: 60, y: -30 })
            );
        }
    }

    #[test]
    fn button_scroll_signs_match_the_canonical_wire_convention() {
        use super::button_event;
        // X11 detent buttons: 4=up, 5=down, 6=left, 7=right. Wire:
        // y positive = up, x positive = right (evdev/Wayland/PTP agree).
        assert_eq!(
            button_event(4, true),
            Some(InputEvent::SmoothWheel { x: 0, y: 120 })
        );
        assert_eq!(
            button_event(5, true),
            Some(InputEvent::SmoothWheel { x: 0, y: -120 })
        );
        assert_eq!(
            button_event(6, true),
            Some(InputEvent::SmoothWheel { x: -120, y: 0 })
        );
        assert_eq!(
            button_event(7, true),
            Some(InputEvent::SmoothWheel { x: 120, y: 0 })
        );
        // Releases of scroll buttons never emit wheel travel.
        assert_eq!(button_event(4, false), None);
        assert_eq!(button_event(7, false), None);
    }

    #[test]
    fn master_device_ids_pick_real_masters_not_assumed_2_and_3() {
        use super::master_device_ids;
        use x11rb::protocol::xinput::{DeviceType, XIDeviceInfo};
        let info = |deviceid, type_| XIDeviceInfo {
            deviceid,
            type_,
            attachment: 0,
            enabled: true,
            name: Vec::new(),
            classes: Vec::new(),
        };
        // Masters at unusual ids (multi-seat / reordered servers) are
        // found; slaves and floating devices are ignored; dupes collapse.
        let infos = vec![
            info(9, DeviceType::MASTER_KEYBOARD),
            info(4, DeviceType::SLAVE_POINTER),
            info(12, DeviceType::MASTER_POINTER),
            info(9, DeviceType::MASTER_KEYBOARD),
            info(7, DeviceType::FLOATING_SLAVE),
        ];
        assert_eq!(master_device_ids(&infos), vec![9, 12]);
        assert!(master_device_ids(&[]).is_empty());
    }

    #[test]
    fn cage_recenter_fires_only_near_edges() {
        // 1536x864 with a 64px margin: corners and edge crowds recenter
        // to the middle; comfortable interior never warps (a mid-screen
        // warp would read as a cursor jump).
        use super::recenter_point_if_near_edge;
        let dims = (1536u16, 864u16);
        assert_eq!(
            recenter_point_if_near_edge((1535, 400), dims, 64),
            Some((768, 432))
        );
        assert_eq!(
            recenter_point_if_near_edge((10, 10), dims, 64),
            Some((768, 432))
        );
        assert_eq!(
            recenter_point_if_near_edge((800, 860), dims, 64),
            Some((768, 432))
        );
        assert_eq!(recenter_point_if_near_edge((800, 400), dims, 64), None);
        assert_eq!(recenter_point_if_near_edge((64, 64), dims, 64), None);
        // Degenerate dims never divide: still centers (0,0).
        assert_eq!(
            recenter_point_if_near_edge((5, 5), (0, 0), 64),
            Some((0, 0))
        );
    }

    #[test]
    fn maps_standard_x11_keycode_to_physical_hid_usage() {
        assert_eq!(
            key_event(38, true),
            Some(InputEvent::Key(KeyEvent {
                usage: 0x04,
                pressed: true,
                repeat: false,
            }))
        );
        assert_eq!(key_event(7, true), None);
    }

    #[test]
    fn grabbed_core_steps_match_xi_raw_signs() {
        // Right/down positive (screen coords, y down), like XI raw deltas.
        assert_eq!(core_motion_step((100, 100), (112, 96)), (12, -4));
        assert_eq!(core_motion_step((100, 100), (100, 100)), (0, 0));
        assert_eq!(core_motion_step((0, 0), (-5, 300)), (-5, 300));
    }

    #[test]
    fn hold_repeat_fires_only_for_settled_non_modifiers() {
        use std::time::{Duration, Instant};
        let now = Instant::now();
        let old_press = now - Duration::from_millis(600);
        let recent_press = now - Duration::from_millis(100);
        // Settled Backspace (0x2a) repeats; fresh press does not (initial delay).
        let mut held = HashMap::new();
        held.insert(0x2au16, (old_press, old_press));
        assert_eq!(due_repeat(&held, now), Some(0x2a));
        held.insert(0x04u16, (recent_press, recent_press));
        // Most recent press wins when several are due — but the fresh one
        // is still inside its initial delay, so Backspace still wins.
        assert_eq!(due_repeat(&held, now), Some(0x2a));
        // Recently repeated: interval not elapsed, silent.
        held.insert(0x2au16, (old_press, now));
        assert_eq!(due_repeat(&held, now), None);
        // Modifiers never repeat, even when settled.
        let mut mods = HashMap::new();
        mods.insert(0xe0u16, (old_press, old_press));
        assert_eq!(due_repeat(&mods, now), None);
        assert!(is_modifier_usage(0xe0));
        assert!(!is_modifier_usage(0x2a));
    }

    #[test]
    fn own_injector_devices_match_case_insensitively() {
        assert!(is_own_device_name(b"TheKVM Virtual Mouse"));
        assert!(is_own_device_name(b"TheKVM Virtual Keyboard"));
        assert!(is_own_device_name(b"thekvm virtual mouse"));
        assert!(!is_own_device_name(b"Logitech USB Receiver"));
        assert!(!is_own_device_name(b"AT Translated Set 2 keyboard"));
        assert!(!is_own_device_name(b""));
    }

    #[test]
    fn finds_axis_values_in_xi2_bitmask_order() {
        let mask = [0b101u32];
        let values = [
            xinput::Fp3232 {
                integral: 3,
                frac: 0,
            },
            xinput::Fp3232 {
                integral: -1,
                frac: 2_147_483_648,
            },
        ];
        assert_eq!(axis_value(&mask, &values, 0), Some(3.0));
        assert_eq!(axis_value(&mask, &values, 2), Some(-0.5));
        assert_eq!(axis_value(&mask, &values, 1), None);
    }
}
