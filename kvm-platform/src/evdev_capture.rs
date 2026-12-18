//! Linux evdev capture backend.
//!
//! The backend deliberately captures physical devices only. TheKVM's own
//! uinput devices are ignored by name so a receiver that also captures input
//! cannot form an event loop.

use crate::{capture::CaptureBackend, PlatformError};
use kvm_core::{InputEvent, KeyEvent, MouseButton};
use std::collections::{BTreeSet, VecDeque};
use std::fs::{read_dir, File, OpenOptions};
use std::io;
use std::os::fd::AsRawFd;
use std::os::unix::fs::OpenOptionsExt;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::{Duration, Instant};

#[cfg(target_os = "freebsd")]
type IoctlRequest = libc::c_ulong;
#[cfg(not(target_os = "freebsd"))]
type IoctlRequest = libc::Ioctl;

const EV_SYN: u16 = 0x00;
const EV_KEY: u16 = 0x01;
const EV_REL: u16 = 0x02;
const EV_ABS: u16 = 0x03;
const SYN_REPORT: u16 = 0;
const REL_X: u16 = 0x00;
const REL_Y: u16 = 0x01;
const REL_HWHEEL: u16 = 0x06;
const REL_WHEEL: u16 = 0x08;
const REL_WHEEL_HI_RES: u16 = 0x0b;
const REL_HWHEEL_HI_RES: u16 = 0x0c;
const ABS_X: u16 = 0x00;
const ABS_Y: u16 = 0x01;
const ABS_MT_SLOT: u16 = 0x2f;
const ABS_MT_POSITION_X: u16 = 0x35;
const ABS_MT_POSITION_Y: u16 = 0x36;
const ABS_MT_TRACKING_ID: u16 = 0x39;
const BTN_LEFT: u16 = 0x110;
const BTN_RIGHT: u16 = 0x111;
const BTN_MIDDLE: u16 = 0x112;
const BTN_SIDE: u16 = 0x113;
const BTN_EXTRA: u16 = 0x114;
const BTN_TOOL_FINGER: u16 = 0x145;
const BTN_TOUCH: u16 = 0x14a;
const BTN_TOOL_DOUBLETAP: u16 = 0x14d;
const BTN_TOOL_TRIPLETAP: u16 = 0x14e;
const EVIOCGRAB: IoctlRequest = 0x4004_4590;
const KEY_MAX: usize = 0x2ff;
const REL_MAX: usize = 0x0f;
const ABS_MAX: usize = 0x3f;

static EVDEV_KEY: AtomicU64 = AtomicU64::new(0);
static EVDEV_BUTTON: AtomicU64 = AtomicU64::new(0);
static EVDEV_MOTION: AtomicU64 = AtomicU64::new(0);
static EVDEV_WHEEL: AtomicU64 = AtomicU64::new(0);
static EVDEV_INBOUND_DIVERTED: AtomicU64 = AtomicU64::new(0);
/// Own-injector report frames observed while local capture is NOT
/// exclusively grabbing devices (passive capture / peer driving us):
/// native-reclaim peer-echo signal (see capture::inbound_echo_count).
static EVDEV_INBOUND_ECHO: AtomicU64 = AtomicU64::new(0);

pub(crate) fn census() -> (u64, u64, u64, u64) {
    (
        EVDEV_KEY.load(Ordering::Relaxed),
        EVDEV_BUTTON.load(Ordering::Relaxed),
        EVDEV_MOTION.load(Ordering::Relaxed),
        EVDEV_WHEEL.load(Ordering::Relaxed),
    )
}

pub(crate) fn inbound_diverted_count() -> u64 {
    EVDEV_INBOUND_DIVERTED.load(Ordering::Relaxed)
}

pub(crate) fn inbound_echo_count() -> u64 {
    EVDEV_INBOUND_ECHO.load(Ordering::Relaxed)
}

#[repr(C)]
#[derive(Clone, Copy)]
struct RawInputEvent {
    time: libc::timeval,
    type_: u16,
    code: u16,
    value: i32,
}

#[derive(Clone, Copy)]
struct TouchpadState {
    mt_slot: usize,
    mt_slots: [(bool, i32, i32); 10],
    abs_x: i32,
    abs_y: i32,
    touch_down: bool,
    tool_fingers: u8,
    last_single: Option<(i32, i32)>,
    last_two_mid: Option<(i32, i32)>,
    tap_start: Option<(Instant, i32, i32)>,
    tap_max_move: i32,
    tap_two_finger: bool,
    right_click_remapped: bool,
    /// Two-finger pan scaling: sensor units per wheel detent, from the
    /// device's real ABS span at open (PTP parity: full span = 16
    /// detents). 30.0 keeps the legacy x4-units behaviour when the
    /// span query fails.
    scroll_units_per_detent: f32,
    scroll_frac_x: f32,
    scroll_frac_y: f32,
}

impl Default for TouchpadState {
    fn default() -> Self {
        Self {
            mt_slot: 0,
            mt_slots: [(false, 0, 0); 10],
            abs_x: 0,
            abs_y: 0,
            touch_down: false,
            tool_fingers: 0,
            last_single: None,
            last_two_mid: None,
            tap_start: None,
            tap_max_move: 0,
            tap_two_finger: false,
            right_click_remapped: false,
            scroll_units_per_detent: 30.0,
            scroll_frac_x: 0.0,
            scroll_frac_y: 0.0,
        }
    }
}

impl TouchpadState {
    fn active_contacts(&self) -> Vec<(i32, i32)> {
        let mut out = Vec::with_capacity(4);
        for &(active, x, y) in &self.mt_slots {
            if active {
                out.push((x, y));
            }
        }
        out
    }

    fn effective_fingers(&self, contacts_len: usize) -> usize {
        if contacts_len > 0 {
            contacts_len
        } else if self.touch_down {
            usize::from(self.tool_fingers.max(1))
        } else {
            0
        }
    }
}

struct Device {
    path: PathBuf,
    file: File,
    is_keyboard: bool,
    is_mouse: bool,
    is_touchpad: bool,
    is_own_injector: bool,
    touchpad: TouchpadState,
    dx: i32,
    dy: i32,
    /// Accumulated scroll in 120ths (one REL_WHEEL_HI_RES step), flushed as
    /// one `SmoothWheel` per SYN.
    scroll_x_120ths: i32,
    scroll_y_120ths: i32,
    /// Legacy detent ticks banked per SYN (one REL_WHEEL step). Kept apart
    /// from the hi-res accumulators above because dual-reporting devices
    /// emit BOTH for one physical tick (REL_WHEEL=1 plus
    /// REL_WHEEL_HI_RES=120): summing them scrolled at double speed. The
    /// flush below gives hi-res precedence per axis per SYN (the libinput
    /// convention) and only falls back to detents*120 when no hi-res
    /// arrived, so a notched wheel and a smooth touchpad share one
    /// canonical unit without ever double-counting.
    wheel_detent_x: i32,
    wheel_detent_y: i32,
    queue: VecDeque<InputEvent>,
    pressed_keys: BTreeSet<u16>,
    pressed_buttons: BTreeSet<MouseButton>,
    /// Button events decoded from the CURRENT report, held until its
    /// SYN_REPORT: at the SYN they emit AFTER the motion/wheel they
    /// accompanied, so a click lands at the moved-to position instead
    /// of the pre-motion one (hardware batches REL+BTN in one report;
    /// emitting the button on sight inverted that order).
    frame_buttons: Vec<InputEvent>,
    grabbed: bool,
}

impl Device {
    fn open(path: PathBuf) -> Result<Option<Self>, PlatformError> {
        let file = OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_NONBLOCK | libc::O_CLOEXEC)
            .open(&path)
            .map_err(|e| PlatformError::Capture(format!("open {}: {e}", path.display())))?;

