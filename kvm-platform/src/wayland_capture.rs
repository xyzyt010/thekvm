//! Portal/libei input capture for logged-in Wayland sessions.
//!
//! Wayland deliberately prevents ordinary applications from globally reading
//! keyboard and pointer events. The xdg-desktop-portal input-capture protocol
//! is the compositor-mediated path intended for applications such as KVM and
//! remote-desktop tools. `input-capture` owns the portal/libei async state
//! machine; this module adapts its stream to TheKVM's blocking capture trait.
//!
//! This backend is used for topology sessions. It installs barriers on all
//! four edges and forwards events after a barrier is activated; the daemon's
//! existing relative-motion router then chooses the configured neighbor. A
//! separate release command returns control when that edge has no neighbor.

use crate::{capture::CaptureBackend, PlatformError};
use futures::StreamExt;
use input_capture::{Backend, CaptureEvent, InputCapture, Position};
use input_event::{Event, KeyboardEvent, PointerEvent};
use kvm_core::{InputEvent, KeyEvent, MouseButton};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver, Sender, SyncSender};
use std::thread::{self, JoinHandle};
use std::time::Duration;
use tokio::runtime::Builder;
use tokio::sync::mpsc::{UnboundedReceiver, UnboundedSender};
use tokio::task::LocalSet;

/// Portal consent is a human decision (a dialog): recorded GNOME runs
/// take ~13s to approve, so 10s timed out on normal users. 60s covers
/// walking to the machine; the timeout path detaches (never joins) the
/// worker — see `create`.
const INITIALIZATION_TIMEOUT: Duration = Duration::from_secs(60);
const EVENT_POLL_TIMEOUT: Duration = Duration::from_millis(100);

enum Command {
    SetExclusive(bool),
    Release,
    Shutdown,
}

/// A synchronous adapter around the async xdg-desktop-portal/libei backend.
pub struct WaylandCapture {
    receiver: Receiver<InputEvent>,
    commands: UnboundedSender<Command>,
    worker: Option<JoinHandle<()>>,
    exclusive: bool,
}

impl WaylandCapture {
    /// Start a portal capture session and install barriers for all screen
    /// edges. Creation is synchronous so callers can cleanly fall back to
    /// evdev when no compatible portal/compositor is available.
    pub fn create(
        initial_exclusive: bool,
        capture_when_inactive: bool,
    ) -> Result<Self, PlatformError> {
        let (event_tx, receiver) = mpsc::channel();
        let (commands, command_rx) = tokio::sync::mpsc::unbounded_channel();
        let (ready_tx, ready_rx) = mpsc::sync_channel(1);

        let worker = thread::Builder::new()
            .name("thekvm-wayland-input-capture".into())
            .spawn(move || {
                wayland_worker(
                    event_tx,
                    command_rx,
                    ready_tx,
                    initial_exclusive,
                    capture_when_inactive,
                );
            })
            .map_err(|error| {
                PlatformError::Capture(format!("start Wayland capture thread: {error}"))
            })?;

        match ready_rx.recv_timeout(INITIALIZATION_TIMEOUT) {
            Ok(Ok(())) => Ok(Self {
                receiver,
                commands,
                worker: Some(worker),
                exclusive: initial_exclusive,
            }),
            Ok(Err(error)) => {
                let _ = worker.join();
                Err(PlatformError::Capture(error))
            }
            Err(mpsc::RecvTimeoutError::Timeout) => {
                // The worker is blocked awaiting the portal consent
                // dialog; joining would hang startup behind the human
                // indefinitely. Detach instead: ready_rx drops with this
                // call, so when the portal eventually answers, the
                // worker's ready send fails, it terminates the session,
                // and the thread exits on its own.
                drop(worker);
                Err(PlatformError::Capture(
                    "Wayland input capture initialization timed out waiting for portal consent"
                        .into(),
                ))
            }
            Err(mpsc::RecvTimeoutError::Disconnected) => {
                let _ = worker.join();
                Err(PlatformError::Capture(
                    "Wayland input capture worker exited during initialization".into(),
                ))
            }
        }
    }
}