        let name = device_name(&file).unwrap_or_default();
        let lower = name.to_ascii_lowercase();
        if lower.contains("thekvm") {
            // Observe our own relative mouse / keyboard injector (never
            // grabbed, never forwarded) so peer-injected traffic while we
            // drive out bumps `EVDEV_INBOUND_DIVERTED` for instant
            // auto-yield. Skip our own local AbsMouse / Touchscreen.
            if lower.contains("absmouse") || lower.contains("touchscreen") {
                return Ok(None);
            }
            return Ok(Some(Self {
                path,
                file,
                is_keyboard: false,
                is_mouse: false,
                is_touchpad: false,
                is_own_injector: true,
                touchpad: TouchpadState::default(),
                dx: 0,
                dy: 0,
                scroll_x_120ths: 0,
                scroll_y_120ths: 0,
                wheel_detent_x: 0,
                wheel_detent_y: 0,
                queue: VecDeque::new(),
                pressed_keys: BTreeSet::new(),
                pressed_buttons: BTreeSet::new(),
                frame_buttons: Vec::new(),
                grabbed: false,
            }));
        }

        let key_bits = capability_bits(&file, 1, (KEY_MAX + 8) / 8).unwrap_or_default();
        let rel_bits = capability_bits(&file, 2, (REL_MAX + 8) / 8).unwrap_or_default();
        let abs_bits = capability_bits(&file, 3, (ABS_MAX + 8) / 8).unwrap_or_default();
        let has_rel_xy =
            bit_is_set(&rel_bits, REL_X as usize) || bit_is_set(&rel_bits, REL_Y as usize);
        let is_touchpad = !has_rel_xy
            && bit_is_set(&abs_bits, ABS_X as usize)
            && bit_is_set(&abs_bits, ABS_Y as usize)
            && bit_is_set(&key_bits, BTN_TOOL_FINGER as usize);
        let is_mouse = has_rel_xy
            || is_touchpad
            || [BTN_LEFT, BTN_RIGHT, BTN_MIDDLE, BTN_SIDE, BTN_EXTRA]
                .iter()
                .any(|code| bit_is_set(&key_bits, *code as usize));
        let is_keyboard = [
            1u16, 14, 15, 28, 30, 42, 54, 57, 103, 105, 106, 108, 113, 114, 115,
        ]
        .iter()
        .any(|code| bit_is_set(&key_bits, *code as usize));

        if !is_keyboard && !is_mouse {
            return Ok(None);
        }