impl CaptureBackend for WaylandCapture {
    fn next_event(
        &mut self,
        stop: &AtomicBool,
        exclusive: &AtomicBool,
        release: &AtomicBool,
    ) -> Result<InputEvent, PlatformError> {
        loop {
            if stop.load(Ordering::Acquire) {
                return Err(PlatformError::Capture("capture stopped".into()));
            }
            if release.swap(false, Ordering::AcqRel) {
                self.release()?;
            }
            let desired_exclusive = exclusive.load(Ordering::Acquire);
            if desired_exclusive != self.exclusive {
                self.set_exclusive(desired_exclusive)?;
            }
            match self.receiver.recv_timeout(EVENT_POLL_TIMEOUT) {
                Ok(event) => return Ok(event),
                Err(mpsc::RecvTimeoutError::Timeout) => continue,
                Err(mpsc::RecvTimeoutError::Disconnected) => {
                    return Err(PlatformError::Capture(
                        "Wayland input capture stopped".into(),
                    ));
                }
            }
        }
    }

    fn set_exclusive(&mut self, exclusive: bool) -> Result<(), PlatformError> {
        self.commands
            .send(Command::SetExclusive(exclusive))
            .map_err(|_| PlatformError::Capture("Wayland capture worker stopped".into()))?;
        self.exclusive = exclusive;
        Ok(())
    }

    fn release(&mut self) -> Result<(), PlatformError> {
        self.commands
            .send(Command::Release)
            .map_err(|_| PlatformError::Capture("Wayland capture worker stopped".into()))
    }
}

impl Drop for WaylandCapture {
    fn drop(&mut self) {
        let _ = self.commands.send(Command::Shutdown);
        if let Some(worker) = self.worker.take() {
            let _ = worker.join();
        }
    }
}

fn wayland_worker(
    event_tx: Sender<InputEvent>,
    command_rx: UnboundedReceiver<Command>,
    ready_tx: SyncSender<Result<(), String>>,
    initial_exclusive: bool,
    capture_when_inactive: bool,
) {
    let runtime = match Builder::new_current_thread().enable_all().build() {
        Ok(runtime) => runtime,
        Err(error) => {
            let _ = ready_tx.send(Err(format!("create Wayland async runtime: {error}")));
            return;
        }
    };
    let local_set = LocalSet::new();
    let result = local_set.block_on(
        &runtime,
        run_wayland_capture(
            event_tx,
            command_rx,
            ready_tx,
            initial_exclusive,
            capture_when_inactive,
        ),
    );
    if let Err(error) = result {
        tracing::debug!(%error, "Wayland/libei capture worker exited");
    }
}