        tracing::info!(
            device = %path.display(),
            name,
            is_keyboard,
            is_mouse,
            is_touchpad,
            "capturing evdev device"
        );
        // Read the ABS span BEFORE `file` moves into the struct below.
        let scroll_units_per_detent = if is_touchpad {
            abs_units_per_detent(&file)
        } else {
            30.0
        };
        Ok(Some(Self {
            path,
            file,
            is_keyboard,
            is_mouse,
            is_touchpad,
            is_own_injector: false,
            touchpad: {
                let mut state = TouchpadState::default();
                state.scroll_units_per_detent = scroll_units_per_detent;
                state
            },
            dx: 0,
            dy: 0,
            scroll_x_120ths: 0,
            scroll_y_120ths: 0,
            wheel_detent_x: 0,
            wheel_detent_y: 0,
            queue: VecDeque::new(),
            pressed_keys: BTreeSet::new(),
            pressed_buttons: BTreeSet::new(),
            frame_buttons: Vec::new(),
            grabbed: false,
        }))
    }

    fn process(&mut self, event: RawInputEvent) -> Vec<InputEvent> {
        let mut output = Vec::new();
        if self.is_own_injector {
            return output;
        }
        match event.type_ {
            EV_KEY if self.is_touchpad => match event.code {
                BTN_TOUCH => {
                    let down = event.value != 0;
                    if down && !self.touchpad.touch_down {
                        self.touchpad.tap_start =
                            Some((Instant::now(), self.touchpad.abs_x, self.touchpad.abs_y));
                        self.touchpad.tap_max_move = 0;
                        self.touchpad.tap_two_finger = self.touchpad.tool_fingers >= 2;
                    } else if !down && self.touchpad.touch_down {
                        if let Some((started, _, _)) = self.touchpad.tap_start.take() {
                            let tap_limit = (self.touchpad.scroll_units_per_detent * 0.5)
                                .max(40.0) as i32;
                            if started.elapsed() <= Duration::from_millis(200)
                                && self.touchpad.tap_max_move <= tap_limit
                                && self.pressed_buttons.is_empty()
                            {
                                let button = if self.touchpad.tap_two_finger {
                                    MouseButton::Right
                                } else {
                                    MouseButton::Left
                                };
                                self.frame_buttons.push(InputEvent::MouseButton {
                                    button,
                                    pressed: true,
                                });
                                self.frame_buttons.push(InputEvent::MouseButton {
                                    button,
                                    pressed: false,
                                });
                            }
                        }
                        self.touchpad.last_single = None;
                        self.touchpad.last_two_mid = None;
                    }
                    self.touchpad.touch_down = down;
                }
                BTN_TOOL_FINGER => {
                    if event.value != 0 && self.touchpad.tool_fingers < 2 {
                        self.touchpad.tool_fingers = 1;
                    } else if event.value == 0 && self.touchpad.tool_fingers == 1 {
                        self.touchpad.tool_fingers = 0;
                    }
                }
                BTN_TOOL_DOUBLETAP => {
                    if event.value != 0 {
                        self.touchpad.tool_fingers = 2;
                        self.touchpad.tap_two_finger = true;
                    } else if self.touchpad.tool_fingers == 2 {
                        self.touchpad.tool_fingers = 1;
                    }
                }
                BTN_TOOL_TRIPLETAP => {
                    if event.value != 0 {
                        self.touchpad.tool_fingers = 3;
                    } else if self.touchpad.tool_fingers == 3 {
                        self.touchpad.tool_fingers = 1;
                    }
                }
                _ => {
                    if let Some(mut button) = mouse_button(event.code) {
                        if let Some(pressed) = key_pressed(event.value) {
                            // 2-finger clickpad press maps to right-click.
                            if button == MouseButton::Left {
                                if pressed && self.touchpad.tool_fingers >= 2 {
                                    button = MouseButton::Right;
                                    self.touchpad.right_click_remapped = true;
                                } else if !pressed && self.touchpad.right_click_remapped {
                                    button = MouseButton::Right;
                                    self.touchpad.right_click_remapped = false;
                                }
                            }
                            self.touchpad.tap_start = None;
                            self.frame_buttons
                                .push(InputEvent::MouseButton { button, pressed });
                            if pressed {
                                self.pressed_buttons.insert(button);
                            } else {
                                self.pressed_buttons.remove(&button);
                            }
                        }
                    }
                }
            },
            EV_ABS if self.is_touchpad => match event.code {
                ABS_MT_SLOT => {
                    if (0..10).contains(&event.value) {
                        self.touchpad.mt_slot = event.value as usize;
                    }
                }
                ABS_MT_TRACKING_ID => {
                    let slot = self.touchpad.mt_slot;
                    if slot < 10 {
                        self.touchpad.mt_slots[slot].0 = event.value >= 0;
                        if event.value >= 0
                            && self.touchpad.mt_slots.iter().filter(|s| s.0).count() >= 2
                        {
                            self.touchpad.tap_two_finger = true;
                        }
                    }
                }
                ABS_MT_POSITION_X => {
                    let slot = self.touchpad.mt_slot;
                    if slot < 10 {
                        self.touchpad.mt_slots[slot].0 = true;
                        self.touchpad.mt_slots[slot].1 = event.value;
                    }
                    self.touchpad.abs_x = event.value;
                }
                ABS_MT_POSITION_Y => {
                    let slot = self.touchpad.mt_slot;
                    if slot < 10 {
                        self.touchpad.mt_slots[slot].0 = true;
                        self.touchpad.mt_slots[slot].2 = event.value;
                    }
                    self.touchpad.abs_y = event.value;
                }
                ABS_X => self.touchpad.abs_x = event.value,
                ABS_Y => self.touchpad.abs_y = event.value,
                _ => {}
            },
            EV_KEY if self.is_mouse => {
                if let Some(button) = mouse_button(event.code) {
                    if let Some(pressed) = key_pressed(event.value) {
                        self.frame_buttons
                            .push(InputEvent::MouseButton { button, pressed });
                        if pressed {
                            self.pressed_buttons.insert(button);
                        } else {
                            self.pressed_buttons.remove(&button);
                        }
                    }
                } else if self.is_keyboard {
                    if let Some(event) = self.push_key(event.code, event.value) {
                        output.push(event);
                    }
                }
            }
            EV_KEY if self.is_keyboard => {
                if let Some(event) = self.push_key(event.code, event.value) {
                    output.push(event);
                }
            }
            EV_REL if self.is_mouse => match event.code {
                REL_X => self.dx = self.dx.saturating_add(event.value),
                REL_Y => self.dy = self.dy.saturating_add(event.value),
                REL_WHEEL => self.wheel_detent_y = self.wheel_detent_y.saturating_add(event.value),
                REL_HWHEEL => self.wheel_detent_x = self.wheel_detent_x.saturating_add(event.value),
                REL_WHEEL_HI_RES => {
                    self.scroll_y_120ths = self.scroll_y_120ths.saturating_add(event.value)
                }
                REL_HWHEEL_HI_RES => {
                    self.scroll_x_120ths = self.scroll_x_120ths.saturating_add(event.value)
                }
                _ => {}
            },
            EV_SYN if event.code == SYN_REPORT => {
                if self.is_touchpad {
                    let contacts = self.touchpad.active_contacts();
                    let fingers = self.touchpad.effective_fingers(contacts.len());
                    if fingers == 1 {
                        self.touchpad.last_two_mid = None;
                        let (x, y) = contacts
                            .first()
                            .copied()
                            .unwrap_or((self.touchpad.abs_x, self.touchpad.abs_y));
                        if let Some((_, sx, sy)) = self.touchpad.tap_start {
                            let dist = (x - sx).abs().saturating_add((y - sy).abs());
                            self.touchpad.tap_max_move = self.touchpad.tap_max_move.max(dist);
                        }
                        if let Some((lx, ly)) = self.touchpad.last_single {
                            let rdx = x - lx;
                            let rdy = y - ly;
                            // No magnitude gate: a fast flick's first chunk
                            // used to be discarded wholesale (and the anchor
                            // moved past it), losing exactly the fastest
                            // travel. Contact-count changes already reset
                            // the anchor, so teleport protection is redundant.
                            if rdx != 0 || rdy != 0 {
                                let speed = rdx.abs().saturating_add(rdy.abs());
                                let gain = if speed > 16 {
                                    4
                                } else if speed > 6 {
                                    3
                                } else {
                                    2
                                };
                                self.dx = self.dx.saturating_add(rdx.saturating_mul(gain));
                                self.dy = self.dy.saturating_add(rdy.saturating_mul(gain));
                            }
                        }
                        self.touchpad.last_single = Some((x, y));
                    } else if fingers == 2 {
                        self.touchpad.last_single = None;
                        self.touchpad.tap_two_finger = true;
                        let (mx, my) = if contacts.len() >= 2 {
                            (
                                (contacts[0].0 + contacts[1].0) / 2,
                                (contacts[0].1 + contacts[1].1) / 2,
                            )
                        } else {
                            (self.touchpad.abs_x, self.touchpad.abs_y)
                        };
                        if let Some((_, sx, sy)) = self.touchpad.tap_start {
                            let dist = (mx - sx).abs().saturating_add((my - sy).abs());
                            self.touchpad.tap_max_move = self.touchpad.tap_max_move.max(dist);
                        }
                        if let Some((lmx, lmy)) = self.touchpad.last_two_mid {
                            let sx = mx - lmx;
                            let sy = my - lmy;
                            if sx != 0 || sy != 0 {
                                // Two-finger pan in 120ths, span-normalized
                                // (PTP parity): moving fingers up (sy < 0)
                                // scrolls up (+y), moving right (sx > 0)
                                // scrolls right (+x); fractional 120ths bank
                                // across SYNs so slow glides never truncate.
                                // BOTH axes forwarded every frame (the old
                                // either/or pick dropped the minority axis).
                                let per_unit =
                                    120.0 / self.touchpad.scroll_units_per_detent.max(1.0);
                                self.touchpad.scroll_frac_y += -sy as f32 * per_unit;
                                self.touchpad.scroll_frac_x += sx as f32 * per_unit;
                                let whole_y = self.touchpad.scroll_frac_y.trunc() as i32;
                                let whole_x = self.touchpad.scroll_frac_x.trunc() as i32;
                                self.touchpad.scroll_frac_y -= whole_y as f32;
                                self.touchpad.scroll_frac_x -= whole_x as f32;
                                self.scroll_y_120ths = self.scroll_y_120ths.saturating_add(whole_y);
                                self.scroll_x_120ths = self.scroll_x_120ths.saturating_add(whole_x);
                            }
                        }
                        self.touchpad.last_two_mid = Some((mx, my));
                    } else {
                        self.touchpad.last_single = None;
                        self.touchpad.last_two_mid = None;
                    }
                }
                if self.dx != 0 || self.dy != 0 {
                    output.push(InputEvent::MouseMove {
                        dx: self.dx,
                        dy: self.dy,
                    });
                }
                // Per-axis precedence: hi-res travel on an axis covers
                // that axis's detent ticks this SYN; the OTHER axis's
                // legacy detent still forwards (the old global-OR flush
                // silently discarded a horizontal detent whenever any
                // vertical hi-res arrived in the same SYN).
                let flush_x = if self.scroll_x_120ths != 0 {
                    self.scroll_x_120ths
                } else {
                    self.wheel_detent_x.saturating_mul(120)
                };
                let flush_y = if self.scroll_y_120ths != 0 {
                    self.scroll_y_120ths
                } else {
                    self.wheel_detent_y.saturating_mul(120)
                };
                if flush_x != 0 || flush_y != 0 {
                    output.push(InputEvent::SmoothWheel {
                        x: flush_x,
                        y: flush_y,
                    });
                }
                // Buttons decoded from this report emit after its
                // motion/wheel (see frame_buttons).
                output.append(&mut self.frame_buttons);
                self.dx = 0;
                self.dy = 0;
                self.scroll_x_120ths = 0;
                self.scroll_y_120ths = 0;
                self.wheel_detent_x = 0;
                self.wheel_detent_y = 0;
            }
            _ => {}
        }
        output
    }

    fn push_key(&mut self, code: u16, value: i32) -> Option<InputEvent> {
        let pressed = key_pressed(value)?;
        let usage = hid_from_evdev(code)?;
        if pressed {
            // Kernel typematic repeat (value 2) for a key this device
            // already reports held: queue it straight to this device's
            // post-filter queue. The shared press-dedupe in accept_event
            // cannot see the repeat flag and eats every repeat as a
            // cross-device duplicate press — which starved receivers of
            // hold-repeat (exactly one char per hold on Windows, whose
            // injected holds never auto-repeat). device-holds implies the
            // shared set holds it too (both are seeded by the same
            // accepted press; cross-device duplicate presses stay dropped
            // in accept_event), so release accounting is unaffected:
            // releases still flow through accept_event's multi-device
            // guard below.
            if value == 2 && self.pressed_keys.contains(&usage) {
                self.queue.push_back(InputEvent::Key(KeyEvent {
                    usage,
                    pressed: true,
                    repeat: true,
                }));
                return None;
            }
            // Same-device duplicate press (value 1 while already held):
            // not a transition — drop it here so cross-device state in
            // accept_event/downstream never has to guess. (Value-2
            // repeats were handled above and still flow.)
            if self.pressed_keys.contains(&usage) {
                return None;
            }
            self.pressed_keys.insert(usage);
        } else {
            // Spurious release for a key this device does not hold.
            if !self.pressed_keys.contains(&usage) {
                return None;
            }
            self.pressed_keys.remove(&usage);
        }
        Some(InputEvent::Key(KeyEvent {
            usage,
            pressed,
            repeat: false,
        }))
    }
}

fn key_pressed(value: i32) -> Option<bool> {
    // EV_KEY value 2 is an autorepeat notification: forward it as a press
    // (the capture thread dedupes by transition, and the receiver renders
    // repeats per platform — re-tap on Windows, native repeat on Linux).
    // Dropping it here starved Windows receivers of repeats entirely.
    match value {
        0 => Some(false),
        1 | 2 => Some(true),
        other => Some(other != 0),
    }
}

pub struct EvdevCapture {
    devices: Vec<Device>,
    pending_events: VecDeque<InputEvent>,
    pressed_keys: BTreeSet<u16>,
    pressed_buttons: BTreeSet<MouseButton>,
    exclusive: bool,
    last_reload: Instant,
    last_dir_mtime: Option<std::time::SystemTime>,
    pollfds: Vec<libc::pollfd>,
}

impl EvdevCapture {
    pub fn create() -> Result<Self, PlatformError> {
        let mut capture = Self {
            devices: Vec::new(),
            pending_events: VecDeque::new(),
            pressed_keys: BTreeSet::new(),
            pressed_buttons: BTreeSet::new(),
            exclusive: false,
            last_reload: Instant::now(),
            last_dir_mtime: None,
            pollfds: Vec::with_capacity(16),
        };
        capture.reload()?;
        if !capture.devices.iter().any(|device| !device.is_own_injector) {
            return Err(PlatformError::Capture(
                "no keyboard or mouse evdev devices found; grant the daemon access to /dev/input"
                    .into(),
            ));
        }
        Ok(capture)
    }

    fn reload(&mut self) -> Result<(), PlatformError> {
        let current_mtime = std::fs::metadata("/dev/input")
            .and_then(|meta| meta.modified())
            .ok();
        if !self.devices.is_empty()
            && current_mtime.is_some()
            && current_mtime == self.last_dir_mtime
        {
            return Ok(());
        }
        self.last_dir_mtime = current_mtime;

        let mut paths = read_dir("/dev/input")
            .map_err(|e| PlatformError::Capture(format!("read /dev/input: {e}")))?
            .filter_map(Result::ok)
            .map(|entry| entry.path())
            .filter(|path| {
                path.file_name()
                    .and_then(|name| name.to_str())
                    .is_some_and(|name| name.starts_with("event"))
            })
            .collect::<Vec<_>>();
        paths.sort();

        for path in paths {
            if self.devices.iter().any(|device| device.path == path) {
                continue;
            }
            // Name every skip: a silent `if let Ok` here once hid a broken
            // ioctl encoding that rejected every physical device on Wayland
            // sessions (see ioc) behind "no keyboard or mouse evdev devices".
            match Device::open(path.clone()) {
                Ok(Some(device)) => self.devices.push(device),
                Ok(None) => tracing::debug!(
                    device = %path.display(),
                    "evdev node ignored (no keyboard/mouse capabilities)"
                ),
                Err(error) => tracing::debug!(
                    device = %path.display(),
                    %error,
                    "evdev node open/capability query failed"
                ),
            }
        }
        if self.exclusive {
            self.set_devices_exclusive(true)?;
        }
        Ok(())
    }

    fn set_devices_exclusive(&mut self, exclusive: bool) -> Result<(), PlatformError> {
        let value = i32::from(exclusive);
        let mut grabbed_any = false;
        for device in &mut self.devices {
            if device.is_own_injector || device.grabbed == exclusive {
                if device.grabbed {
                    grabbed_any = true;
                }
                continue;
            }
            let result = unsafe { libc::ioctl(device.file.as_raw_fd(), EVIOCGRAB, value) };
            if result < 0 {
                // Best-effort per device: a power button or AVRCP headset
                // already grabbed by logind/bluetoothd returns EBUSY and
                // must never abort grabbing the real mouse/touchpad/keyboard.
                tracing::debug!(
                    device = %device.path.display(),
                    exclusive,
                    error = %io::Error::last_os_error(),
                    "evdev EVIOCGRAB skipped on one node"
                );
                if !exclusive {
                    device.grabbed = false;
                }
                continue;
            }
            device.grabbed = exclusive;
            if exclusive {
                grabbed_any = true;
            }
        }
        self.exclusive = exclusive && grabbed_any;
        Ok(())
    }

    fn remove_devices(&mut self, mut indexes: Vec<usize>) {
        indexes.sort_unstable();
        indexes.dedup();

        let removed = indexes.iter().copied().collect::<BTreeSet<_>>();
        let remaining_keys = self
            .devices
            .iter()
            .enumerate()
            .filter(|(index, _)| !removed.contains(index))
            .flat_map(|(_, device)| device.pressed_keys.iter().copied())
            .collect::<BTreeSet<_>>();
        let remaining_buttons = self
            .devices
            .iter()
            .enumerate()
            .filter(|(index, _)| !removed.contains(index))
            .flat_map(|(_, device)| device.pressed_buttons.iter().copied())
            .collect::<BTreeSet<_>>();
        let mut removed_keys = BTreeSet::new();
        let mut removed_buttons = BTreeSet::new();
        let devices = std::mem::take(&mut self.devices);
        let mut retained = Vec::with_capacity(devices.len().saturating_sub(removed.len()));
        for (index, mut device) in devices.into_iter().enumerate() {
            if removed.contains(&index) {
                // Preserve events already decoded before the disconnect, then
                // append synthetic releases for controls that the vanished
                // device reported as held. Without this, a pulled keyboard or
                // mouse can leave remote state pressed until the lease timeout.
                self.pending_events.append(&mut device.queue);
                removed_keys.extend(std::mem::take(&mut device.pressed_keys));
                removed_buttons.extend(std::mem::take(&mut device.pressed_buttons));
            } else {
                retained.push(device);
            }
        }
        self.devices = retained;
        for usage in removed_keys.difference(&remaining_keys) {
            if self.pressed_keys.remove(usage) {
                self.pending_events.push_back(InputEvent::Key(KeyEvent {
                    usage: *usage,
                    pressed: false,
                    repeat: false,
                }));
            }
        }
        for button in removed_buttons.difference(&remaining_buttons) {
            if self.pressed_buttons.remove(button) {
                self.pending_events.push_back(InputEvent::MouseButton {
                    button: *button,
                    pressed: false,
                });
            }
        }
    }