async fn run_wayland_capture(
    event_tx: Sender<InputEvent>,
    mut command_rx: UnboundedReceiver<Command>,
    ready_tx: SyncSender<Result<(), String>>,
    initial_exclusive: bool,
    capture_when_inactive: bool,
) -> Result<(), String> {
    let mut capture = match InputCapture::new(Some(Backend::InputCapturePortal)).await {
        Ok(capture) => capture,
        Err(error) => {
            let message = format!("create input-capture portal session: {error}");
            let _ = ready_tx.send(Err(message.clone()));
            return Err(message);
        }
    };

    for (handle, position) in [
        (1, Position::Left),
        (2, Position::Right),
        (3, Position::Top),
        (4, Position::Bottom),
    ] {
        if let Err(error) = capture.create(handle, position).await {
            let message = format!("install {position} Wayland capture barrier: {error}");
            let _ = capture.terminate().await;
            let _ = ready_tx.send(Err(message.clone()));
            return Err(message);
        }
    }

    if ready_tx.send(Ok(())).is_err() {
        let _ = capture.terminate().await;
        return Ok(());
    }

    let mut exclusive = initial_exclusive;
    let mut accumulator = EventAccumulator::default();
    // Held keys (usage -> (pressed_at, last_repeat_at)) for repeat
    // synthesis: libei delivers pure press/release edges, so a held key
    // toward a Windows receiver would type exactly one character
    // without synthesized repeats (delay/rate follow the X11 backend's
    // 500ms/33ms convention). Held buttons ride along for the
    // stuck-hold flush on release/exit.
    let mut held_keys: std::collections::HashMap<u16, (std::time::Instant, std::time::Instant)> =
        std::collections::HashMap::new();
    let mut held_buttons: Vec<MouseButton> = Vec::new();
    let mut repeat_tick = tokio::time::interval(Duration::from_millis(50));
    let result = loop {
        tokio::select! {
            // Commands first (biased): a release/shutdown must never
            // queue behind a portal event flood.
            biased;
            command = command_rx.recv() => match command {
                Some(Command::SetExclusive(enabled)) => {
                    exclusive = enabled;
                    // Releasing a portal capture is the compositor-safe way
                    // to return control locally. The next barrier crossing
                    // can activate it again when the peer becomes available.
                    // Flush held controls first (the peer must see the ups)
                    // and tolerate release errors: a failed release must
                    // degrade, never kill the worker (and strand holds).
                    if !enabled {
                        flush_held_holds(&event_tx, &mut held_keys, &mut held_buttons);
                        if let Err(error) = capture.release().await {
                            tracing::warn!(%error, "Wayland capture release failed; continuing");
                        }
                    }
                }
                Some(Command::Release) => {
                    flush_held_holds(&event_tx, &mut held_keys, &mut held_buttons);
                    if let Err(error) = capture.release().await {
                        tracing::warn!(%error, "Wayland capture release failed; continuing");
                    }
                }
                Some(Command::Shutdown) | None => break Ok(()),
            },
            _ = repeat_tick.tick() => {
                let now = std::time::Instant::now();
                for (usage, (pressed_at, last_repeat)) in held_keys.iter_mut() {
                    if now.duration_since(*pressed_at) >= Duration::from_millis(500)
                        && now.duration_since(*last_repeat) >= Duration::from_millis(33)
                    {
                        *last_repeat = now;
                        let _ = event_tx.send(InputEvent::Key(KeyEvent {
                            usage: *usage,
                            pressed: true,
                            repeat: true,
                        }));
                    }
                }
            },
            event = capture.next() => match event {
                Some(Ok((_handle, CaptureEvent::Begin))) => {
                    if !exclusive && !capture_when_inactive {
                        if let Err(error) = capture.release().await {
                            tracing::warn!(%error, "inactive Wayland capture release failed; continuing");
                        }
                    }
                }
                Some(Ok((_handle, CaptureEvent::Input(event))))
                    if exclusive || capture_when_inactive => {
                    if let Some(event) = translate_event(event, &mut accumulator) {
                        match &event {
                            InputEvent::Key(key) => {
                                if key.pressed {
                                    held_keys
                                        .entry(key.usage)
                                        .or_insert_with(|| {
                                            (std::time::Instant::now(), std::time::Instant::now())
                                        });
                                } else {
                                    held_keys.remove(&key.usage);
                                }
                            }
                            InputEvent::MouseButton { button, pressed } => {
                                if *pressed {
                                    if !held_buttons.contains(button) {
                                        held_buttons.push(*button);
                                    }
                                } else {
                                    held_buttons.retain(|held| held != button);
                                }
                            }
                            _ => {}
                        }
                        if event_tx.send(event).is_err() {
                            break Ok(());
                        }
                    }
                }
                Some(Ok((_handle, CaptureEvent::Input(_)))) => {}
                Some(Err(error)) => break Err(format!("Wayland input capture: {error}")),
                None => break Err("Wayland input capture stream closed".into()),
            },
        }
    };
    // Never strand a hold on the peer because the backend died or
    // released mid-press: synthesize the ups before terminating.
    flush_held_holds(&event_tx, &mut held_keys, &mut held_buttons);

    if let Err(error) = capture.terminate().await {
        return result.and_then(|()| Err(format!("terminate Wayland capture: {error}")));
    }
    result
}

/// Emit synthetic releases for every key/button the portal path
/// currently holds, and clear the hold sets. Called before any portal
/// release and before worker exit: without the ups, the peer keeps the
/// key/button pressed (auto-repeat makes it endless on Windows) until
/// episode teardown.
fn flush_held_holds(
    event_tx: &Sender<InputEvent>,
    held_keys: &mut std::collections::HashMap<u16, (std::time::Instant, std::time::Instant)>,
    held_buttons: &mut Vec<MouseButton>,
) {
    let keys: Vec<u16> = held_keys.drain().map(|(usage, _)| usage).collect();
    for usage in keys {
        let _ = event_tx.send(InputEvent::Key(KeyEvent {
            usage,
            pressed: false,
            repeat: false,
        }));
    }
    for button in held_buttons.drain(..) {
        let _ = event_tx.send(InputEvent::MouseButton {
            button,
            pressed: false,
        });
    }
}

#[derive(Default)]
struct EventAccumulator {
    motion_x: f64,
    motion_y: f64,
    wheel_x: f64,
    wheel_y: f64,
}

fn translate_event(event: Event, accumulator: &mut EventAccumulator) -> Option<InputEvent> {
    match event {
        Event::Keyboard(KeyboardEvent::Key { key, state, .. }) => {
            let pressed = match state {
                0 => false,
                1 => true,
                _ => return None,
            };
            crate::evdev_capture::hid_from_evdev(key as u16).map(|usage| {
                InputEvent::Key(KeyEvent {
                    usage,
                    pressed,
                    repeat: false,
                })
            })
        }
        Event::Keyboard(KeyboardEvent::Modifiers { .. }) => None,
        Event::Pointer(PointerEvent::Motion { dx, dy, .. }) => {
            let dx = take_integer(&mut accumulator.motion_x, dx);
            let dy = take_integer(&mut accumulator.motion_y, dy);
            (dx != 0 || dy != 0).then_some(InputEvent::MouseMove { dx, dy })
        }
        Event::Pointer(PointerEvent::Button { button, state, .. }) => {
            mouse_button(button).map(|button| InputEvent::MouseButton {
                button,
                pressed: state != 0,
            })
        }
        Event::Pointer(PointerEvent::Axis { axis, value, .. }) => {
            // libei continuous axis values are logical PIXEL units, not
            // 120ths (only AxisDiscrete120 is 120ths): scale ~8px per
            // detent into 120ths and bank the fraction. Vertical sign:
            // libei/Wayland positive = scroll DOWN, SmoothWheel positive
            // = up — negate Y (X is right-positive in both). The scale
            // is a calibration constant needing on-device confirmation.
            const AXIS_120THS_PER_UNIT: f64 = 8.0;
            let value = value * AXIS_120THS_PER_UNIT;
            let (x, y) = match axis {
                0 => (0, take_integer(&mut accumulator.wheel_y, -value)),
                1 => (take_integer(&mut accumulator.wheel_x, value), 0),
                _ => return None,
            };
            (x != 0 || y != 0).then_some(InputEvent::SmoothWheel { x, y })
        }
        Event::Pointer(PointerEvent::AxisDiscrete120 { axis, value }) => {
            // Already 120ths; vertical still needs the sign flip.
            let value = f64::from(value);
            let (x, y) = match axis {
                0 => (0, take_integer(&mut accumulator.wheel_y, -value)),
                1 => (take_integer(&mut accumulator.wheel_x, value), 0),
                _ => return None,
            };
            (x != 0 || y != 0).then_some(InputEvent::SmoothWheel { x, y })
        }
    }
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

fn mouse_button(button: u32) -> Option<MouseButton> {
    Some(match button {
        input_event::BTN_LEFT => MouseButton::Left,
        input_event::BTN_RIGHT => MouseButton::Right,
        input_event::BTN_MIDDLE => MouseButton::Middle,
        input_event::BTN_BACK => MouseButton::Back,
        input_event::BTN_FORWARD => MouseButton::Forward,
        _ => return None,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn translates_libei_keyboard_and_buttons_to_hid_events() {
        let mut accumulator = EventAccumulator::default();
        assert_eq!(
            translate_event(
                Event::Keyboard(KeyboardEvent::Key {
                    time: 0,
                    key: 30,
                    state: 1,
                }),
                &mut accumulator,
            ),
            Some(InputEvent::Key(KeyEvent {
                usage: 0x04,
                pressed: true,
                repeat: false,
            }))
        );
        assert_eq!(
            translate_event(
                Event::Pointer(PointerEvent::Button {
                    time: 0,
                    button: input_event::BTN_LEFT,
                    state: 0,
                }),
                &mut accumulator,
            ),
            Some(InputEvent::MouseButton {
                button: MouseButton::Left,
                pressed: false,
            })
        );
    }

    #[test]
    fn preserves_subpixel_motion_and_scroll_until_a_wire_unit_exists() {
        let mut accumulator = EventAccumulator::default();
        assert_eq!(
            translate_event(
                Event::Pointer(PointerEvent::Motion {
                    time: 0,
                    dx: 0.5,
                    dy: -0.5,
                }),
                &mut accumulator,
            ),
            None
        );
        assert_eq!(
            translate_event(
                Event::Pointer(PointerEvent::Motion {
                    time: 0,
                    dx: 0.5,
                    dy: -0.5,
                }),
                &mut accumulator,
            ),
            Some(InputEvent::MouseMove { dx: 1, dy: -1 })
        );
        // Sub-detent touchpad motion is forwarded raw, not banked: 60
        // 120ths arrives as 60 120ths (old code truncated it to zero).
        // Sign: libei discrete POSITIVE = scroll DOWN (mutter/KWin send
        // +120 for down); wire SmoothWheel positive = up — so +60 down
        // arrives as y=-60. (The code was right; this expectation used
        // to assert the wrong sign and could never pass on Linux CI.)
        assert_eq!(
            translate_event(
                Event::Pointer(PointerEvent::AxisDiscrete120 { axis: 0, value: 60 }),
                &mut accumulator,
            ),
            Some(InputEvent::SmoothWheel { x: 0, y: -60 })
        );
        assert_eq!(
            translate_event(
                Event::Pointer(PointerEvent::AxisDiscrete120 {
                    axis: 1,
                    value: -30
                }),
                &mut accumulator,
            ),
            Some(InputEvent::SmoothWheel { x: -30, y: 0 })
        );
    }

    #[test]
    fn continuous_axis_scales_negates_y_and_banks_fractions() {
        let mut accumulator = EventAccumulator::default();
        // Continuous Axis is pixel units (positive = down for Y, right
        // for X): 1.0px at 8 120ths/px = 8 120ths, Y negated.
        assert_eq!(
            translate_event(
                Event::Pointer(PointerEvent::Axis {
                    time: 0,
                    axis: 0,
                    value: 1.0
                }),
                &mut accumulator,
            ),
            Some(InputEvent::SmoothWheel { x: 0, y: -8 })
        );
        // Sub-unit horizontal travel banks across events: 0.1px = 0.8
        // 120ths — nothing whole yet, then the second sample floors to 1.
        assert_eq!(
            translate_event(
                Event::Pointer(PointerEvent::Axis {
                    time: 0,
                    axis: 1,
                    value: 0.1
                }),
                &mut accumulator,
            ),
            None
        );
        assert_eq!(
            translate_event(
                Event::Pointer(PointerEvent::Axis {
                    time: 0,
                    axis: 1,
                    value: 0.1
                }),
                &mut accumulator,
            ),
            Some(InputEvent::SmoothWheel { x: 1, y: 0 })
        );
    }

    #[test]
    fn ignores_key_repeats_modifiers_and_unknown_buttons() {
        let mut accumulator = EventAccumulator::default();
        assert_eq!(
            translate_event(
                Event::Keyboard(KeyboardEvent::Key {
                    time: 0,
                    key: 30,
                    state: 2,
                }),
                &mut accumulator,
            ),
            None
        );
        assert_eq!(
            translate_event(
                Event::Keyboard(KeyboardEvent::Modifiers {
                    depressed: 0,
                    latched: 0,
                    locked: 0,
                    group: 0,
                }),
                &mut accumulator,
            ),
            None
        );
        assert_eq!(
            translate_event(
                Event::Pointer(PointerEvent::Button {
                    time: 0,
                    button: 0x1ff,
                    state: 1,
                }),
                &mut accumulator,
            ),
            None
        );
    }
}