    fn accept_event(&mut self, source: usize, event: InputEvent) -> Option<InputEvent> {
        let accepted =
            match event {
                InputEvent::Key(KeyEvent { usage, pressed, .. }) => {
                    // Transitions are filtered per device in
                    // Device::process; forwarding here is unconditional
                    // (the daemon capture state aggregates devices). The
                    // shared set is only the union mirror remove_devices
                    // uses to synthesize releases for a vanished device:
                    // a press from device B must never be eaten because
                    // device A still (stale-)holds the same key.
                    if pressed {
                        self.pressed_keys.insert(usage);
                    } else if !self.devices.iter().enumerate().any(|(index, device)| {
                        index != source && device.pressed_keys.contains(&usage)
                    }) {
                        self.pressed_keys.remove(&usage);
                    }
                    Some(event)
                }
                InputEvent::MouseButton { button, pressed } => {
                    // See the Key arm: forward unconditionally, maintain
                    // the union set for disconnect synthesis only.
                    if pressed {
                        self.pressed_buttons.insert(button);
                    } else if !self.devices.iter().enumerate().any(|(index, device)| {
                        index != source && device.pressed_buttons.contains(&button)
                    }) {
                        self.pressed_buttons.remove(&button);
                    }
                    Some(event)
                }
                _ => Some(event),
            };
        if let Some(ev) = &accepted {
            match ev {
                InputEvent::Key(_) => {
                    EVDEV_KEY.fetch_add(1, Ordering::Relaxed);
                }
                InputEvent::MouseButton { .. } => {
                    EVDEV_BUTTON.fetch_add(1, Ordering::Relaxed);
                }
                InputEvent::MouseMove { .. } => {
                    EVDEV_MOTION.fetch_add(1, Ordering::Relaxed);
                }
                InputEvent::Wheel(_) | InputEvent::SmoothWheel { .. } => {
                    EVDEV_WHEEL.fetch_add(1, Ordering::Relaxed);
                }
                InputEvent::Pinch { .. } | InputEvent::PinchEnd => {}
            }
        }
        accepted
    }
}

impl CaptureBackend for EvdevCapture {
    fn next_event(
        &mut self,
        stop: &AtomicBool,
        exclusive: &AtomicBool,
        _release: &AtomicBool,
    ) -> Result<InputEvent, PlatformError> {
        loop {
            if self.last_reload.elapsed() >= Duration::from_secs(3) {
                self.reload()?;
                self.last_reload = Instant::now();
            }
            let desired_exclusive = exclusive.load(Ordering::Acquire);
            if desired_exclusive != self.exclusive {
                self.set_devices_exclusive(desired_exclusive)?;
            }
            if stop.load(Ordering::Acquire) {
                return Err(PlatformError::Capture("capture stopped".into()));
            }
            if let Some(event) = self.pending_events.pop_front() {
                return Ok(event);
            }
            for device in &mut self.devices {
                if let Some(event) = device.queue.pop_front() {
                    EVDEV_KEY.fetch_add(1, Ordering::Relaxed);
                    return Ok(event);
                }
            }

            if self.devices.is_empty() {
                std::thread::sleep(std::time::Duration::from_millis(50));
                self.last_dir_mtime = None;
                self.reload()?;
                continue;
            }

            self.pollfds.clear();
            for device in &self.devices {
                self.pollfds.push(libc::pollfd {
                    fd: device.file.as_raw_fd(),
                    events: libc::POLLIN,
                    revents: 0,
                });
            }
            let dev_count = self.pollfds.len();
            #[cfg(target_os = "linux")]
            if let Some(wfd) = crate::capture::capture_wake_fd() {
                self.pollfds.push(libc::pollfd {
                    fd: wfd,
                    events: libc::POLLIN,
                    revents: 0,
                });
            }
            // Wakes in 0ms on any physical input or `set_exclusive` transition
            // via `capture_wake_fd`, sleeping up to 100ms when completely idle.
            let result =
                unsafe { libc::poll(self.pollfds.as_mut_ptr(), self.pollfds.len() as _, 100) };
            if result < 0 {
                let error = io::Error::last_os_error();
                if error.kind() == io::ErrorKind::Interrupted {
                    continue;
                }
                return Err(PlatformError::Capture(format!("poll /dev/input: {error}")));
            }
            if result == 0 {
                continue;
            }
            #[cfg(target_os = "linux")]
            if self.pollfds.len() > dev_count && self.pollfds[dev_count].revents & libc::POLLIN != 0
            {
                crate::capture::drain_capture_wake();
            }

            let mut disconnected = Vec::new();
            for index in 0..dev_count {
                let revents = self.pollfds[index].revents;
                if revents & libc::POLLNVAL != 0 {
                    disconnected.push(index);
                    continue;
                }
                if revents & (libc::POLLIN | libc::POLLERR | libc::POLLHUP) == 0 {
                    continue;
                }
                loop {
                    match read_event(&self.devices[index].file) {
                        Ok(Some(event)) => {
                            if self.devices[index].is_own_injector {
                                if event.type_ == EV_SYN && event.code == SYN_REPORT {
                                    match crate::capture::own_event_census(self.exclusive) {
                                        crate::capture::OwnEventCensus::Diverted => {
                                            EVDEV_INBOUND_DIVERTED
                                                .fetch_add(1, Ordering::Relaxed);
                                        }
                                        crate::capture::OwnEventCensus::Echo => {
                                            EVDEV_INBOUND_ECHO.fetch_add(1, Ordering::Relaxed);
                                        }
                                    }
                                }
                                continue;
                            }
                            let produced = self.devices[index].process(event);
                            let accepted = produced
                                .into_iter()
                                .filter_map(|event| self.accept_event(index, event))
                                .collect::<Vec<_>>();
                            self.devices[index].queue.extend(accepted);
                        }
                        Ok(None) => break,
                        Err(error) if error.kind() == io::ErrorKind::WouldBlock => break,
                        Err(error) if device_disconnected(&error) => {
                            disconnected.push(index);
                            break;
                        }
                        Err(error) => {
                            return Err(PlatformError::Capture(format!(
                                "read evdev device: {error}"
                            )))
                        }
                    }
                }
                if revents & libc::POLLHUP != 0 {
                    disconnected.push(index);
                }
            }
            if !disconnected.is_empty() {
                self.last_dir_mtime = None;
                self.remove_devices(disconnected);
            }
        }
    }

    fn set_exclusive(&mut self, exclusive: bool) -> Result<(), PlatformError> {
        self.set_devices_exclusive(exclusive)
    }
}

fn device_disconnected(error: &io::Error) -> bool {
    matches!(
        error.raw_os_error(),
        Some(libc::ENODEV | libc::ENXIO | libc::EBADF)
    )
}

impl Drop for Device {
    fn drop(&mut self) {
        if self.grabbed {
            unsafe {
                let _ = libc::ioctl(self.file.as_raw_fd(), EVIOCGRAB, 0);
            }
            self.grabbed = false;
        }
    }
}

fn read_event(file: &File) -> io::Result<Option<RawInputEvent>> {
    let mut event = std::mem::MaybeUninit::<RawInputEvent>::uninit();
    let size = std::mem::size_of::<RawInputEvent>();
    let read = unsafe {
        libc::read(
            file.as_raw_fd(),
            event.as_mut_ptr().cast::<libc::c_void>(),
            size,
        )
    };
    if read < 0 {
        return Err(io::Error::last_os_error());
    }
    if read == 0 {
        return Ok(None);
    }
    if read as usize != size {
        return Err(io::Error::new(
            io::ErrorKind::UnexpectedEof,
            "short evdev event",
        ));
    }
    Ok(Some(unsafe { event.assume_init() }))
}

fn device_name(file: &File) -> io::Result<String> {
    let mut bytes = [0u8; 256];
    let request = eviocgname(bytes.len());
    let result = unsafe { libc::ioctl(file.as_raw_fd(), request, bytes.as_mut_ptr()) };
    if result < 0 {
        return Err(io::Error::last_os_error());
    }
    let end = bytes
        .iter()
        .position(|byte| *byte == 0)
        .unwrap_or(bytes.len());
    Ok(String::from_utf8_lossy(&bytes[..end]).into_owned())
}

fn capability_bits(file: &File, event_type: u32, length: usize) -> io::Result<Vec<u8>> {
    let mut bits = vec![0u8; length];
    let request = eviocgbit(event_type, length);
    let result = unsafe { libc::ioctl(file.as_raw_fd(), request, bits.as_mut_ptr()) };
    if result < 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(bits)
}

fn bit_is_set(bits: &[u8], bit: usize) -> bool {
    bits.get(bit / 8)
        .is_some_and(|byte| byte & (1 << (bit % 8)) != 0)
}

fn mouse_button(code: u16) -> Option<MouseButton> {
    Some(match code {
        BTN_LEFT => MouseButton::Left,
        BTN_RIGHT => MouseButton::Right,
        BTN_MIDDLE => MouseButton::Middle,
        BTN_SIDE => MouseButton::Back,
        BTN_EXTRA => MouseButton::Forward,
        _ => return None,
    })
}

/// Convert the common Linux evdev keyboard namespace to USB HID usages.
/// The QWERTY row is explicit, never arithmetic: HID usages are not
/// sequential across Q..P, and a range formula here once reported W as R
/// and eight of its neighbours wrong with it.
pub(crate) fn hid_from_evdev(code: u16) -> Option<u16> {
    Some(match code {
        1 => 0x29,
        2..=11 => 0x1e + (code - 2),
        12 => 0x2d,
        13 => 0x2e,
        14 => 0x2a,
        15 => 0x2b,
        16 => 0x14,
        17 => 0x1a,
        18 => 0x08,
        19 => 0x15,
        20 => 0x17,
        21 => 0x1c,
        22 => 0x18,
        23 => 0x0c,
        24 => 0x12,
        25 => 0x13,
        26 => 0x2f,
        27 => 0x30,
        28 => 0x28,
        29 => 0xe0,
        30 => 0x04,
        31 => 0x16,
        32 => 0x07,
        33 => 0x09,
        34 => 0x0a,
        35 => 0x0b,
        36 => 0x0d,
        37 => 0x0e,
        38 => 0x0f,
        39 => 0x33,
        40 => 0x34,
        41 => 0x35,
        42 => 0xe1,
        43 => 0x31,
        44 => 0x1d,
        45 => 0x1b,
        46 => 0x06,
        47 => 0x19,
        48 => 0x05,
        49 => 0x11,
        50 => 0x10,
        51 => 0x36,
        52 => 0x37,
        53 => 0x38,
        54 => 0xe5,
        55 => 0x55,
        56 => 0xe2,
        57 => 0x2c,
        58 => 0x39,
        59..=68 => 0x3a + (code - 59),
        69 => 0x53,
        70 => 0x47,
        71..=73 => 0x5f + (code - 71),
        74 => 0x56,
        75..=77 => 0x5c + (code - 75),
        78 => 0x57,
        79..=81 => 0x59 + (code - 79),
        82 => 0x62,
        83 => 0x63,
        86 => 0x64,
        87 => 0x44,
        88 => 0x45,
        96 => 0x58,
        98 => 0x54,
        99 => 0x46,
        97 => 0xe4,
        100 => 0xe6,
        102 => 0x4a,
        103 => 0x52,
        104 => 0x4b,
        105 => 0x50,
        106 => 0x4f,
        107 => 0x4d,
        108 => 0x51,
        109 => 0x4e,
        110 => 0x49,
        111 => 0x4c,
        113 => 0x7f,
        114 => 0x81,
        115 => 0x80,
        116 => 0x66,
        117 => 0x67,
        128 => 0x78,
        129 => 0x79,
        131 => 0x7a,
        133 => 0x7c,
        135 => 0x7d,
        136 => 0x7e,
        137 => 0x7b,
        138 => 0x75,
        139 => 0x76,
        121 => 0x85,
        122 => 0x90,
        123 => 0x91,
        124 => 0x89,
        119 => 0x48,
        125 => 0xe3,
        126 => 0xe7,
        183..=194 => 0x68 + (code - 183),
        _ => return None,
    })
}

const IOC_NRBITS: u32 = 8;
const IOC_TYPEBITS: u32 = 8;
const IOC_SIZEBITS: u32 = 14;
const IOC_READ: u32 = 2;
const IOC_NRMASK: u32 = (1 << IOC_NRBITS) - 1;
const IOC_TYPEMASK: u32 = (1 << IOC_TYPEBITS) - 1;
const IOC_SIZEMASK: u32 = (1 << IOC_SIZEBITS) - 1;

const fn ioc(dir: u32, type_: u32, number: u32, size: usize) -> IoctlRequest {
    // Linux _IOC layout: dir[31:30] size[29:16] type[15:8] nr[7:0]
    // (_IOC_DIRSHIFT=30, _IOC_SIZESHIFT=16, _IOC_TYPESHIFT=8,
    // _IOC_NRSHIFT=0). The previous revision shifted type by 22 and nr
    // by 8, so every EVIOCGBIT/EVIOCGNAME query failed with ENOTTY and
    // no physical device ever classified as keyboard/mouse.
    ((dir << 30)
        | (((size as u32) & IOC_SIZEMASK) << 16)
        | ((type_ & IOC_TYPEMASK) << 8)
        | (number & IOC_NRMASK)) as IoctlRequest
}

const fn eviocgbit(event_type: u32, length: usize) -> IoctlRequest {
    ioc(IOC_READ, b'E' as u32, 0x20 + event_type, length)
}

const fn eviocgname(length: usize) -> IoctlRequest {
    ioc(IOC_READ, b'E' as u32, 0x06, length)
}

const fn eviocgabs(abs: u32) -> IoctlRequest {
    ioc(IOC_READ, b'E' as u32, 0x40 + abs, 24)
}

#[repr(C)]
#[derive(Clone, Copy, Default)]
struct AbsInfo {
    value: i32,
    minimum: i32,
    maximum: i32,
    fuzz: i32,
    flat: i32,
    resolution: i32,
}

fn abs_span(file: &File, code: u16) -> Option<i32> {
    let mut info = AbsInfo::default();
    let result = unsafe {
        libc::ioctl(
            file.as_raw_fd(),
            eviocgabs(u32::from(code)),
            &mut info as *mut AbsInfo,
        )
    };
    if result < 0 {
        return None;
    }
    let span = info.maximum.saturating_sub(info.minimum);
    (span > 0).then_some(span)
}

/// Sensor units per wheel detent for two-finger pan: full span earns
/// 16 detents (Windows PTP parity), clamped to a sane band. Falls back
/// to the legacy 30 units/detent (x4 per unit) when unqueryable.
fn abs_units_per_detent(file: &File) -> f32 {
    let span = [abs_span(file, ABS_X), abs_span(file, ABS_Y)]
        .into_iter()
        .flatten()
        .max()
        .unwrap_or(0);
    if span <= 0 {
        return 30.0;
    }
    (span as f32 / 16.0).clamp(8.0, 240.0)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn test_device() -> Device {
        Device {
            path: PathBuf::from("/dev/null"),
            file: File::open("/dev/null").unwrap(),
            is_keyboard: true,
            is_mouse: true,
            is_touchpad: false,
            is_own_injector: false,
            touchpad: TouchpadState::default(),
            dx: 0,
            dy: 0,
            scroll_x_120ths: 0,
            scroll_y_120ths: 0,
            wheel_detent_x: 0,
            wheel_detent_y: 0,
            queue: VecDeque::new(),
            pressed_keys: BTreeSet::new(),
            pressed_buttons: BTreeSet::new(),
            frame_buttons: Vec::new(),
            grabbed: false,
        }
    }

    #[test]
    fn touchpad_single_finger_moves_and_two_finger_pans() {
        let mut device = test_device();
        device.is_touchpad = true;
        let ev = |type_, code, value| RawInputEvent {
            time: libc::timeval {
                tv_sec: 0,
                tv_usec: 0,
            },
            type_,
            code,
            value,
        };
        let syn = ev(EV_SYN, SYN_REPORT, 0);
        // 1-finger touch and move right by 10 units.
        let _ = device.process(ev(EV_KEY, BTN_TOUCH, 1));
        let _ = device.process(ev(EV_KEY, BTN_TOOL_FINGER, 1));
        let _ = device.process(ev(EV_ABS, ABS_MT_SLOT, 0));
        let _ = device.process(ev(EV_ABS, ABS_MT_TRACKING_ID, 1));
        let _ = device.process(ev(EV_ABS, ABS_MT_POSITION_X, 100));
        let _ = device.process(ev(EV_ABS, ABS_MT_POSITION_Y, 200));
        assert!(device.process(syn).is_empty());
        let _ = device.process(ev(EV_ABS, ABS_MT_POSITION_X, 110));
        let _ = device.process(ev(EV_ABS, ABS_MT_POSITION_Y, 200));
        assert_eq!(
            device.process(syn),
            vec![InputEvent::MouseMove { dx: 30, dy: 0 }]
        );
        // 2-finger pan upward by 20 units -> SmoothWheel +80.
        let _ = device.process(ev(EV_KEY, BTN_TOOL_DOUBLETAP, 1));
        let _ = device.process(ev(EV_ABS, ABS_MT_SLOT, 1));
        let _ = device.process(ev(EV_ABS, ABS_MT_TRACKING_ID, 2));
        let _ = device.process(ev(EV_ABS, ABS_MT_POSITION_X, 210));
        let _ = device.process(ev(EV_ABS, ABS_MT_POSITION_Y, 200));
        assert!(device.process(syn).is_empty());
        let _ = device.process(ev(EV_ABS, ABS_MT_SLOT, 0));
        let _ = device.process(ev(EV_ABS, ABS_MT_POSITION_Y, 180));
        let _ = device.process(ev(EV_ABS, ABS_MT_SLOT, 1));
        let _ = device.process(ev(EV_ABS, ABS_MT_POSITION_Y, 180));
        assert_eq!(
            device.process(syn),
            vec![InputEvent::SmoothWheel { x: 0, y: 80 }]
        );
    }

    #[test]
    fn horizontal_pan_with_vertical_wobble_keeps_both_axes() {
        let mut device = test_device();
        device.is_touchpad = true;
        let ev = |type_, code, value| RawInputEvent {
            time: libc::timeval {
                tv_sec: 0,
                tv_usec: 0,
            },
            type_,
            code,
            value,
        };
        let syn = ev(EV_SYN, SYN_REPORT, 0);
        // Two contacts down.
        let _ = device.process(ev(EV_KEY, BTN_TOUCH, 1));
        let _ = device.process(ev(EV_KEY, BTN_TOOL_DOUBLETAP, 1));
        let _ = device.process(ev(EV_ABS, ABS_MT_SLOT, 0));
        let _ = device.process(ev(EV_ABS, ABS_MT_TRACKING_ID, 1));
        let _ = device.process(ev(EV_ABS, ABS_MT_POSITION_X, 100));
        let _ = device.process(ev(EV_ABS, ABS_MT_POSITION_Y, 200));
        let _ = device.process(ev(EV_ABS, ABS_MT_SLOT, 1));
        let _ = device.process(ev(EV_ABS, ABS_MT_TRACKING_ID, 2));
        let _ = device.process(ev(EV_ABS, ABS_MT_POSITION_X, 200));
        let _ = device.process(ev(EV_ABS, ABS_MT_POSITION_Y, 200));
        assert!(device.process(syn).is_empty());
        // Pan right 30 units with 4 units of vertical wobble. The old
        // either/or axis pick dropped x entirely whenever |sy| >= |sx|;
        // both axes must now survive so horizontal scroll reaches the peer.
        let _ = device.process(ev(EV_ABS, ABS_MT_SLOT, 0));
        let _ = device.process(ev(EV_ABS, ABS_MT_POSITION_X, 130));
        let _ = device.process(ev(EV_ABS, ABS_MT_POSITION_Y, 196));
        let _ = device.process(ev(EV_ABS, ABS_MT_SLOT, 1));
        let _ = device.process(ev(EV_ABS, ABS_MT_POSITION_X, 230));
        let _ = device.process(ev(EV_ABS, ABS_MT_POSITION_Y, 196));
        assert_eq!(
            device.process(syn),
            vec![InputEvent::SmoothWheel { x: 120, y: 16 }]
        );
    }

    #[test]
    fn ioctl_encoding_matches_linux_ioc_layout() {
        // EVIOCGRAB is _IOW('E', 0x90, int): pin the whole _IOC field
        // layout against the hardcoded constant so a shifted encoding
        // (which once rejected every physical device) can never regress.
        assert_eq!(ioc(1, b'E' as u32, 0x90, 4), EVIOCGRAB);
        // EVIOCGBIT(EV_KEY=1, 96): dir READ, size 96, type 'E', nr 0x21.
        assert_eq!(eviocgbit(1, 96), 0x8060_4521u32 as IoctlRequest);
        assert_eq!(eviocgname(256), 0x8100_4506u32 as IoctlRequest);
    }

    #[test]
    fn scroll_reports_smooth_120ths_for_detents_and_hi_res() {
        use super::{REL_HWHEEL, REL_HWHEEL_HI_RES, REL_WHEEL, REL_WHEEL_HI_RES};
        let mut device = test_device();
        let rel = |code, value| RawInputEvent {
            time: libc::timeval {
                tv_sec: 0,
                tv_usec: 0,
            },
            type_: EV_REL,
            code,
            value,
        };
        let syn = RawInputEvent {
            time: libc::timeval {
                tv_sec: 0,
                tv_usec: 0,
            },
            type_: EV_SYN,
            code: SYN_REPORT,
            value: 0,
        };
        // Hi-res takes precedence per axis per SYN (dual-reporting
        // devices emit both for one tick): legacy detents only render
        // when no hi-res arrived, so one physical tick is one notch.
        assert!(device.process(rel(REL_WHEEL, 1)).is_empty());
        assert!(device.process(rel(REL_WHEEL_HI_RES, 30)).is_empty());
        assert!(device.process(rel(REL_HWHEEL_HI_RES, -15)).is_empty());
        assert!(device.process(rel(REL_HWHEEL, -1)).is_empty());
        assert_eq!(
            device.process(syn),
            vec![InputEvent::SmoothWheel { x: -15, y: 30 }]
        );
    }

    #[test]
    fn scroll_dual_reporting_wheel_tick_counts_one_notch() {
        use super::{REL_WHEEL, REL_WHEEL_HI_RES};
        let mut device = test_device();
        let rel = |code, value| RawInputEvent {
            time: libc::timeval {
                tv_sec: 0,
                tv_usec: 0,
            },
            type_: EV_REL,
            code,
            value,
        };
        let syn = RawInputEvent {
            time: libc::timeval {
                tv_sec: 0,
                tv_usec: 0,
            },
            type_: EV_SYN,
            code: SYN_REPORT,
            value: 0,
        };
        // One physical detent on a dual-reporting wheel: legacy 1 plus
        // hi-res 120 in the same SYN must scroll exactly one notch (120),
        // never the old summed 240.
        assert!(device.process(rel(REL_WHEEL, 1)).is_empty());
        assert!(device.process(rel(REL_WHEEL_HI_RES, 120)).is_empty());
        assert_eq!(
            device.process(syn),
            vec![InputEvent::SmoothWheel { x: 0, y: 120 }]
        );
        // A legacy-only wheel still renders one notch per detent.
        assert!(device.process(rel(REL_WHEEL, -1)).is_empty());
        assert_eq!(
            device.process(syn),
            vec![InputEvent::SmoothWheel { x: 0, y: -120 }]
        );
    }
    #[test]
    fn kernel_key_repeats_bypass_cross_device_press_dedupe() {
        // Backspace hold: down, repeat, repeat, release. The repeats
        // must reach the wire (Windows renders hold-repeat from them)
        // while a genuine cross-device duplicate press stays deduped in
        // accept_event (see aggregates_overlapping_controls_across_devices).
        let mut device = test_device();
        let key = |value| RawInputEvent {
            time: libc::timeval {
                tv_sec: 0,
                tv_usec: 0,
            },
            type_: EV_KEY,
            code: 14,
            value,
        };
        let expected = InputEvent::Key(KeyEvent {
            usage: 0x2a,
            pressed: true,
            repeat: false,
        });
        let expected_repeat = InputEvent::Key(KeyEvent {
            usage: 0x2a,
            pressed: true,
            repeat: true,
        });
        assert_eq!(device.process(key(1)), vec![expected]);
        // Repeats take the direct queue path, leaving process output empty.
        assert!(device.process(key(2)).is_empty());
        assert!(device.process(key(2)).is_empty());
        assert_eq!(device.queue.pop_front(), Some(expected_repeat));
        assert_eq!(device.queue.pop_front(), Some(expected_repeat));
        assert_eq!(
            device.process(key(0)),
            vec![InputEvent::Key(KeyEvent {
                usage: 0x2a,
                pressed: false,
                repeat: false,
            })]
        );
    }
    #[test]
    fn kernel_key_autorepeat_forwards_as_press() {
        assert_eq!(key_pressed(0), Some(false));
        assert_eq!(key_pressed(1), Some(true));
        // Value 2 must reach the receiver as a press: Windows renders
        // repeats from these (it has no native injected-hold repeat),
        // Linux drops re-presses on held keys and repeats natively.
        assert_eq!(key_pressed(2), Some(true));
    }

    #[test]
    fn recognizes_removed_evdev_devices() {
        assert!(device_disconnected(&io::Error::from_raw_os_error(
            libc::ENODEV
        )));
        assert!(device_disconnected(&io::Error::from_raw_os_error(
            libc::ENXIO
        )));
        assert!(!device_disconnected(&io::Error::from_raw_os_error(
            libc::EIO
        )));
    }

    #[test]
    fn maps_extended_keyboard_and_keypad_codes_to_hid() {
        assert_eq!(hid_from_evdev(29), Some(0xe0)); // left Ctrl
        assert_eq!(hid_from_evdev(87), Some(0x44)); // F11
        assert_eq!(hid_from_evdev(88), Some(0x45)); // F12
        assert_eq!(hid_from_evdev(99), Some(0x46)); // Print Screen
        assert_eq!(hid_from_evdev(71), Some(0x5f)); // keypad 7
        assert_eq!(hid_from_evdev(82), Some(0x62)); // keypad 0
        assert_eq!(hid_from_evdev(96), Some(0x58)); // keypad Enter
        assert_eq!(hid_from_evdev(183), Some(0x68)); // F13
    }

    #[test]
    fn full_letter_rows_decode_to_hid_exactly() {
        // (evdev code, USB HID usage, key). Mirror image of the inject
        // table: every letter, exact in both directions.
        let pairs: &[(u16, u16, &str)] = &[
            (30, 0x04, "A"),
            (48, 0x05, "B"),
            (46, 0x06, "C"),
            (32, 0x07, "D"),
            (18, 0x08, "E"),
            (33, 0x09, "F"),
            (34, 0x0a, "G"),
            (35, 0x0b, "H"),
            (23, 0x0c, "I"),
            (36, 0x0d, "J"),
            (37, 0x0e, "K"),
            (38, 0x0f, "L"),
            (50, 0x10, "M"),
            (49, 0x11, "N"),
            (24, 0x12, "O"),
            (25, 0x13, "P"),
            (16, 0x14, "Q"),
            (19, 0x15, "R"),
            (31, 0x16, "S"),
            (20, 0x17, "T"),
            (22, 0x18, "U"),
            (47, 0x19, "V"),
            (17, 0x1a, "W"),
            (45, 0x1b, "X"),
            (21, 0x1c, "Y"),
            (44, 0x1d, "Z"),
        ];
        for (code, usage, name) in pairs {
            assert_eq!(hid_from_evdev(*code), Some(*usage), "letter {name}");
        }
    }

    #[test]
    fn win_and_scroll_keys_decode_to_hid_exactly() {
        assert_eq!(hid_from_evdev(125), Some(0xe3)); // left Meta
        assert_eq!(hid_from_evdev(126), Some(0xe7)); // right Meta
        assert_eq!(hid_from_evdev(70), Some(0x47)); // Scroll Lock
        assert_eq!(hid_from_evdev(29), Some(0xe0)); // left Ctrl
        assert_eq!(hid_from_evdev(42), Some(0xe1)); // left Shift
        assert_eq!(hid_from_evdev(56), Some(0xe2)); // left Alt
        assert_eq!(hid_from_evdev(57), Some(0x2c)); // Space
    }

    #[test]
    fn disconnect_cleanup_releases_held_controls() {
        let mut capture = EvdevCapture {
            devices: vec![test_device()],
            pending_events: VecDeque::new(),
            pressed_keys: BTreeSet::from([0x04]),
            pressed_buttons: BTreeSet::from([MouseButton::Left]),
            exclusive: false,
            last_reload: Instant::now(),
            last_dir_mtime: None,
            pollfds: Vec::new(),
        };
        capture.devices[0].pressed_keys.insert(0x04);
        capture.devices[0].pressed_buttons.insert(MouseButton::Left);
        capture.remove_devices(vec![0]);
        assert_eq!(
            capture.pending_events.into_iter().collect::<Vec<_>>(),
            vec![
                InputEvent::Key(KeyEvent {
                    usage: 0x04,
                    pressed: false,
                    repeat: false,
                }),
                InputEvent::MouseButton {
                    button: MouseButton::Left,
                    pressed: false
                },
            ]
        );
    }

    #[test]
    fn per_device_transitions_forward_independently() {
        let mut capture = EvdevCapture {
            devices: vec![test_device(), test_device()],
            pending_events: VecDeque::new(),
            pressed_keys: BTreeSet::new(),
            pressed_buttons: BTreeSet::new(),
            exclusive: false,
            last_reload: Instant::now(),
            last_dir_mtime: None,
            pollfds: Vec::new(),
        };

        let key = InputEvent::Key(KeyEvent {
            usage: 0x04,
            pressed: true,
            repeat: false,
        });
        // Each device forwards its own transitions (filtered at the
        // source); the second device's press is NOT eaten because the
        // first still holds the key — downstream capture-state dedupe
        // aggregates, and a stale hold on device A can no longer eat
        // device B's click.
        capture.devices[0].pressed_keys.insert(0x04);
        assert_eq!(capture.accept_event(0, key), Some(key));
        capture.devices[1].pressed_keys.insert(0x04);
        assert_eq!(capture.accept_event(1, key), Some(key));
        assert!(capture.pressed_keys.contains(&0x04));

        let release = InputEvent::Key(KeyEvent {
            usage: 0x04,
            pressed: false,
            repeat: false,
        });
        capture.devices[0].pressed_keys.remove(&0x04);
        assert_eq!(capture.accept_event(0, release), Some(release));
        // Union mirror still tracks device 1's hold after device 0's
        // release (disconnect synthesis relies on it).
        assert!(capture.pressed_keys.contains(&0x04));
        capture.devices[1].pressed_keys.remove(&0x04);
        assert_eq!(capture.accept_event(1, release), Some(release));
        assert!(!capture.pressed_keys.contains(&0x04));

        capture.devices[0].pressed_buttons.insert(MouseButton::Left);
        capture.pressed_buttons.insert(MouseButton::Left);
        capture.remove_devices(vec![0]);
        assert_eq!(
            capture.pending_events.pop_front(),
            Some(InputEvent::MouseButton {
                button: MouseButton::Left,
                pressed: false,
            })
        );
        assert_eq!(capture.devices.len(), 1);
    }
}
