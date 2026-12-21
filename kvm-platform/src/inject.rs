//! Native input injection backends.

#[cfg(any(target_os = "linux", target_os = "freebsd"))]
mod linux_uinput {
    #[cfg(target_os = "freebsd")]
    type IoctlRequest = libc::c_ulong;
    #[cfg(not(target_os = "freebsd"))]
    type IoctlRequest = libc::Ioctl;

    use std::collections::BTreeSet;
    use std::fs::{File, OpenOptions};
    use std::io::Write;
    use std::os::fd::AsRawFd;

    use crate::PlatformError;
    use kvm_core::{HidUsage, InputEvent, KeyEvent, MouseButton};

    const EV_SYN: u16 = 0x00;
    const EV_KEY: u16 = 0x01;
    const EV_REL: u16 = 0x02;
    const SYN_REPORT: i32 = 0;
    const REL_X: u16 = 0x00;
    const REL_Y: u16 = 0x01;
    const REL_HWHEEL: u16 = 0x06;
    const REL_WHEEL: u16 = 0x08;
    const REL_WHEEL_HI_RES: u16 = 0x0b;
    const REL_HWHEEL_HI_RES: u16 = 0x0c;
    const BTN_LEFT: u16 = 0x110;
    const BTN_RIGHT: u16 = 0x111;
    const BTN_MIDDLE: u16 = 0x112;
    const BTN_SIDE: u16 = 0x113;
    const BTN_EXTRA: u16 = 0x114;

    /// Minimum spacing between a button release and the next press of the
    /// same button on the receiver's uinput mouse.
    ///
    /// Xorg/wayland libinput applies button-debounce filtering to virtual
    /// mice (libinput 1.25 on Ubuntu 24.04 still does; only 1.29.2+ excludes
    /// virtual devices). Touchpad tap-to-click with tap-and-drag emits the
    /// release of tap N immediately followed by the press of tap N+1 — zero
    /// gap — and libinput's bounce filter merges that release+press pair
    /// into one long press. The user sees the first double-click work and
    /// every later one disappear. Separating the pair by a few tens of ms
    /// keeps both clicks while staying far below the 400 ms double-click
    /// window (physical tap holds are ~180 ms).
    const RELEASE_PRESS_GUARD: std::time::Duration = std::time::Duration::from_millis(50);

    /// Remaining wait needed before emitting a press that follows a release
    /// of the same button. Pure so the debounce guard is unit-tested.
    fn release_press_guard_wait(since_release: std::time::Duration) -> Option<std::time::Duration> {
        RELEASE_PRESS_GUARD
            .checked_sub(since_release)
            .filter(|wait| !wait.is_zero())
    }

    const UI_SET_EVBIT: IoctlRequest = 0x4004_5564;
    const UI_SET_KEYBIT: IoctlRequest = 0x4004_5565;
    const UI_SET_RELBIT: IoctlRequest = 0x4004_5566;
    const UI_DEV_SETUP: IoctlRequest = 0x405c_5503;
    const UI_DEV_CREATE: IoctlRequest = 0x5501;
    const UI_DEV_DESTROY: IoctlRequest = 0x5502;

    fn ioctl_value(file: &File, request: IoctlRequest, value: i32) -> Result<(), PlatformError> {
        let result = unsafe { libc::ioctl(file.as_raw_fd(), request, value) };
        if result < 0 {
            return Err(PlatformError::Uinput(format!(
                "ioctl {request:#x}({value}) failed: {}",
                std::io::Error::last_os_error()
            )));
        }
        Ok(())
    }

    fn ioctl_ptr(
        file: &File,
        request: IoctlRequest,
        value: *const libc::c_void,
    ) -> Result<(), PlatformError> {
        let result = unsafe { libc::ioctl(file.as_raw_fd(), request, value) };
        if result < 0 {
            return Err(PlatformError::Uinput(format!(
                "ioctl {request:#x} failed: {}",
                std::io::Error::last_os_error()
            )));
        }
        Ok(())
    }

    /// `struct uinput_setup`: input_id (8 bytes), name[80], ff_effects_max.
    fn setup_bytes(name: &str) -> [u8; 92] {
        let mut bytes = [0u8; 92];
        bytes[0..2].copy_from_slice(&0x03u16.to_ne_bytes()); // BUS_USB
        bytes[2..4].copy_from_slice(&0x1u16.to_ne_bytes());
        bytes[4..6].copy_from_slice(&0x1u16.to_ne_bytes());
        bytes[6..8].copy_from_slice(&0x1u16.to_ne_bytes());
        let name = name.as_bytes();
        let length = name.len().min(79);
        bytes[8..8 + length].copy_from_slice(&name[..length]);
        bytes
    }

    fn event_bytes(event_type: u16, code: u16, value: i32) -> [u8; 24] {
        let mut bytes = [0u8; 24];
        bytes[16..18].copy_from_slice(&event_type.to_ne_bytes());
        bytes[18..20].copy_from_slice(&code.to_ne_bytes());
        bytes[20..24].copy_from_slice(&value.to_ne_bytes());
        bytes
    }

    /// Convert one scalar from a typed string to the X11 keysym that
    /// produces it. Control characters with keysyms (Return/Tab/Backspace)
    /// map to those; CR is skipped because CRLF text would otherwise emit
    /// two Returns.
    fn x11_keysym_for_char(ch: char) -> Option<u32> {
        match ch {
            '\r' => None,
            '\n' => Some(0xFF0D),
            '\t' => Some(0xFF09),
            '\u{8}' => Some(0xFF08),
            _ => {
                let codepoint = ch as u32;
                Some(if codepoint < 0x100 {
                    codepoint
                } else {
                    0x0100_0000 | codepoint
                })
            }
        }
    }

    /// How long a scratch-keycode remap stays in place after its key
    /// event is sent. The X server delivers only the keycode; the focused
    /// client translates it to a keysym when its event loop runs. Holding
    /// the map for this long lets that translation happen before the next
    /// remap (or the restore) can change what the keycode means.
    const X11_SCRATCH_SETTLE_MS: u64 = 45;

    /// Build lookup tables from the server's current keyboard mapping for
    /// one layout group (group columns are two levels per group: base and
    /// Shift). Returns (unshifted, shifted, Shift keycode, scratch keycode).
    /// Pure so the key planning is unit-tested on any platform.
    fn x11_build_key_lookup(
        keysyms: &[u32],
        per_keycode: usize,
        min_keycode: u8,
        max_keycode: u8,
        active_group: usize,
    ) -> (
        std::collections::HashMap<u32, u8>,
        std::collections::HashMap<u32, u8>,
        Option<u8>,
        u8,
    ) {
        let mut unshifted = std::collections::HashMap::new();
        let mut shifted = std::collections::HashMap::new();
        let mut shift_keycode = None;
        let mut scratch_keycode = None;
        if per_keycode == 0 {
            return (unshifted, shifted, shift_keycode, 250);
        }
        let level_base = if active_group * 2 < per_keycode {
            active_group * 2
        } else {
            0
        };
        let keycodes = min_keycode..=max_keycode;
        for keycode in keycodes {
            let offset = usize::from(keycode - min_keycode) * per_keycode;
            let Some(slice) = keysyms.get(offset..offset + per_keycode) else {
                continue;
            };
            if slice.iter().all(|sym| *sym == 0) {
                if scratch_keycode.is_none() && keycode >= 200 {
                    scratch_keycode = Some(keycode);
                }
                continue;
            }
            let base_sym = slice.get(level_base).copied().unwrap_or(0);
            let shift_sym = slice.get(level_base + 1).copied().unwrap_or(0);
            if base_sym == 0xFFE1 && shift_keycode.is_none() {
                shift_keycode = Some(keycode);
            }
            if base_sym != 0 {
                unshifted.entry(base_sym).or_insert(keycode);
            }
            if shift_sym != 0 && shift_sym != base_sym {
                shifted.entry(shift_sym).or_insert(keycode);
            }
        }
        // Keycode 250 is the conventional spare on PC layouts; prefer an
        // all-NoSymbol keycode so a temporary remap never shadows a real
        // key. If the layout has no spare in the high range, reuse 250
        // (its original mapping is saved and restored regardless).
        let scratch_keycode = scratch_keycode
            .or_else(|| ((200..=255).contains(&250) && min_keycode <= 250 && max_keycode >= 250).then_some(250))
            .or_else(|| {
                (min_keycode..=max_keycode).rev().find(|keycode| {
                    let offset = usize::from(*keycode - min_keycode) * per_keycode;
                    keysyms
                        .get(offset..offset + per_keycode)
                        .is_some_and(|slice| slice.iter().all(|sym| *sym == 0))
                })
            })
            .unwrap_or(max_keycode);
        (unshifted, shifted, shift_keycode, scratch_keycode)
    }

    #[cfg(target_os = "linux")]
    fn x11_fake_key(
        connection: &x11rb::rust_connection::RustConnection,
        keycode: u8,
        pressed: bool,
    ) -> Result<(), PlatformError> {
        use x11rb::protocol::xtest::fake_input;
        let event_type = if pressed { 2 } else { 3 };
        fake_input(connection, event_type, keycode, 0, 0, 0, 0, 0)
            .map_err(|error| PlatformError::Uinput(format!("X11 key event: {error}")))?
            .check()
            .map_err(|error| PlatformError::Uinput(format!("X11 key event: {error}")))
    }

    #[cfg(target_os = "linux")]
    fn x11_type_text(
        connection: &x11rb::rust_connection::RustConnection,
        text: &str,
    ) -> Result<(), PlatformError> {
        use x11rb::connection::Connection;
        use x11rb::protocol::xkb::{ConnectionExt as XkbConnectionExt, ID};
        use x11rb::protocol::xproto::ConnectionExt as Xproto;

        let (min_keycode, max_keycode) = {
            let setup = connection.setup();
            (setup.min_keycode, setup.max_keycode)
        };
        let count = (u16::from(max_keycode) - u16::from(min_keycode) + 1).min(255) as u8;
        let mapping = connection
            .get_keyboard_mapping(min_keycode, count)
            .map_err(|error| PlatformError::Uinput(format!("X11 keymap query: {error}")))?
            .reply()
            .map_err(|error| PlatformError::Uinput(format!("X11 keymap reply: {error}")))?;
        let per_keycode = usize::from(mapping.keysyms_per_keycode);
        if per_keycode == 0 {
            return Err(PlatformError::Uinput("X11 keymap has zero keysyms per keycode".into()));
        }

        // Active XKB group + Caps Lock state: typing the user's text must
        // not flip case or use the wrong layout group.
        let mut active_group = 0usize;
        let mut caps_lock = false;
        if let Ok(cookie) = connection.xkb_use_extension(1, 0) {
            if cookie.reply().is_ok() {
                if let Ok(cookie) = connection.xkb_get_state(u16::from(ID::USE_CORE_KBD)) {
                    if let Ok(state) = cookie.reply() {
                        active_group = usize::from(u8::from(state.group)).min(3);
                        caps_lock = (u16::from(state.locked_mods) & 0x02) != 0;
                    }
                }
            }
        }

        let (unshifted, shifted, shift_keycode, scratch_keycode) = x11_build_key_lookup(
            &mapping.keysyms,
            per_keycode,
            min_keycode,
            max_keycode,
            active_group,
        );
        let scratch_slice = {
            let offset = usize::from(scratch_keycode.saturating_sub(min_keycode)) * per_keycode;
            mapping
                .keysyms
                .get(offset..offset + per_keycode)
                .map(|slice| slice.to_vec())
        };

        let mut shift_held = false;
        let mut scratch_dirty = false;
        let mut scratch_settle_pending = false;
        let mut scratch_err: Option<PlatformError> = None;

        let typing: Result<(), PlatformError> = (|| {
            for ch in text.chars() {
                let Some(keysym) = x11_keysym_for_char(ch) else {
                    continue;
                };
                let direct = unshifted
                    .get(&keysym)
                    .copied()
                    .map(|keycode| (keycode, false))
                    .or_else(|| {
                        shift_keycode.and_then(|_| {
                            shifted.get(&keysym).copied().map(|keycode| (keycode, true))
                        })
                    });
                if let Some((keycode, needs_shift)) = direct {
                    if scratch_settle_pending {
                        std::thread::sleep(std::time::Duration::from_millis(
                            X11_SCRATCH_SETTLE_MS,
                        ));
                        scratch_settle_pending = false;
                    }
                    // Caps Lock inverts Shift for alphabetic keysyms.
                    let alpha = (0x41..=0x5A).contains(&keysym)
                        || (0x61..=0x7A).contains(&keysym)
                        || ((0xC0..=0xFF).contains(&keysym)
                            && keysym != 0xD7
                            && keysym != 0xF7);
                    let effective_shift = needs_shift ^ (caps_lock && alpha);
                    if effective_shift != shift_held {
                        if let Some(shift_code) = shift_keycode {
                            x11_fake_key(connection, shift_code, effective_shift)?;
                            shift_held = effective_shift;
                        }
                    }
                    x11_fake_key(connection, keycode, true)?;
                    if let Err(error) = x11_fake_key(connection, keycode, false) {
                        let _ = x11_fake_key(connection, keycode, false);
                        return Err(error);
                    }
                    continue;
                }

                // Character not present in the active layout: fall back to
                // a temporary scratch-keycode remap, with a settle delay
                // before and after so the focused client translates its
                // keycode while the keysym is still mapped.
                if scratch_settle_pending {
                    std::thread::sleep(std::time::Duration::from_millis(
                        X11_SCRATCH_SETTLE_MS,
                    ));
                    scratch_settle_pending = false;
                }
                if shift_held {
                    if let Some(shift_code) = shift_keycode {
                        x11_fake_key(connection, shift_code, false)?;
                    }
                    shift_held = false;
                }
                let fill = vec![keysym; per_keycode];
                connection
                    .change_keyboard_mapping(
                        1,
                        scratch_keycode,
                        per_keycode as u8,
                        &fill,
                    )
                    .map_err(|error| PlatformError::Uinput(format!("X11 keymap change: {error}")))?;
                scratch_dirty = true;
                connection
                    .flush()
                    .map_err(|error| PlatformError::Uinput(format!("X11 flush: {error}")))?;
                connection
                    .get_input_focus()
                    .map_err(|error| PlatformError::Uinput(format!("X11 sync: {error}")))?
                    .reply()
                    .map_err(|error| PlatformError::Uinput(format!("X11 sync reply: {error}")))?;
                x11_fake_key(connection, scratch_keycode, true)?;
                if let Err(error) = x11_fake_key(connection, scratch_keycode, false) {
                    let _ = x11_fake_key(connection, scratch_keycode, false);
                    return Err(error);
                }
                connection
                    .flush()
                    .map_err(|error| PlatformError::Uinput(format!("X11 flush: {error}")))?;
                scratch_settle_pending = true;
            }
            if shift_held {
                if let Some(shift_code) = shift_keycode {
                    x11_fake_key(connection, shift_code, false)?;
                }
            }
            if scratch_settle_pending {
                std::thread::sleep(std::time::Duration::from_millis(X11_SCRATCH_SETTLE_MS));
            }
            if scratch_dirty {
                if let Some(original) = scratch_slice.as_deref() {
                    connection
                        .change_keyboard_mapping(
                            1,
                            scratch_keycode,
                            per_keycode as u8,
                            original,
                        )
                        .map_err(|error| {
                            PlatformError::Uinput(format!("X11 keymap restore: {error}"))
                        })?;
                }
                connection
                    .flush()
                    .map_err(|error| PlatformError::Uinput(format!("X11 flush: {error}")))?;
                if let Ok(cookie) = connection.get_input_focus() {
                    if let Err(error) = cookie.reply() {
                        scratch_err = Some(PlatformError::Uinput(format!(
                            "X11 restore sync reply: {error}"
                        )));
                    }
                }
            }
            Ok(())
        })();

        // Best-effort cleanup if typing failed mid-way.
        if typing.is_err() {
            if shift_held {
                if let Some(shift_code) = shift_keycode {
                    let _ = x11_fake_key(connection, shift_code, false);
                }
            }
            if scratch_dirty {
                if let Some(original) = scratch_slice.as_deref() {
                    let _ = connection.change_keyboard_mapping(
                        1,
                        scratch_keycode,
                        per_keycode as u8,
                        original,
                    );
                    let _ = connection.flush();
                }
            }
        }
        match typing {
            Ok(()) => scratch_err.map_or(Ok(()), Err),
            Err(error) => Err(error),
        }
    }

    struct RawUinputDevice {
        mouse: File,
        keyboard: File,
        pressed_keys: BTreeSet<u16>,
        pressed_buttons: BTreeSet<u16>,
        mouse_created: bool,
        keyboard_created: bool,
        /// Banked 120ths per scroll axis for the legacy detent axis: a
        /// hi-res-only stack scrolls from HI_RES alone, but a legacy-only
        /// stack (no HI_RES support) would see nothing but zeroes for
        /// sub-detent touchpad motion — the debt turns it into whole
        /// detents instead of dropping it.
        wheel_debt_x: i32,
        wheel_debt_y: i32,
        /// Lazily created virtual touchscreen for native pinch gestures
        /// (see UinputTouch): None until the first pinch, and back to
        /// None if the device ever fails mid-gesture (recreated next
        /// gesture). Never touches key/button/wheel state.
        touch: Option<UinputTouch>,
        /// Last good touch anchor (gesture-start cursor): reused when a
        /// mid-life anchor query fails, so one X hiccup never teleports
        /// the contacts to a corner.
        touch_anchor: (i32, i32),
        /// The touch-unavailable journal line fires once per process,
        /// never per event (every later pinch degrades silently).
        touch_warned: bool,
        /// Last button release (uinput code, instant): a same-button press
        /// arriving inside libinput's debounce window is spaced out by
        /// RELEASE_PRESS_GUARD so libinput cannot merge two clicks into one.
        last_button_release: Option<(u16, std::time::Instant)>,
    }

    static SHARED_UINPUT: std::sync::OnceLock<std::sync::Mutex<Option<RawUinputDevice>>> =
        std::sync::OnceLock::new();

    fn shared_uinput_slot() -> &'static std::sync::Mutex<Option<RawUinputDevice>> {
        SHARED_UINPUT.get_or_init(|| std::sync::Mutex::new(None))
    }

    pub struct UinputDevice;

    impl UinputDevice {
        pub fn create() -> Result<Self, PlatformError> {
            let mut slot = shared_uinput_slot()
                .lock()
                .map_err(|_| PlatformError::Uinput("uinput lock poisoned".into()))?;
            if slot.is_none() {
                *slot = Some(RawUinputDevice::create()?);
            } else if let Some(dev) = slot.as_mut() {
                let _ = dev.release_all();
            }
            Ok(Self)
        }

        pub fn send(&mut self, event: InputEvent) -> Result<(), PlatformError> {
            let mut slot = shared_uinput_slot()
                .lock()
                .map_err(|_| PlatformError::Uinput("uinput lock poisoned".into()))?;
            if slot.is_none() {
                *slot = Some(RawUinputDevice::create()?);
            }
            let result = slot.as_mut().expect("just initialized").send(event);
            if result.is_err() {
                *slot = None;
            }
            result
        }

        /// Place the visible cursor at an exact screen point through the
        /// kernel-level absolute pointer, bypassing every libinput
        /// acceleration profile. Returns false when the device is
        /// unavailable so the caller can fall back to relative motion.
        pub fn place_absolute(&mut self, x: u32, y: u32, width: u32, height: u32) -> bool {
            place_cursor_uinput(x, y, width, height).is_ok()
        }

        pub fn send_text(
            &mut self,
            text: &str,
            paste: bool,
            display: Option<&str>,
        ) -> Result<(), PlatformError> {
            let mut slot = shared_uinput_slot()
                .lock()
                .map_err(|_| PlatformError::Uinput("uinput lock poisoned".into()))?;
            if slot.is_none() {
                *slot = Some(RawUinputDevice::create()?);
            }
            // A text failure (no X session, clipboard unavailable) does NOT
            // mean the uinput devices are dead — keep them for pointer/keys.
            slot.as_mut()
                .expect("just initialized")
                .send_text(text, paste, display)
        }

        pub fn inject_pinch(&mut self, delta: i32, display: Option<&str>) -> bool {
            let Ok(mut slot) = shared_uinput_slot().lock() else {
                return false;
            };
            if slot.is_none() {
                *slot = RawUinputDevice::create().ok();
            }
            slot.as_mut()
                .map(|dev| dev.inject_pinch(delta, display))
                .unwrap_or(false)
        }

        pub fn end_pinch(&mut self) {
            if let Ok(mut slot) = shared_uinput_slot().lock() {
                if let Some(dev) = slot.as_mut() {
                    dev.end_pinch();
                }
            }
        }

        pub fn key_pressed(&self, usage: HidUsage) -> bool {
            shared_uinput_slot()
                .lock()
                .ok()
                .and_then(|slot| slot.as_ref().map(|dev| dev.key_pressed(usage)))
                .unwrap_or(false)
        }

        pub fn release_all(&mut self) -> Result<(), PlatformError> {
            let Ok(mut slot) = shared_uinput_slot().lock() else {
                return Ok(());
            };
            if let Some(dev) = slot.as_mut() {
                dev.release_all()
            } else {
                Ok(())
            }
        }
    }

    impl Drop for UinputDevice {
        fn drop(&mut self) {
            let _ = self.release_all();
        }
    }

    /// Bank one smooth-scroll axis (120ths): returns the whole detents to
    /// emit on the legacy axis plus the new banked remainder. The bank is
    /// NET accumulation, never dropped on reversal: trackpad sensors
    /// jitter sign under a slow finger, and dropping the bank on every
    /// micro-flip starves legacy stacks forever (Mint never scrolls while
    /// Windows, driven natively, scrolls fine). A deliberate reversal
    /// simply spends the bank back down — the honest physics every OS
    /// accumulator uses — instead of eating the first detent.
    fn bank_smooth_debt(debt: i32, delta: i32) -> (i32, i32) {
        // A zero axis carries no information and never touches the bank.
        if delta == 0 {
            return (0, debt);
        }
        let debt = debt.saturating_add(delta);
        let detents = debt / 120;
        (detents, debt - detents.saturating_mul(120))
    }

    impl RawUinputDevice {
        pub fn create() -> Result<Self, PlatformError> {
            let open = || {
                OpenOptions::new()
                    .read(true)
                    .write(true)
                    .open("/dev/uinput")
                    .map_err(|e| PlatformError::Uinput(format!("open /dev/uinput: {e}")))
            };
            let mouse = open()?;
            let keyboard = open()?;

            for event_type in [EV_KEY, EV_REL, EV_SYN] {
                ioctl_value(&mouse, UI_SET_EVBIT, event_type as i32)?;
            }
            for relative in [
                REL_X,
                REL_Y,
                REL_WHEEL,
                REL_HWHEEL,
                REL_WHEEL_HI_RES,
                REL_HWHEEL_HI_RES,
            ] {
                ioctl_value(&mouse, UI_SET_RELBIT, relative as i32)?;
            }
            for button in [BTN_LEFT, BTN_RIGHT, BTN_MIDDLE, BTN_SIDE, BTN_EXTRA] {
                ioctl_value(&mouse, UI_SET_KEYBIT, button as i32)?;
            }

            for event_type in [EV_KEY, EV_SYN] {
                ioctl_value(&keyboard, UI_SET_EVBIT, event_type as i32)?;
            }
            // Advertise the complete standard evdev key range. The actual
            // input is restricted by hid_to_evdev below.
            for code in 1..=0x2ffu16 {
                ioctl_value(&keyboard, UI_SET_KEYBIT, code as i32)?;
            }

            let mouse_setup = setup_bytes("TheKVM Virtual Mouse");
            ioctl_ptr(&mouse, UI_DEV_SETUP, mouse_setup.as_ptr().cast())?;
            let keyboard_setup = setup_bytes("TheKVM Virtual Keyboard");
            ioctl_ptr(&keyboard, UI_DEV_SETUP, keyboard_setup.as_ptr().cast())?;
            ioctl_value(&mouse, UI_DEV_CREATE, 0)?;
            let mouse_created = true;
            if let Err(error) = ioctl_value(&keyboard, UI_DEV_CREATE, 0) {
                unsafe { libc::ioctl(mouse.as_raw_fd(), UI_DEV_DESTROY) };
                return Err(error);
            }
            // Pre-warm the process-wide absolute warp device alongside
            // the relative mouse/keyboard so udev/libinput discovers all
            // three before the first crossing arrives.
            prewarm_abs_pointer();

            // udev/logind enumeration is asynchronous. This small delay makes
            // the first event reliable on greeters during early boot.
            std::thread::sleep(std::time::Duration::from_millis(50));
            Ok(Self {
                mouse,
                keyboard,
                pressed_keys: BTreeSet::new(),
                pressed_buttons: BTreeSet::new(),
                mouse_created,
                keyboard_created: true,
                wheel_debt_x: 0,
                wheel_debt_y: 0,
                touch: None,
                touch_anchor: (0, 0),
                touch_warned: false,
                last_button_release: None,
            })
        }

        fn emit(file: &mut File, event_type: u16, code: u16, value: i32) -> std::io::Result<()> {
            file.write_all(&event_bytes(event_type, code, value))?;
            file.write_all(&event_bytes(EV_SYN, 0, SYN_REPORT))
        }

        fn emit_batch(file: &mut File, events: &[(u16, u16, i32)]) -> std::io::Result<()> {
            if events.is_empty() {
                return Ok(());
            }
            let mut buf = Vec::with_capacity((events.len() + 1) * 24);
            for &(event_type, code, value) in events {
                buf.extend_from_slice(&event_bytes(event_type, code, value));
            }
            buf.extend_from_slice(&event_bytes(EV_SYN, 0, SYN_REPORT));
            file.write_all(&buf)
        }

        pub fn send(&mut self, event: InputEvent) -> Result<(), PlatformError> {
            match event {
                InputEvent::MouseMove { dx, dy } => {
                    let mut batch = Vec::with_capacity(2);
                    if dx != 0 {
                        batch.push((EV_REL, REL_X, dx));
                    }
                    if dy != 0 {
                        batch.push((EV_REL, REL_Y, dy));
                    }
                    Self::emit_batch(&mut self.mouse, &batch).map_err(io_error)?;
                }
                InputEvent::MouseButton { button, pressed } => {
                    let code = button_code(button);
                    // Always emit the transition (mirrors the sender,
                    // which forwards every press/release): de-duplicating
                    // against held state here deterministically EATS the
                    // second press of a double-click whenever a release
                    // was lost upstream — the user sees one click.
                    // StateSync/release_all heals any divergence at
                    // episode boundaries, which is where a phantom edge
                    // would otherwise come from.
                    if pressed {
                        if let Some((last_code, released_at)) = self.last_button_release {
                            if last_code == code {
                                if let Some(wait) =
                                    release_press_guard_wait(released_at.elapsed())
                                {
                                    std::thread::sleep(wait);
                                }
                            }
                        }
                        self.last_button_release = None;
                    } else {
                        self.last_button_release = Some((code, std::time::Instant::now()));
                    }
                    Self::emit(&mut self.mouse, EV_KEY, code, i32::from(pressed))
                        .map_err(io_error)?;
                    if pressed {
                        self.pressed_buttons.insert(code);
                    } else {
                        self.pressed_buttons.remove(&code);
                    }
                }
                InputEvent::Wheel(delta) => {
                    // Detent wheel dual-reports legacy + hi-res in a single
                    // SYN_REPORT frame, exactly like real high-resolution
                    // hardware: modern stacks (libinput) consume the hi-res
                    // axis, legacy-only stacks consume the detent.
                    let mut batch = Vec::with_capacity(4);
                    if delta.y != 0 {
                        batch.push((EV_REL, REL_WHEEL, i32::from(delta.y)));
                        batch.push((
                            EV_REL,
                            REL_WHEEL_HI_RES,
                            i32::from(delta.y).saturating_mul(120),
                        ));
                    }
                    if delta.x != 0 {
                        batch.push((EV_REL, REL_HWHEEL, i32::from(delta.x)));
                        batch.push((
                            EV_REL,
                            REL_HWHEEL_HI_RES,
                            i32::from(delta.x).saturating_mul(120),
                        ));
                    }
                    Self::emit_batch(&mut self.mouse, &batch).map_err(io_error)?;
                }
                InputEvent::SmoothWheel { x, y } => {
                    // Touchpad smooth scroll in 120ths: hi-res always, plus
                    // whole detents from the banked debt in the SAME
                    // SYN_REPORT frame for stacks without hi-res support.
                    let mut batch = Vec::with_capacity(4);
                    if y != 0 {
                        let (detents, debt) = bank_smooth_debt(self.wheel_debt_y, y);
                        self.wheel_debt_y = debt;
                        if detents != 0 {
                            batch.push((EV_REL, REL_WHEEL, detents));
                        }
                        batch.push((EV_REL, REL_WHEEL_HI_RES, y));
                    }
                    if x != 0 {
                        let (detents, debt) = bank_smooth_debt(self.wheel_debt_x, x);
                        self.wheel_debt_x = debt;
                        if detents != 0 {
                            batch.push((EV_REL, REL_HWHEEL, detents));
                        }
                        batch.push((EV_REL, REL_HWHEEL_HI_RES, x));
                    }
                    Self::emit_batch(&mut self.mouse, &batch).map_err(io_error)?;
                }
                InputEvent::Key(KeyEvent { usage, pressed, .. }) => {
                    // Log-and-drop unknown usages: one exotic key (macro,
                    // Fn layer) must never tear down the whole receiver
                    // session. Capture-side already drops usages it does
                    // not know; the receiver is now symmetric.
                    let Some(code) = hid_to_evdev(usage) else {
                        tracing::warn!(
                            usage = format!("{usage:#x}"),
                            "dropping unsupported HID keyboard usage at Linux injector"
                        );
                        return Ok(());
                    };
                    if pressed && self.pressed_keys.contains(&code) {
                        // Typematic repeat on an already-held key: the X
                        // server auto-repeats held keys natively (proven
                        // live), so re-injecting would double every held
                        // char. Skip; the hold (and its native repeat)
                        // continues uninterrupted.
                        return Ok(());
                    }
                    Self::emit(&mut self.keyboard, EV_KEY, code, i32::from(pressed))
                        .map_err(io_error)?;
                    if pressed {
                        self.pressed_keys.insert(code);
                    } else {
                        self.pressed_keys.remove(&code);
                    }
                }
                // Pinch gestures never reach this injector: capable senders
                // keep them native per-OS, and the daemon expands them for
                // legacy peers before sending. Drop defensively.
                InputEvent::Pinch { .. } | InputEvent::PinchEnd => {}
            }
            Ok(())
        }

        /// Inject arbitrary Unicode text from a controller-only client.
        /// `paste = true` stages the text on the clipboard and sends Ctrl+V
        /// through the uinput keyboard. Otherwise (default) each character is
        /// typed for real on X11 by temporarily remapping a scratch keycode
        /// to its Unicode keysym and faking a press/release with XTest.
        pub fn send_text(
            &mut self,
            text: &str,
            paste: bool,
            display: Option<&str>,
        ) -> Result<(), PlatformError> {
            if paste || !cfg!(target_os = "linux") {
                // arboard reads process env only; a headless system
                // service has no DISPLAY, so thread the session display
                // in before creating the clipboard (callers serialise
                // through the shared uinput slot lock).
                #[cfg(target_os = "linux")]
                if std::env::var("DISPLAY").map(|v| v.trim().is_empty()).unwrap_or(true) {
                    if let Some(name) = display {
                        std::env::set_var("DISPLAY", name);
                    }
                }
                let mut clipboard = crate::clipboard::SystemClipboard::create()?;
                clipboard.set_text(text.to_owned())?;
                for (usage, down) in [
                    (0xE0u16, true),
                    (0x1Au16, true),
                    (0x1Au16, false),
                    (0xE0u16, false),
                ] {
                    self.send(InputEvent::Key(KeyEvent {
                        usage,
                        pressed: down,
                        repeat: false,
                    }))?;
                }
                return Ok(());
            }

            #[cfg(target_os = "linux")]
            {
                // Typing uses XTEST with the keyboard's EXISTING keysyms
                // wherever the active layout already provides the character
                // (Shift toggled for the shifted level). The old path
                // remapped a single scratch keycode (250) per character and
                // sent press+release immediately. X11 delivers only the
                // keycode to the focused client, and the client looks up
                // the keysym later when its event loop drains the queue —
                // so fast remaps typed whatever keysym keycode 250 held by
                // the time the app read the event ("destroy" became
                // "dsrryeedd"). Existing keycodes are immutable mapping-wise
                // and always translate exactly. Only characters absent from
                // the layout fall back to a scratch remap, held for a
                // settle delay so the client can translate before the next
                // remap/restore.
                static SEND_LOCK: std::sync::OnceLock<std::sync::Mutex<()>> =
                    std::sync::OnceLock::new();
                let _send_guard = SEND_LOCK
                    .get_or_init(|| std::sync::Mutex::new(()))
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner());

                // A headless daemon has no $DISPLAY, so connect(None) alone
                // always fails there. Try the session display published by
                // the UI sidecar (the xhost localuser grant authorizes it).
                let connected = match x11rb::connect(None) {
                    Ok(connection) => Ok(connection),
                    Err(first) => {
                        // Session sidecar display first, then the stock
                        // ":0" (parity with the entry-warp path): seeding
                        // XAUTHORITY is the daemon's job, done per text.
                        let mut last_err = first;
                        let mut established = None;
                        for name in [display, Some(":0")] {
                            if let Some(name) = name {
                                match x11rb::connect(Some(name)) {
                                    Ok(connection) => {
                                        established = Some(connection);
                                        break;
                                    }
                                    Err(error) => last_err = error,
                                }
                            }
                        }
                        match established {
                            Some(connection) => Ok(connection),
                            None => Err(last_err),
                        }
                    }
                };
                // Wayland (or no reachable X server) has no keymap to remap.
                // Fall back to clipboard + Ctrl+V there so text still lands.
                let (connection, _) = match connected {
                    Ok(connection) => connection,
                    Err(_) => {
                        if let Some(name) = display {
                            if std::env::var("DISPLAY")
                                .map(|v| v.trim().is_empty())
                                .unwrap_or(true)
                            {
                                std::env::set_var("DISPLAY", name);
                            }
                        }
                        let mut clipboard = crate::clipboard::SystemClipboard::create()?;
                        clipboard.set_text(text.to_owned())?;
                        for (usage, down) in [
                            (0xE0u16, true),
                            (0x1Au16, true),
                            (0x1Au16, false),
                            (0xE0u16, false),
                        ] {
                            self.send(InputEvent::Key(KeyEvent {
                                usage,
                                pressed: down,
                                repeat: false,
                            }))?;
                        }
                        return Ok(());
                    }
                };
                x11_type_text(&connection, text)
            }
            #[cfg(not(target_os = "linux"))]
            {
                unreachable!()
            }
        }

        /// Render one inbound pinch delta as a native two-finger touch
        /// gesture (see UinputTouch). ONLY used when the receiver opts in
        /// via `THEKVM_LINUX_PINCH_VIEWPORT=1`; the default rendering is
        /// Ctrl+wheel page zoom everywhere (that is what browsers,
        /// Firefox included, zoom reliably under X11 - see PINCH-ZOOM/
        /// README.md). `display` names the session X server for the
        /// anchor/dims query. Returns true when the event was consumed;
        /// false when the touch path is unavailable or disabled, which
        /// lets the caller render the default page zoom instead.
        /// Linux only: x11rb (anchor/dims) is a Linux-only dependency —
        /// elsewhere this is always false and the caller keeps its legacy
        /// rendering.
        #[cfg(target_os = "linux")]
        pub fn inject_pinch(&mut self, delta: i32, display: Option<&str>) -> bool {
            // Native touch is strictly opt-in (see the doc comment):
            // everywhere else falls through to the Ctrl+wheel page-zoom
            // rendering, which is what browsers - Firefox included - zoom
            // reliably under X11.
            if std::env::var("THEKVM_LINUX_PINCH_VIEWPORT").as_deref() != Ok("1") {
                return false;
            }
            if self.touch.is_none() {
                let Some(((cx, cy), (width, height))) = session_touch_anchor(display) else {
                    self.warn_touch_once("no session cursor/dims for the touch anchor");
                    return false;
                };
                match UinputTouch::create(width, height) {
                    Ok(touch) => {
                        tracing::info!(
                            "touchscreen pinch channel armed (native gesture zoom: browsers zoom, others ignore, never page zoom)"
                        );
                        self.touch_anchor = (cx, cy);
                        self.touch = Some(touch);
                    }
                    Err(error) => {
                        self.warn_touch_once(format!("touchscreen unavailable ({error})"));
                        return false;
                    }
                }
            }
            let Some(touch) = self.touch.as_mut() else {
                return false;
            };
            // Fresh anchor per gesture (zoom-to-cursor like the touch
            // path); a failed mid-life query reuses the last good one.
            if !touch.down {
                #[cfg(target_os = "linux")]
                if let Some(((cx, cy), _)) = session_touch_anchor(display) {
                    self.touch_anchor = (cx, cy);
                }
            }
            let anchor = self.touch_anchor;
            match touch.pinch(anchor, delta) {
                Ok(()) => true,
                Err(error) => {
                    self.warn_touch_once(format!("touchscreen frame failed ({error})"));
                    // Drop the broken device: the next gesture recreates
                    // it instead of failing forever on a dead fd.
                    self.touch = None;
                    false
                }
            }
        }

        /// Touch gestures are unavailable here: the caller keeps its
        /// legacy rendering (today: page zoom, exactly as before).
        #[cfg(not(target_os = "linux"))]
        pub fn inject_pinch(&mut self, _delta: i32, _display: Option<&str>) -> bool {
            false
        }

        /// Lift pinch contacts (PinchEnd, session teardown via
        /// release_all below). Idempotent: no gesture, no-op.
        pub fn end_pinch(&mut self) {
            if let Some(touch) = self.touch.as_mut() {
                touch.lift();
            }
        }

        fn warn_touch_once(&mut self, message: impl Into<String>) {
            if !self.touch_warned {
                self.touch_warned = true;
                tracing::warn!("{}; page zoom is the default rendering (viewport touch only under THEKVM_LINUX_PINCH_VIEWPORT=1, see PINCH-ZOOM/README.md)", message.into());
            }
        }

        /// Whether a key is currently held in this injector. Feeds the
        /// receiver-side pinch fallback so the synthetic zoom Ctrl never
        /// fights a physically held one.
        pub fn key_pressed(&self, usage: HidUsage) -> bool {
            hid_to_evdev(usage).is_some_and(|code| self.pressed_keys.contains(&code))
        }

        pub fn release_all(&mut self) -> Result<(), PlatformError> {
            // A session that ends mid-pinch must not leave touch contacts
            // down (stuck DOWN contacts eat every later tap): lift first,
            // then release keys/buttons as usual. Best-effort both halves:
            // one failed emit must never strand the other half's holds
            // (the "clicks dead while motion moves" freeze shape).
            self.end_pinch();
            let keys = self.pressed_keys.iter().copied().collect::<Vec<_>>();
            let mut first_error: Option<PlatformError> = None;
            // Flush sub-detent wheel remainders as hi-res travel, then
            // zero the banks: the shared device outlives episodes, and
            // a stranded bank would emit its detent on the next
            // unrelated connection's scroll.
            {
                let mut wheel_batch = Vec::with_capacity(2);
                if self.wheel_debt_y != 0 {
                    wheel_batch.push((EV_REL, REL_WHEEL_HI_RES, self.wheel_debt_y));
                }
                if self.wheel_debt_x != 0 {
                    wheel_batch.push((EV_REL, REL_HWHEEL_HI_RES, self.wheel_debt_x));
                }
                self.wheel_debt_x = 0;
                self.wheel_debt_y = 0;
                if let Err(error) =
                    Self::emit_batch(&mut self.mouse, &wheel_batch).map_err(io_error)
                {
                    first_error.get_or_insert(error);
                }
            }
            for code in keys {
                if let Err(error) =
                    Self::emit(&mut self.keyboard, EV_KEY, code, 0).map_err(io_error)
                {
                    first_error.get_or_insert(error);
                }
            }
            let buttons = self.pressed_buttons.iter().copied().collect::<Vec<_>>();
            for code in buttons {
                if let Err(error) = Self::emit(&mut self.mouse, EV_KEY, code, 0).map_err(io_error) {
                    first_error.get_or_insert(error);
                }
            }
            self.pressed_keys.clear();
            self.pressed_buttons.clear();
            self.last_button_release = None;
            if let Some(error) = first_error {
                return Err(error);
            }
            Ok(())
        }
    }

    impl Drop for RawUinputDevice {
        fn drop(&mut self) {
            let _ = self.release_all();
            if self.mouse_created {
                unsafe { libc::ioctl(self.mouse.as_raw_fd(), UI_DEV_DESTROY) };
            }
            if self.keyboard_created {
                unsafe { libc::ioctl(self.keyboard.as_raw_fd(), UI_DEV_DESTROY) };
            }
        }
    }

    fn io_error(error: std::io::Error) -> PlatformError {
        PlatformError::Uinput(error.to_string())
    }

    // -- Native two-finger touch-pinch injection (the Linux viewport-zoom
    // rendering, no widget, no compositor support, no browser API needed).
    //
    // Why a touchscreen: on Windows the receiver renders an inbound pinch
    // as a real two-finger touch gesture, so Chrome performs its viewport
    // pinch (optical scale at the cursor, no reflow, no badge). Linux X11
    // delivers no gesture to clients (the compositor magnifier schema is
    // dead and xf86-input-libinput swallows touchpad gestures), but it
    // DOES deliver XI2 touch events from touchscreens — and Chromium
    // selects XI_TouchBegin/Update/End on every window and runs its own
    // pinch recognizer over them. So this module owns a uinput
    // touchscreen ("TheKVM Virtual Touchscreen", ignored by our own
    // capture exactly like the virtual mouse/keyboard) and renders each
    // pinch as two contacts spreading symmetrically around the cursor:
    // every gesture-aware app responds exactly as to a local touchscreen
    // pinch — browsers zoom natively, other apps ignore it, and no
    // Ctrl+wheel page zoom is ever synthesized. Firefox on X11 additionally
    // needs MOZ_USE_XINPUT2=1 to route touch into its gesture pipeline.
    //
    // Behavior contract:
    // - Contacts anchor at the cursor when the gesture starts and spread
    //   with the shared delta math (same gain/clamp as the Windows touch
    //   renderer, so one protocol feels identical both ways).
    // - A lost PinchEnd auto-lifts after 2s of silence (stuck DOWN
    //   contacts would eat every later tap); release_all and Drop always
    //   lift.
    // - No uinput permission / no X dims / no cursor anchor degrades to
    //   `false` (warned once): the caller renders Ctrl+wheel page zoom
    //   by default and only reaches this touch path under the explicit
    //   `THEKVM_LINUX_PINCH_VIEWPORT=1` opt-in (parked work, see
    //   PINCH-ZOOM/README.md). A gesture never fails the send.
    const EV_ABS: u16 = 0x03;
    const ABS_X: u16 = 0x00;
    const ABS_Y: u16 = 0x01;
    const ABS_MT_SLOT: u16 = 0x2f;
    const ABS_MT_POSITION_X: u16 = 0x35;
    const ABS_MT_POSITION_Y: u16 = 0x36;
    const ABS_MT_TRACKING_ID: u16 = 0x39;
    const BTN_TOUCH: u16 = 0x14a;
    // uinput.h ioctl numbers (verified against the existing EV/KEY/REL
    // values above: _IOW('U', nr, int) = 0x40045500 + nr).
    const UI_SET_ABSBIT: IoctlRequest = 0x4004_5567;
    // _IOW('U', 110, int): INPUT_PROP_DIRECT so the stack classifies the
    // device as a touchscreen (direct touch), which is what Chromium's
    // X11 touch factory accepts.
    const UI_SET_PROPBIT: IoctlRequest = 0x4004_556e;
    // _IOW('U', 4, struct uinput_abs_setup): 28 bytes (u16 code + pad +
    // 6x s32 absinfo). Mandatory — without absinfo every axis reads 0..0
    // and libinput discards the device.
    const UI_ABS_SETUP: IoctlRequest = 0x401c_5504;
    const INPUT_PROP_DIRECT: i32 = 0x01;
    const MT_SLOTS: u32 = 9;
    const MT_ID_MAX: i32 = 65535;
    /// Hotplug settle after UI_DEV_CREATE before the first DOWN may
    /// emit: Xorg/libinput needs on the order of 100ms (live-proven in
    /// Xorg.0.log: udev add to XINPUT-ready) before the device exists
    /// server-side. 700ms is ample margin yet short enough that the
    /// gesture that created the device still zooms.
    const TOUCH_SETTLE_MS: u64 = 700;

    /// `struct uinput_abs_setup` bytes for one axis: u16 code LE, then
    /// input_absinfo {value, minimum, maximum, fuzz, flat, resolution}
    /// as s32 LE. Pure for tests.
    fn abs_setup_bytes(code: u16, minimum: i32, maximum: i32) -> [u8; 28] {
        let mut bytes = [0u8; 28];
        bytes[0..2].copy_from_slice(&code.to_ne_bytes());
        bytes[4..8].copy_from_slice(&0i32.to_ne_bytes());
        bytes[8..12].copy_from_slice(&minimum.to_ne_bytes());
        bytes[12..16].copy_from_slice(&maximum.to_ne_bytes());
        bytes[16..20].copy_from_slice(&0i32.to_ne_bytes());
        bytes[20..24].copy_from_slice(&0i32.to_ne_bytes());
        bytes[24..28].copy_from_slice(&0i32.to_ne_bytes());
        bytes
    }

    /// Contact separation after a pinch delta. Twin of the Windows touch
    /// renderer's `pinch_separation` (same gain, same clamps): one wire
    /// protocol, one feel, both directions. Pure for tests.
    fn touch_separation(current_px: f64, delta_120ths: i32) -> f64 {
        const PX_PER_UNIT: f64 = 0.014;
        const MAX_STEP_PX: f64 = 6.0;
        const MIN_SEPARATION_PX: f64 = 40.0;
        const MAX_SEPARATION_PX: f64 = 700.0;
        let step = (f64::from(delta_120ths) * PX_PER_UNIT).clamp(-MAX_STEP_PX, MAX_STEP_PX);
        (current_px + step).clamp(MIN_SEPARATION_PX, MAX_SEPARATION_PX)
    }

    /// Two contact points for a separation around a center, clamped into
    /// the screen. Pure for tests: symmetric horizontal pair, like two
    /// fingers; the gesture midpoint never leaves the anchor.
    fn touch_contacts(
        center: (i32, i32),
        separation_px: f64,
        bounds: (i32, i32),
    ) -> [(i32, i32); 2] {
        let half = (separation_px / 2.0).round() as i32;
        let clamp = |value: i32, max: i32| value.clamp(0, max.max(0));
        [
            (clamp(center.0 - half, bounds.0), clamp(center.1, bounds.1)),
            (clamp(center.0 + half, bounds.0), clamp(center.1, bounds.1)),
        ]
    }

    /// Session X cursor + root dims for the touch anchor
    /// (`display` names the server explicitly; `None` leans on
    /// `$DISPLAY`). Linux only: x11rb is a Linux-only dependency.
    #[cfg(target_os = "linux")]
    fn session_touch_anchor(display: Option<&str>) -> Option<((i32, i32), (u32, u32))> {
        use x11rb::connection::Connection;
        use x11rb::protocol::xproto::ConnectionExt;
        let (connection, screen) = x11rb::connect(display).ok()?;
        let info = connection.setup().roots.get(screen)?;
        if info.width_in_pixels == 0 || info.height_in_pixels == 0 {
            return None;
        }
        let dims = (
            u32::from(info.width_in_pixels),
            u32::from(info.height_in_pixels),
        );
        let pointer = connection.query_pointer(info.root).ok()?.reply().ok()?;
        Some(((i32::from(pointer.root_x), i32::from(pointer.root_y)), dims))
    }

    /// One receiver-side two-finger gesture driver: owns the virtual
    /// touchscreen lifetime (created lazily on the first pinch, destroyed
    /// with the injector) and the contact state of the live gesture.
    pub struct UinputTouch {
        file: File,
        created: bool,
        bounds: (i32, i32),
        down: bool,
        center: (i32, i32),
        separation_px: f64,
        /// Tracking ids of the live contact pair: assigned once at DOWN
        /// and kept for every UPDATE — the slot protocol tracks a contact
        /// by (slot, id), so minting fresh ids per frame would read as
        /// lift+retap (taps, not a pinch) to every recognizer.
        ids: [i32; 2],
        next_id: i32,
        last_update: Option<std::time::Instant>,
        /// Device birth (UI_DEV_CREATE return): gates the first DOWN
        /// until the hotplug settle elapses (see TOUCH_SETTLE_MS).
        created_at: std::time::Instant,
    }

    impl UinputTouch {
        pub fn create(width: u32, height: u32) -> Result<Self, PlatformError> {
            let file = OpenOptions::new()
                .read(true)
                .write(true)
                .open("/dev/uinput")
                .map_err(|e| PlatformError::Uinput(format!("open /dev/uinput for touch: {e}")))?;
            for event_type in [EV_KEY, EV_ABS, EV_SYN] {
                ioctl_value(&file, UI_SET_EVBIT, event_type as i32)?;
            }
            ioctl_value(&file, UI_SET_KEYBIT, BTN_TOUCH as i32)?;
            for axis in [
                ABS_X,
                ABS_Y,
                ABS_MT_SLOT,
                ABS_MT_POSITION_X,
                ABS_MT_POSITION_Y,
                ABS_MT_TRACKING_ID,
            ] {
                ioctl_value(&file, UI_SET_ABSBIT, axis as i32)?;
            }
            ioctl_value(&file, UI_SET_PROPBIT, INPUT_PROP_DIRECT)?;
            let width = width.max(2) as i32;
            let height = height.max(2) as i32;
            for (code, minimum, maximum) in [
                (ABS_X, 0, width - 1),
                (ABS_Y, 0, height - 1),
                (ABS_MT_SLOT, 0, MT_SLOTS as i32),
                (ABS_MT_POSITION_X, 0, width - 1),
                (ABS_MT_POSITION_Y, 0, height - 1),
                (ABS_MT_TRACKING_ID, 0, MT_ID_MAX),
            ] {
                let setup = abs_setup_bytes(code, minimum, maximum);
                ioctl_ptr(&file, UI_ABS_SETUP, setup.as_ptr().cast())?;
            }
            let setup = setup_bytes("TheKVM Virtual Touchscreen");
            ioctl_ptr(&file, UI_DEV_SETUP, setup.as_ptr().cast())?;
            ioctl_value(&file, UI_DEV_CREATE, 0)?;
            // udev/Xorg enumeration is asynchronous (same 50ms as the
            // mouse/keyboard pair): the first gesture lands reliably.
            std::thread::sleep(std::time::Duration::from_millis(50));
            Ok(Self {
                file,
                created: true,
                bounds: (width - 1, height - 1),
                down: false,
                center: (width / 2, height / 2),
                separation_px: 120.0,
                ids: [1, 2],
                next_id: 3,
                last_update: None,
                created_at: std::time::Instant::now(),
            })
        }

        fn write_raw(&mut self, event_type: u16, code: u16, value: i32) -> std::io::Result<()> {
            use std::io::Write as _;
            self.file.write_all(&event_bytes(event_type, code, value))
        }

        fn syn(&mut self) -> std::io::Result<()> {
            use std::io::Write as _;
            self.file.write_all(&event_bytes(EV_SYN, 0, SYN_REPORT))
        }

        /// One pinch delta around `anchor`: DOWN on gesture start,
        /// UPDATE after. Emits slot-protocol frames for both contacts
        /// plus BTN_TOUCH and first-contact ABS_X/Y (single-touch
        /// emulation for stacks that still read it).
        pub fn pinch(&mut self, anchor: (i32, i32), delta: i32) -> Result<(), PlatformError> {
            let now = std::time::Instant::now();
            // Stale active gesture (lost PinchEnd): lift before starting
            // over, so contacts can never stick down past the gesture.
            if self.down
                && self.last_update.is_some_and(|when| {
                    now.duration_since(when) > std::time::Duration::from_secs(2)
                })
            {
                self.lift();
            }
            if !self.down {
                self.center = anchor;
                self.separation_px = 120.0;
                // Fresh pair per gesture (ids never repeat while down):
                // recognizers match contacts across frames by these.
                self.ids = [self.next_id, self.next_id + 1];
                self.next_id = (self.next_id + 2) % (MT_ID_MAX - 1) + 1;
            }
            self.separation_px = touch_separation(self.separation_px, delta);
            // Hotplug settle (see TOUCH_SETTLE_MS): an early DOWN is
            // silently lost server-side AND poisons the gesture (later
            // UPDATEs arrive for never-Begun ids and are dropped — the
            // whole pinch reads as nothing). Absorb spread meanwhile:
            // the DOWN lands mid-gesture with the accumulated separation
            // and the zoom still happens, anchored slightly late.
            if now.duration_since(self.created_at)
                < std::time::Duration::from_millis(TOUCH_SETTLE_MS)
            {
                return Ok(());
            }
            let contacts = touch_contacts(self.center, self.separation_px, self.bounds);
            let ids = self.ids;
            // Per-gesture verdict (not warn-once): pairs with the
            // sender's engage/end lines, so a dead pinch can be laid at
            // capture-arbitration or receiver-rendering from the journal.
            // Gesture volume, not frame volume.
            if !self.down {
                tracing::info!(
                    x = anchor.0,
                    y = anchor.1,
                    separation = self.separation_px.round() as i32,
                    "touchscreen pinch gesture started"
                );
            }
            let frame = |touch: &mut Self| -> std::io::Result<()> {
                for (slot, ((x, y), id)) in contacts.iter().zip(ids.iter()).enumerate() {
                    touch.write_raw(EV_ABS, ABS_MT_SLOT, slot as i32)?;
                    touch.write_raw(EV_ABS, ABS_MT_TRACKING_ID, *id)?;
                    touch.write_raw(EV_ABS, ABS_MT_POSITION_X, *x)?;
                    touch.write_raw(EV_ABS, ABS_MT_POSITION_Y, *y)?;
                }
                touch.write_raw(EV_ABS, ABS_X, contacts[0].0)?;
                touch.write_raw(EV_ABS, ABS_Y, contacts[0].1)?;
                touch.write_raw(EV_KEY, BTN_TOUCH, 1)?;
                touch.syn()
            };
            frame(self).map_err(io_error)?;
            self.down = true;
            self.last_update = Some(now);
            Ok(())
        }

        /// Lift both contacts (PinchEnd, stale recovery, release_all,
        /// Drop). Best-effort and idempotent: lifting raised contacts is
        /// a no-op, so every teardown path funnels here unconditionally.
        pub fn lift(&mut self) {
            if !self.down {
                return;
            }
            tracing::info!("touchscreen pinch gesture ended");
            let mut frame = || -> std::io::Result<()> {
                for slot in 0..2 {
                    self.write_raw(EV_ABS, ABS_MT_SLOT, slot)?;
                    self.write_raw(EV_ABS, ABS_MT_TRACKING_ID, -1)?;
                }
                self.write_raw(EV_KEY, BTN_TOUCH, 0)?;
                self.syn()
            };
            let _ = frame();
            self.down = false;
            self.last_update = None;
        }
    }

    impl Drop for UinputTouch {
        fn drop(&mut self) {
            self.lift();
            if self.created {
                unsafe { libc::ioctl(self.file.as_raw_fd(), UI_DEV_DESTROY) };
            }
        }
    }

    const ABS_POINTER_MAX: i64 = 65535;
    const ABS_SETTLE_MS: u64 = 350;

    fn abs_setup_bytes_res(code: u16, minimum: i32, maximum: i32, resolution: i32) -> [u8; 28] {
        let mut bytes = abs_setup_bytes(code, minimum, maximum);
        bytes[24..28].copy_from_slice(&resolution.to_ne_bytes());
        bytes
    }

    /// Map a pixel coordinate `0..span` onto `0..=65535` with rounding.
    fn abs_pointer_unit(value: u32, span: u32) -> i32 {
        if span <= 1 {
            // A one-pixel space has exactly one addressable point: the
            // origin. (The old `.max(1)` mapped it to 65535, the far end.)
            return 0;
        }
        let max_coord = i64::from(span - 1);
        let clamped = i64::from(value).clamp(0, max_coord);
        ((clamped * ABS_POINTER_MAX + max_coord / 2) / max_coord).clamp(0, ABS_POINTER_MAX) as i32
    }

    /// Kernel-level absolute pointer (`"TheKVM Virtual AbsMouse"`):
    /// places the visible desktop cursor at an exact `(x, y)` pixel on
    /// BOTH Wayland (where `XWarpPointer` only updates Xwayland's fake
    /// root coordinates and leaves the visible Wayland cursor mid-screen)
    /// and X11, without requiring `$DISPLAY`, `XAUTHORITY`, or `xhost`.
    struct UinputAbsPointer {
        file: File,
        created_at: std::time::Instant,
        settled: bool,
        last_sync: Option<(i32, i32)>,
    }

    impl UinputAbsPointer {
        fn create() -> Result<Self, PlatformError> {
            let file = OpenOptions::new()
                .read(true)
                .write(true)
                .open("/dev/uinput")
                .map_err(|e| {
                    PlatformError::Uinput(format!("open /dev/uinput for abs warp: {e}"))
                })?;
            for ev in [EV_KEY, EV_ABS, EV_SYN] {
                ioctl_value(&file, UI_SET_EVBIT, ev as i32)?;
            }
            for btn in [BTN_LEFT, BTN_RIGHT, BTN_MIDDLE] {
                ioctl_value(&file, UI_SET_KEYBIT, btn as i32)?;
            }
            for axis in [ABS_X, ABS_Y] {
                ioctl_value(&file, UI_SET_ABSBIT, axis as i32)?;
                let setup = abs_setup_bytes_res(axis, 0, ABS_POINTER_MAX as i32, 1);
                ioctl_ptr(&file, UI_ABS_SETUP, setup.as_ptr().cast())?;
            }
            let dev = setup_bytes("TheKVM Virtual AbsMouse");
            ioctl_ptr(&file, UI_DEV_SETUP, dev.as_ptr().cast())?;
            ioctl_value(&file, UI_DEV_CREATE, 0)?;
            Ok(Self {
                file,
                created_at: std::time::Instant::now(),
                settled: false,
                last_sync: None,
            })
        }

        fn ensure_settled(&mut self) {
            if !self.settled {
                let elapsed = self.created_at.elapsed();
                let target = std::time::Duration::from_millis(ABS_SETTLE_MS);
                if elapsed < target {
                    std::thread::sleep(target - elapsed);
                }
                self.settled = true;
            }
        }

        fn warp(&mut self, x: u32, y: u32, width: u32, height: u32) -> Result<(), PlatformError> {
            self.ensure_settled();
            let ax = abs_pointer_unit(x, width);
            let ay = abs_pointer_unit(y, height);
            self.last_sync = Some((ax, ay));
            // 1-unit pre-nudge defeats the kernel evdev duplicate-value
            // filter when warping to the same edge coordinate twice in a
            // row (after relative motion moved the cursor away).
            let nx = if ax > 0 { ax - 1 } else { ax + 1 };
            let ny = if ay > 0 { ay - 1 } else { ay + 1 };
            let mut buf = Vec::with_capacity(6 * 24);
            for &(t, c, v) in &[
                (EV_ABS, ABS_X, nx),
                (EV_ABS, ABS_Y, ny),
                (EV_SYN, 0, SYN_REPORT),
                (EV_ABS, ABS_X, ax),
                (EV_ABS, ABS_Y, ay),
                (EV_SYN, 0, SYN_REPORT),
            ] {
                buf.extend_from_slice(&event_bytes(t, c, v));
            }
            self.file.write_all(&buf).map_err(io_error)
        }

        fn sync(&mut self, x: u32, y: u32, width: u32, height: u32) -> Result<(), PlatformError> {
            if !self.settled {
                if self.created_at.elapsed() < std::time::Duration::from_millis(ABS_SETTLE_MS) {
                    return Ok(());
                }
                self.settled = true;
            }
            let ax = abs_pointer_unit(x, width);
            let ay = abs_pointer_unit(y, height);
            if self.last_sync == Some((ax, ay)) {
                return Ok(());
            }
            self.last_sync = Some((ax, ay));
            let mut buf = Vec::with_capacity(3 * 24);
            for &(t, c, v) in &[
                (EV_ABS, ABS_X, ax),
                (EV_ABS, ABS_Y, ay),
                (EV_SYN, 0, SYN_REPORT),
            ] {
                buf.extend_from_slice(&event_bytes(t, c, v));
            }
            self.file.write_all(&buf).map_err(io_error)
        }

        /// Absolute placement for live motion: one SYN frame while the
        /// position actually changes, the pre-nudged two-frame warp only
        /// when it repeats (the kernel's duplicate-value filter would
        /// otherwise swallow a second edge placement). Half the hot-path
        /// writes of always-warpping.
        fn place(&mut self, x: u32, y: u32, width: u32, height: u32) -> Result<(), PlatformError> {
            let ax = abs_pointer_unit(x, width);
            let ay = abs_pointer_unit(y, height);
            if self.last_sync == Some((ax, ay)) {
                return self.warp(x, y, width, height);
            }
            self.sync(x, y, width, height)
        }
    }

    impl Drop for UinputAbsPointer {
        fn drop(&mut self) {
            unsafe { libc::ioctl(self.file.as_raw_fd(), UI_DEV_DESTROY) };
        }
    }

    static ABS_POINTER: std::sync::OnceLock<std::sync::Mutex<Option<UinputAbsPointer>>> =
        std::sync::OnceLock::new();

    fn abs_pointer_slot() -> &'static std::sync::Mutex<Option<UinputAbsPointer>> {
        ABS_POINTER.get_or_init(|| std::sync::Mutex::new(None))
    }

    /// Pre-warm the process-wide `TheKVM Virtual AbsMouse` device at
    /// daemon/capture startup so udev/libinput binds it before the first
    /// edge crossing ever happens (zero hotplug wait on first warp).
    pub fn prewarm_abs_pointer() {
        if let Ok(mut slot) = abs_pointer_slot().lock() {
            if slot.is_none() {
                *slot = UinputAbsPointer::create().ok();
            }
        }
    }

    /// Warp the visible Linux cursor (Wayland and X11) to `(x, y)` on a
    /// `width x height` screen via `TheKVM Virtual AbsMouse`.
    pub fn warp_cursor_uinput(
        x: u32,
        y: u32,
        width: u32,
        height: u32,
    ) -> Result<(), PlatformError> {
        if width == 0 || height == 0 {
            return Err(PlatformError::Uinput(
                "empty screen dims for abs warp".into(),
            ));
        }
        let mut slot = abs_pointer_slot()
            .lock()
            .map_err(|_| PlatformError::Uinput("abs pointer lock poisoned".into()))?;
        if slot.is_none() {
            *slot = Some(UinputAbsPointer::create()?);
        }
        let result = slot
            .as_mut()
            .expect("just initialized")
            .warp(x, y, width, height);
        if result.is_err() {
            *slot = None;
        }
        result
    }

    /// Place the visible cursor for one live motion step (see
    /// [`UinputAbsPointer::place`]): same device and mapping as the entry
    /// warp, one frame per distinct position.
    pub fn place_cursor_uinput(
        x: u32,
        y: u32,
        width: u32,
        height: u32,
    ) -> Result<(), PlatformError> {
        if width == 0 || height == 0 {
            return Err(PlatformError::Uinput(
                "empty screen dims for abs place".into(),
            ));
        }
        let mut slot = abs_pointer_slot()
            .lock()
            .map_err(|_| PlatformError::Uinput("abs pointer lock poisoned".into()))?;
        if slot.is_none() {
            *slot = Some(UinputAbsPointer::create()?);
        }
        let result = slot
            .as_mut()
            .expect("just initialized")
            .place(x, y, width, height);
        if result.is_err() {
            *slot = None;
        }
        result
    }

    /// Lock the visible Wayland cursor to `(x, y)` during local motion
    /// without blocking on hotplug settle.
    pub fn sync_cursor_uinput(
        x: u32,
        y: u32,
        width: u32,
        height: u32,
    ) -> Result<(), PlatformError> {
        if width == 0 || height == 0 {
            return Ok(());
        }
        let Ok(mut slot) = abs_pointer_slot().lock() else {
            return Ok(());
        };
        if slot.is_none() {
            *slot = UinputAbsPointer::create().ok();
        }
        if let Some(ptr) = slot.as_mut() {
            if ptr.sync(x, y, width, height).is_err() {
                *slot = None;
            }
        }
        Ok(())
    }

    fn button_code(button: MouseButton) -> u16 {
        match button {
            MouseButton::Left => BTN_LEFT,
            MouseButton::Right => BTN_RIGHT,
            MouseButton::Middle => BTN_MIDDLE,
            MouseButton::Back => BTN_SIDE,
            MouseButton::Forward => BTN_EXTRA,
        }
    }

    fn hid_to_evdev(usage: HidUsage) -> Option<u16> {
        // Letter rows are explicit, never arithmetic: the HID usage order
        // (QWERTYUIOP...) is not sequential, and a range formula here once
        // scrambled thirteen letters (U pressed as R, and twelve friends).
        Some(match usage {
            0x04 => 30,
            0x05 => 48,
            0x06 => 46,
            0x07 => 32,
            0x08 => 18,
            0x09 => 33,
            0x0a => 34,
            0x0b => 35,
            0x0c => 23,
            0x0d => 36,
            0x0e => 37,
            0x0f => 38,
            0x10 => 50,
            0x11 => 49,
            0x12 => 24,
            0x13 => 25,
            0x14 => 16,
            0x15 => 19,
            0x16 => 31,
            0x17 => 20,
            0x18 => 22,
            0x19 => 47,
            0x1a => 17,
            0x1b => 45,
            0x1c => 21,
            0x1d => 44,
            0x1e..=0x27 => usage - 0x1e + 2,
            0x28 => 28,
            0x29 => 1,
            0x2a => 14,
            0x2b => 15,
            0x2c => 57,
            0x2d => 12,
            0x2e => 13,
            0x2f => 26,
            0x30 => 27,
            0x31 => 43,
            0x33 => 39,
            0x34 => 40,
            0x35 => 41,
            0x36 => 51,
            0x37 => 52,
            0x38 => 53,
            0x39 => 58,
            0x3a..=0x43 => usage - 0x3a + 59,
            0x44 => 87,
            0x45 => 88,
            0x46 => 99,
            0x47 => 70,
            0x48 => 119,
            0x49 => 110,
            0x4a => 102,
            0x4b => 104,
            0x4c => 111,
            0x4d => 107,
            0x4e => 109,
            0x4f => 106,
            0x50 => 105,
            0x51 => 108,
            0x52 => 103,
            0x53 => 69,
            0x54 => 98,
            0x55 => 55,
            0x56 => 74,
            0x57 => 78,
            0x58 => 96,
            0x59..=0x5b => usage - 0x59 + 79,
            0x5c..=0x5e => usage - 0x5c + 75,
            0x5f..=0x61 => usage - 0x5f + 71,
            0x62 => 82,
            0x63 => 83,
            0x64 => 86,
            0x65 => 127,
            0x66 => 116,
            0x67 => 117,
            0x68..=0x73 => usage - 0x68 + 183,
            0x75 => 138,
            0x76 => 139,
            0x77 => 353,
            0x78 => 128,
            0x79 => 129,
            0x7a => 131,
            0x7b => 137,
            0x7c => 133,
            0x7d => 135,
            0x7e => 136,
            0x7f => 113,
            0x80 => 115,
            0x81 => 114,
            0x82 => 58,
            0x83 => 69,
            0x84 => 70,
            0x85 => 121,
            0x86 => 117,
            0xe0 => 29,
            0xe1 => 42,
            0xe2 => 56,
            0xe3 => 125,
            0xe4 => 97,
            0xe5 => 54,
            0xe6 => 100,
            0xe7 => 126,
            _ => return None,
        })
    }

    #[cfg(test)]
    mod tests {
        use super::{
            abs_setup_bytes, bank_smooth_debt, hid_to_evdev, touch_contacts, touch_separation,
            x11_build_key_lookup, x11_keysym_for_char,
        };

        #[test]
        fn x11_key_lookup_uses_existing_keycodes_and_shift_levels() {
            // Two keycodes, four keysyms per keycode (base, shift, group1
            // base, group1 shift). 'd' unshifted, 'D' shifted, 's' base,
            // 'S' shifted; keycode 250 is blank -> scratch.
            let mut keysyms = vec![0u32; 4 * 246];
            let base = 4 * (10 - 8);
            keysyms[base..base + 4].copy_from_slice(&[0x64, 0x44, 0, 0]);
            keysyms[base + 4..base + 8].copy_from_slice(&[0x73, 0x53, 0, 0]);
            let shift_base = 4 * (50 - 8);
            keysyms[shift_base..shift_base + 4].copy_from_slice(&[0xFFE1, 0xFFE1, 0, 0]);
            let (unshifted, shifted, shift, scratch) =
                x11_build_key_lookup(&keysyms, 4, 8, 255, 0);
            assert_eq!(unshifted.get(&u32::from('d')), Some(&10));
            assert_eq!(shifted.get(&u32::from('D')), Some(&10));
            assert_eq!(unshifted.get(&u32::from('s')), Some(&11));
            assert_eq!(shifted.get(&u32::from('S')), Some(&11));
            assert_eq!(shift, Some(50));
            assert!((200..=253).contains(&scratch));
            let scratch_offset = 4 * (usize::from(scratch) - 8);
            assert!(keysyms[scratch_offset..scratch_offset + 4]
                .iter()
                .all(|sym| *sym == 0));
            // Active group 1 has no symbols in this synthetic map, so the
            // lookup must not accidentally use group 0's keys.
            let (g1_unshifted, _, _, _) = x11_build_key_lookup(&keysyms, 4, 8, 255, 1);
            assert!(g1_unshifted.is_empty());
        }

        #[test]
        fn x11_keysym_maps_unicode_and_control_characters() {
            assert_eq!(x11_keysym_for_char('a'), Some(0x61));
            assert_eq!(x11_keysym_for_char('\n'), Some(0xFF0D));
            assert_eq!(x11_keysym_for_char('\t'), Some(0xFF09));
            assert_eq!(x11_keysym_for_char('\r'), None);
            assert_eq!(x11_keysym_for_char('\u{20AC}'), Some(0x0100_20AC));
        }

        #[test]
        fn preserves_non_linear_linux_keypad_codes() {
            assert_eq!(hid_to_evdev(0x59), Some(79)); // keypad 1
            assert_eq!(hid_to_evdev(0x5c), Some(75)); // keypad 4
            assert_eq!(hid_to_evdev(0x5f), Some(71)); // keypad 7
            assert_eq!(hid_to_evdev(0x62), Some(82)); // keypad 0
        }

        #[test]
        fn smooth_debt_banks_sub_detents_into_detents() {
            // +30 four times: silent, silent, silent, one detent emitted.
            let (d, debt) = bank_smooth_debt(0, 30);
            assert_eq!((d, debt), (0, 30));
            let (d, debt) = bank_smooth_debt(debt, 30);
            assert_eq!((d, debt), (0, 60));
            let (d, debt) = bank_smooth_debt(debt, 30);
            assert_eq!((d, debt), (0, 90));
            let (d, debt) = bank_smooth_debt(debt, 30);
            assert_eq!((d, debt), (1, 0));
            // Negative direction is symmetric.
            let (d, debt) = bank_smooth_debt(0, -130);
            assert_eq!((d, debt), (-1, -10));
            // A zero delta carries no information and never resets.
            let (d, debt) = bank_smooth_debt(100, 0);
            assert_eq!((d, debt), (0, 100));
        }

        #[test]
        fn smooth_debt_reversal_nets_against_the_bank() {
            // Net accumulation, never dropped: banked +100 reversed by
            // -10 sits at +90 (a deliberate turn spends the bank down),
            // and sensor jitter (+8,+7,-2) can never starve the bank.
            let (_, debt) = bank_smooth_debt(0, 100);
            assert_eq!(debt, 100);
            let (d, debt) = bank_smooth_debt(debt, -10);
            assert_eq!((d, debt), (0, 90));
            let (d, debt) = bank_smooth_debt(debt, -100);
            assert_eq!((d, debt), (0, -10));
            // Jitter under a slow finger accumulates instead of dying.
            let (_, debt) = bank_smooth_debt(0, 8);
            let (_, debt) = bank_smooth_debt(debt, 7);
            let (d, debt) = bank_smooth_debt(debt, -2);
            assert_eq!((d, debt), (0, 13));
            // And back the other way across zero from a negative bank.
            let (d, debt) = bank_smooth_debt(-100, 130);
            assert_eq!((d, debt), (0, 30));
        }

        #[test]
        fn full_letter_rows_map_to_evdev_exactly() {
            // (USB HID usage, evdev code, key). Every letter, exact —
            // regressions here type the wrong letter on the peer.
            let pairs: &[(u16, u16, &str)] = &[
                (0x04, 30, "A"),
                (0x05, 48, "B"),
                (0x06, 46, "C"),
                (0x07, 32, "D"),
                (0x08, 18, "E"),
                (0x09, 33, "F"),
                (0x0a, 34, "G"),
                (0x0b, 35, "H"),
                (0x0c, 23, "I"),
                (0x0d, 36, "J"),
                (0x0e, 37, "K"),
                (0x0f, 38, "L"),
                (0x10, 50, "M"),
                (0x11, 49, "N"),
                (0x12, 24, "O"),
                (0x13, 25, "P"),
                (0x14, 16, "Q"),
                (0x15, 19, "R"),
                (0x16, 31, "S"),
                (0x17, 20, "T"),
                (0x18, 22, "U"),
                (0x19, 47, "V"),
                (0x1a, 17, "W"),
                (0x1b, 45, "X"),
                (0x1c, 21, "Y"),
                (0x1d, 44, "Z"),
            ];
            for (usage, evdev, name) in pairs {
                assert_eq!(hid_to_evdev(*usage), Some(*evdev), "letter {name}");
            }
        }

        #[test]
        fn digits_modifiers_and_win_keys_map_exactly() {
            let pairs: &[(u16, u16, &str)] = &[
                (0x1e, 2, "1"),
                (0x1f, 3, "2"),
                (0x20, 4, "3"),
                (0x21, 5, "4"),
                (0x22, 6, "5"),
                (0x23, 7, "6"),
                (0x24, 8, "7"),
                (0x25, 9, "8"),
                (0x26, 10, "9"),
                (0x27, 11, "0"),
                (0x2c, 57, "Space"),
                (0x28, 28, "Enter"),
                (0x29, 1, "Esc"),
                (0x2b, 15, "Tab"),
                (0x2a, 14, "Backspace"),
                (0xe0, 29, "LCtrl"),
                (0xe1, 42, "LShift"),
                (0xe2, 56, "LAlt"),
                (0xe3, 125, "LWin"),
                (0xe4, 97, "RCtrl"),
                (0xe5, 54, "RShift"),
                (0xe6, 100, "RAlt"),
                (0xe7, 126, "RWin"),
                (0x47, 70, "ScrollLock"),
                (0x39, 58, "CapsLock"),
                (0x53, 69, "NumLock"),
                (0x4a, 102, "Home"),
                (0x52, 103, "Up"),
                (0x4b, 104, "PgUp"),
                (0x50, 105, "Left"),
                (0x4f, 106, "Right"),
                (0x4d, 107, "End"),
                (0x51, 108, "Down"),
                (0x4e, 109, "PgDn"),
                (0x49, 110, "Insert"),
                (0x4c, 111, "Delete"),
                (0x3a, 59, "F1"),
                (0x43, 68, "F10"),
                (0x44, 87, "F11"),
                (0x45, 88, "F12"),
            ];
            for (usage, evdev, name) in pairs {
                assert_eq!(hid_to_evdev(*usage), Some(*evdev), "key {name}");
            }
        }

        #[test]
        fn abs_pointer_units_span_the_full_range_exactly() {
            use super::abs_pointer_unit;
            // The absolute placement device must reach both extreme pixels
            // (an off-by-one leaves the last pixel unreachable and the
            // visible cursor perpetually short of the edge).
            assert_eq!(abs_pointer_unit(0, 1536), 0);
            assert_eq!(abs_pointer_unit(1535, 1536), 65535);
            // Past the edge clamps, never wraps.
            assert_eq!(abs_pointer_unit(99_999, 1536), 65535);
            // Midpoint is rounded into range, not truncated outside it.
            let middle = abs_pointer_unit(768, 1536);
            assert!((32_700..=32_850).contains(&middle), "middle={middle}");
            // Degenerate spans map to the origin instead of dividing by 0.
            assert_eq!(abs_pointer_unit(100, 0), 0);
            assert_eq!(abs_pointer_unit(100, 1), 0);
        }

        #[test]
        fn release_press_guard_spaces_back_to_back_clicks() {
            use super::release_press_guard_wait;
            use std::time::Duration;
            // Zero-gap release+press (touchpad tap-and-drag): wait full guard.
            assert_eq!(
                release_press_guard_wait(Duration::ZERO),
                Some(Duration::from_millis(50))
            );
            // Partially elapsed window: only the remainder is waited.
            assert_eq!(
                release_press_guard_wait(Duration::from_millis(20)),
                Some(Duration::from_millis(30))
            );
            // Already outside the libinput debounce window: no delay.
            assert_eq!(release_press_guard_wait(Duration::from_millis(50)), None);
            assert_eq!(release_press_guard_wait(Duration::from_millis(120)), None);
        }

        #[test]
        fn abs_setup_packs_code_min_max_for_the_kernel() {
            // uinput_abs_setup: u16 code LE, 2 pad bytes, then value/min/
            // max/fuzz/flat/resolution as s32 LE. The kernel reads min/max
            // at bytes 8..16 — wrong offsets silently yield 0..0 axes and
            // libinput discards the touchscreen.
            let bytes = abs_setup_bytes(0x35, 0, 1535);
            assert_eq!(bytes.len(), 28);
            assert_eq!(u16::from_ne_bytes([bytes[0], bytes[1]]), 0x35);
            assert_eq!(
                i32::from_ne_bytes([bytes[8], bytes[9], bytes[10], bytes[11]]),
                0
            );
            assert_eq!(
                i32::from_ne_bytes([bytes[12], bytes[13], bytes[14], bytes[15]]),
                1535
            );
            assert_eq!(
                i32::from_ne_bytes([bytes[24], bytes[25], bytes[26], bytes[27]]),
                0
            );
        }

        /// Live proof that the kernel absolute pointer reaches the WHOLE X
        /// screen, not just part of it. Ignored by default because it moves
        /// the real cursor; run on an idle desktop with
        /// `DISPLAY=:0 XAUTHORITY=$HOME/.Xauthority cargo test -p
        /// kvm-platform -- --ignored live_abs_pointer`.
        #[test]
        #[ignore = "moves the real cursor; run with DISPLAY/XAUTHORITY on an idle desktop"]
        fn live_abs_pointer_reaches_every_corner() {
            use x11rb::connection::Connection;
            use x11rb::protocol::xproto::ConnectionExt;
            let Ok((connection, screen_number)) = x11rb::connect(None) else {
                return;
            };
            let screen = &connection.setup().roots[screen_number];
            let root = screen.root;
            let width = u32::from(screen.width_in_pixels);
            let height = u32::from(screen.height_in_pixels);
            if width < 2 || height < 2 {
                return;
            }
            let saved = connection
                .query_pointer(root)
                .expect("query pointer")
                .reply()
                .expect("pointer reply");
            let points = [
                (0, 0),
                (width - 1, 0),
                (0, height - 1),
                (width - 1, height - 1),
                (width / 2, height / 2),
            ];
            let mut failure = None;
            for (x, y) in points {
                super::warp_cursor_uinput(x, y, width, height).expect("abs warp");
                std::thread::sleep(std::time::Duration::from_millis(80));
                let pointer = connection
                    .query_pointer(root)
                    .expect("query pointer")
                    .reply()
                    .expect("pointer reply");
                let actual = (i64::from(pointer.root_x), i64::from(pointer.root_y));
                if (actual.0 - i64::from(x)).abs() > 2 || (actual.1 - i64::from(y)).abs() > 2 {
                    failure = Some((x, y, actual));
                    break;
                }
            }
            let _ = super::warp_cursor_uinput(
                saved.root_x.max(0) as u32,
                saved.root_y.max(0) as u32,
                width,
                height,
            );
            if let Some((x, y, actual)) = failure {
                panic!("asked {x},{y}: cursor at {actual:?}");
            }
        }

        #[test]
        fn touch_separation_mirrors_the_windows_gain() {
            // Same contract as the Windows touch renderer: one 120 detent
            // earns 3px, spikes clamp at 10px, hard clamps at 40/700.
            assert!((touch_separation(120.0, 120) - 121.68).abs() < 1e-9);
            assert!((touch_separation(120.0, 10_000) - 126.0).abs() < 1e-9);
            assert_eq!(touch_separation(41.0, -10_000), 40.0);
            assert_eq!(touch_separation(699.0, 10_000), 700.0);
            assert_eq!(touch_separation(200.0, 0), 200.0);
        }

        #[test]
        fn touch_contacts_stay_symmetric_and_inside() {
            // Centered: symmetric pair around the anchor.
            assert_eq!(
                touch_contacts((960, 540), 120.0, (1919, 1079)),
                [(900, 540), (1020, 540)]
            );
            // Corner anchor: both contacts clamp inside, midpoint holds
            // the gesture near the anchor instead of leaving the screen.
            let [left, right] = touch_contacts((5, 5), 120.0, (1919, 1079));
            assert!(left.0 >= 0 && right.0 <= 1919);
            assert_eq!((left.1, right.1), (5, 5));
            let [left, right] = touch_contacts((1918, 1078), 700.0, (1919, 1079));
            assert!(left.0 >= 0 && right.0 <= 1919);
        }

        /// Manual end-to-end: creates the REAL virtual touchscreen for
        /// ~25s (no contacts emitted — nothing clicks, nothing moves) so
        /// `xinput list` in another shell can prove Xorg/libinput picked
        /// it up. Run on Mint: `cargo test -p kvm-platform --lib --
        /// --ignored touch_device_enumerates`. Fails honestly when
        /// /dev/uinput is unreachable (that is the fallback path working
        /// as designed).
        #[cfg(target_os = "linux")]
        #[test]
        #[ignore = "manual: creates the real virtual touchscreen for 25s for xinput inspection"]
        fn touch_device_enumerates_on_session_bus() {
            let touch = super::UinputTouch::create(1536, 864).expect("uinput touchscreen creates");
            assert!(touch.created);
            assert_eq!(touch.bounds, (1535, 863));
            std::thread::sleep(std::time::Duration::from_secs(25));
        }
    }
}

#[cfg(any(target_os = "linux", target_os = "freebsd"))]
pub use linux_uinput::{
    place_cursor_uinput, prewarm_abs_pointer, sync_cursor_uinput, warp_cursor_uinput,
    UinputDevice as Injector,
};

#[cfg(target_os = "windows")]
mod win32_inject {
    use crate::PlatformError;
    use kvm_core::{HidUsage, InputEvent, MouseButton};
    use std::collections::BTreeSet;
    use std::sync::Mutex;
    use windows::Win32::Foundation::{GetLastError, HANDLE, HWND, POINT, RECT};
    use windows::Win32::UI::Input::KeyboardAndMouse::{
        SendInput, INPUT, INPUT_0, INPUT_KEYBOARD, INPUT_MOUSE, KEYBDINPUT, KEYEVENTF_EXTENDEDKEY,
        KEYEVENTF_KEYUP, KEYEVENTF_SCANCODE, KEYEVENTF_UNICODE, MOUSEEVENTF_ABSOLUTE,
        MOUSEEVENTF_HWHEEL, MOUSEEVENTF_LEFTDOWN, MOUSEEVENTF_LEFTUP, MOUSEEVENTF_MIDDLEDOWN,
        MOUSEEVENTF_MIDDLEUP, MOUSEEVENTF_MOVE, MOUSEEVENTF_RIGHTDOWN, MOUSEEVENTF_RIGHTUP,
        MOUSEEVENTF_WHEEL, MOUSEEVENTF_XDOWN, MOUSEEVENTF_XUP, MOUSEINPUT, VIRTUAL_KEY,
    };
    use windows::Win32::UI::Input::Pointer::{
        InitializeTouchInjection, InjectTouchInput, POINTER_CHANGE_NONE, POINTER_FLAGS,
        POINTER_FLAG_DOWN, POINTER_FLAG_INCONTACT, POINTER_FLAG_INRANGE, POINTER_FLAG_UP,
        POINTER_FLAG_UPDATE, POINTER_INFO, POINTER_TOUCH_INFO, TOUCH_FEEDBACK_NONE,
    };
    use windows::Win32::UI::WindowsAndMessaging::{
        GetCursorPos, GetSystemMetrics, PT_TOUCH, SM_CMONITORS, SM_CXSCREEN, SM_CYSCREEN,
        TOUCH_FLAG_NONE, TOUCH_MASK_CONTACTAREA, TOUCH_MASK_ORIENTATION, TOUCH_MASK_PRESSURE,
    };

    pub struct Win32Injector {
        pressed_keys: Mutex<BTreeSet<u16>>,
        pressed_buttons: Mutex<BTreeSet<MouseButton>>,
        absolute: Mutex<AbsoluteState>,
        pinch: Mutex<PinchTouch>,
        /// Scroll travel beyond the per-call 100-notch bound, in
        /// 120ths (x, y). Carried into the next wheel call instead of
        /// being clamped away: a >100-notch delta only arrives after
        /// a stall merged a whole glide, and dropping its tail made
        /// long scrolls fall short of the sender's distance.
        wheel_debt: Mutex<(i32, i32)>,
    }

    /// Ballistics-proof absolute-motion state. Windows applies pointer
    /// acceleration ("enhance pointer precision") to RELATIVE SendInput
    /// motion, so the real cursor overshoots the receiver's tracked
    /// cursor on fast roams and undershoots on slow ones. The tracked
    /// cursor then cries "24px past the home edge" while the visible one
    /// sits mid-screen: phantom hop requests end the session, the cursor
    /// stops at a fluctuating limit, and re-entry warps it back to the
    /// edge (the glitchy-horizontal shape). ABSOLUTE motion sets exact
    /// pixels per event — acceleration never applies — so tracked and
    /// real agree by construction and the desync class vanishes.
    ///
    /// PROPORTIONAL, not 1:1: `target` is the REMOTE (driver-side)
    /// logical screen, `pos` the remote cursor inside it, and each event
    /// injects the same FRACTION locally (0..=65535 spans the local
    /// primary whatever its size). Local physical dims cancel out, so
    /// DPI-scaled primaries (1536x960 logical over 1920x1200 physical)
    /// and mismatched peer sizes (1536x864 remote) both ride exact —
    /// the old exact-equality gate could never arm on a scaled fleet.
    /// Single-monitor primaries only (see absolute_eligible): without a
    /// layout-to-monitor map, multi-monitor targets stay relative
    /// (today's behavior, no regression).
    #[derive(Debug, Default)]
    struct AbsoluteState {
        /// Remote drive-target dims in px (announced per entry warp).
        target: Option<(u32, u32)>,
        /// Integrated cursor position in REMOTE px. Reset by every entry
        /// warp (mapped from the local warp point); both sides integrate
        /// identical deltas from there, so no drift can accumulate (each
        /// event recomputes absolute units from this position — rounding
        /// never compounds).
        pos: (i64, i64),
        /// Whether the most recent motion_input took the absolute path
        /// (read by the helper for per-session mode receipts).
        last_absolute: bool,
    }

    /// Absolute units (0..=65535) for one axis. `span` is dim-1; a
    /// degenerate span maps to the origin instead of dividing by zero.
    fn absolute_units(pos: i64, span: i64) -> i32 {
        if span <= 0 {
            return 0;
        }
        // Round-to-nearest: truncation biased every absolute point up
        // to one Sender unit low, compounding with the other hops.
        (((pos.clamp(0, span) * 65535) + span / 2) / span)
            .clamp(i64::from(i32::MIN), i64::from(i32::MAX)) as i32
    }

    /// One absolute mouse-move INPUT for a logical point inside a
    /// `target`-sized screen. Windows maps 0..65535 onto the primary
    /// monitor's physical pixels, so DPI scaling cancels: the logical
    /// point lands on the same logical pixel regardless of scale.
    fn absolute_move_input(pos: (i64, i64), target: (u32, u32)) -> INPUT {
        let span_x = i64::from(target.0) - 1;
        let span_y = i64::from(target.1) - 1;
        INPUT {
            r#type: INPUT_MOUSE,
            Anonymous: INPUT_0 {
                mi: MOUSEINPUT {
                    dx: absolute_units(pos.0, span_x),
                    dy: absolute_units(pos.1, span_y),
                    mouseData: 0,
                    dwFlags: MOUSEEVENTF_ABSOLUTE | MOUSEEVENTF_MOVE,
                    time: 0,
                    dwExtraInfo: crate::ECHO_TAG,
                },
            },
        }
    }

    /// Explicit opt-out for every absolute-motion path
    /// (`THEKVM_ABSOLUTE_MOTION=0`). The default is absolute: the tracked
    /// cursor and the visible one must agree, or edge truth, return
    /// timing, and speed all drift with the receiver's ballistics curve.
    fn absolute_disabled() -> bool {
        static DISABLED: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
        *DISABLED
            .get_or_init(|| std::env::var("THEKVM_ABSOLUTE_MOTION").is_ok_and(|value| value == "0"))
    }

    /// Map a coordinate across pixel spaces, edges preserved (0 maps to
    /// 0, last source pixel to last target pixel). Pure for tests.
    fn map_span(value: u32, from_span: u32, to_span: u32) -> u32 {
        if from_span <= 1 || to_span <= 1 {
            return 0;
        }
        ((u64::from(value.min(from_span - 1)) * u64::from(to_span - 1)
            + u64::from(from_span - 1) / 2)
            / u64::from(from_span - 1)) as u32
    }

    /// System DPI for scaling (helpers run per-monitor-aware, so cursor
    /// APIs speak PHYSICAL pixels while the daemon speaks LOGICAL).
    /// Once per process; 96 (100%) when the API is unavailable.
    pub fn display_dpi() -> u32 {
        use windows::Win32::UI::HiDpi::GetDpiForSystem;
        static DPI: std::sync::OnceLock<u32> = std::sync::OnceLock::new();
        *DPI.get_or_init(|| {
            let dpi = unsafe { GetDpiForSystem() };
            if dpi == 0 {
                96
            } else {
                dpi
            }
        })
    }

    /// Physical primary dims in px (DPI-aware metrics). None when the
    /// platform exposes no truth.
    pub fn display_physical_dims() -> Option<(u32, u32)> {
        primary_dims().and_then(|(w, h)| (w > 0 && h > 0).then_some((w as u32, h as u32)))
    }

    /// Logical (DPI-unscaled) primary dims: the coordinate space the
    /// daemon's warps arrive in. Physical metrics divided by the DPI
    /// scale; unknown metrics map to None (callers fall back 1:1).
    pub fn display_logical_dims() -> Option<(u32, u32)> {
        let (width, height) = primary_dims()?;
        let dpi = u64::from(display_dpi());
        if dpi == 0 {
            return None;
        }
        Some((
            ((u64::from(width as u32) * 96 + dpi / 2) / dpi) as u32,
            ((u64::from(height as u32) * 96 + dpi / 2) / dpi) as u32,
        ))
    }

    /// Scale a daemon-logical warp point into the physical pixels this
    /// (DPI-aware) helper's SetCursorPos expects. Pure for tests.
    pub fn scale_warp_to_physical(x: u32, y: u32, dpi: u32) -> (i32, i32) {
        if dpi == 0 {
            return (x.min(i32::MAX as u32) as i32, y.min(i32::MAX as u32) as i32);
        }
        (
            (((u64::from(x) * u64::from(dpi) + 48) / 96).min(u64::from(i32::MAX as u32)) as i32),
            (((u64::from(y) * u64::from(dpi) + 48) / 96).min(u64::from(i32::MAX as u32)) as i32),
        )
    }

    fn primary_dims() -> Option<(i32, i32)> {
        static DIMS: std::sync::OnceLock<Option<(i32, i32)>> = std::sync::OnceLock::new();
        *DIMS.get_or_init(|| {
            let w = unsafe { GetSystemMetrics(SM_CXSCREEN) };
            let h = unsafe { GetSystemMetrics(SM_CYSCREEN) };
            (w > 0 && h > 0).then_some((w, h))
        })
    }

    fn single_monitor() -> bool {
        static SINGLE: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
        *SINGLE.get_or_init(|| unsafe { GetSystemMetrics(SM_CMONITORS) } == 1)
    }

    /// True when the LEGACY relative-Input integration may ride absolute
    /// injection on this machine: one monitor and a sane announced target,
    /// AND the operator opted in with THEKVM_ABSOLUTE_MOTION=1. Live motion
    /// no longer depends on this: the receiver places the tracked cursor
    /// explicitly (see place_absolute), and this integration is only the
    /// fallback for a helper that cannot place. Kept opt-in because the
    /// proportional mapping historically left injected input working only
    /// inside one foreground window on at least one machine
    /// (LAPTOP-A1JUOKI0); the explicit placement path is verified
    /// separately.
    fn absolute_eligible(target: (u32, u32)) -> bool {
        static OPTED_IN: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
        let opted_in = *OPTED_IN.get_or_init(|| {
            std::env::var("THEKVM_ABSOLUTE_MOTION")
                .ok()
                .is_some_and(|v| v == "1")
        });
        opted_in && single_monitor() && target.0 >= 2 && target.1 >= 2
    }

    /// Pure verdict behind absolute_detail (state injected for tests):
    /// no target, multi-monitor, or armed with the remote dims. Mirrors
    /// absolute_eligible exactly — keep the two in sync when either
    /// changes.
    fn describe_absolute(target: Option<(u32, u32)>, single: bool) -> String {
        // The setter only ever stores sane dims; a degenerate announce
        // reads as "no target" here too, so the verdict can never claim
        // armed on a target the injector itself would refuse.
        let Some((width, height)) = target.filter(|(w, h)| *w >= 2 && *h >= 2) else {
            return "relative: no target announced".to_owned();
        };
        if !single {
            return "relative: multi-monitor".to_owned();
        }
        format!("absolute armed remote {width}x{height}")
    }

    /// OS-level pinch-zoom gesture state. A remote trackpad pinch arrives
    /// as `Pinch` deltas (see `inject_pinch`) and renders by default as a
    /// real two-finger touch gesture at the cursor (InjectTouchInput): the
    /// viewport pinch-zoom that a local trackpad pinch produces in
    /// Chrome/Edge — optical zoom anchored at the cursor, no layout
    /// reflow, no zoom badge in the address bar, nothing persisted
    /// per-site. Ctrl+wheel is only the degraded fallback (touch
    /// unavailable) or an explicit opt-out (`THEKVM_WHEEL_PINCH=1`): it
    /// renders the browser page zoom instead (layout reflows, zoom badge
    /// appears, level sticks per site), which is a different gesture.
    /// True HID-level precision-touchpad emulation (usage page 0x0D
    /// reports) is impossible from user mode — it needs a kernel
    /// virtual-HID driver.
    #[derive(Debug)]
    struct PinchTouch {
        /// Touch contacts are currently down on the local desktop.
        active: bool,
        /// Current contact separation in px (grows = zoom in).
        separation_px: f64,
        /// Gesture midpoint in physical screen px (cursor at gesture start).
        center: (i32, i32),
        /// Last gesture update; a stale active gesture (lost PinchEnd)
        /// lifts its contacts instead of sticking them.
        last_update: Option<std::time::Instant>,
        /// Touch-injection frame counter.
        frame: u32,
        /// InitializeTouchInjection verdict: None = untried yet.
        touch_ready: Option<bool>,
        /// Degraded Ctrl+wheel fallback hold (touch unavailable only).
        fallback_ctrl: bool,
        /// The degraded-fallback journal line fires once, never per event.
        fallback_warned: bool,
    }

    impl Default for PinchTouch {
        fn default() -> Self {
            Self {
                active: false,
                separation_px: 120.0,
                center: (0, 0),
                last_update: None,
                frame: 0,
                touch_ready: None,
                fallback_ctrl: false,
                fallback_warned: false,
            }
        }
    }

    /// Contact separation after a pinch delta. Pure for tests. Deltas are
    /// 120ths of finger spread; a gentle gain plus a per-event clamp keeps
    /// a slight two-finger slide a slight zoom (not a full-page leap):
    /// small deltas track proportionally, pathological single-event spikes
    /// clamp instead of teleporting the contacts. Calmed again (0.018->0.014,
    /// 8->6px) alongside the capture-side engage/gain cut: the old gain
    /// turned a slight slide into a full-page leap.
    fn pinch_separation(current_px: f64, delta_120ths: i32) -> f64 {
        const PX_PER_UNIT: f64 = 0.014;
        const MAX_STEP_PX: f64 = 6.0;
        const MIN_SEPARATION_PX: f64 = 40.0;
        const MAX_SEPARATION_PX: f64 = 700.0;
        let step = (f64::from(delta_120ths) * PX_PER_UNIT).clamp(-MAX_STEP_PX, MAX_STEP_PX);
        (current_px + step).clamp(MIN_SEPARATION_PX, MAX_SEPARATION_PX)
    }

    /// Contact x positions for a separation around a center. Pure for
    /// tests: symmetric horizontal pair, exactly like two fingers.
    fn pinch_contacts(center_x: i32, separation_px: f64) -> (i32, i32) {
        let half = (separation_px / 2.0).round() as i32;
        (center_x - half, center_x + half)
    }

    impl Win32Injector {
        pub fn create() -> Result<Self, PlatformError> {
            Ok(Self {
                pressed_keys: Mutex::new(BTreeSet::new()),
                pressed_buttons: Mutex::new(BTreeSet::new()),
                absolute: Mutex::new(AbsoluteState::default()),
                pinch: Mutex::new(PinchTouch::default()),
                wheel_debt: Mutex::new((0, 0)),
            })
        }

        /// Arm absolute motion for the drive target (px). Called on every
        /// entry warp via SetTargetSize; a zero/degenerate target disables
        /// (falls back to relative on the next event). The dims are the
        /// REMOTE (driver-side) logical screen: the accumulator tracks
        /// the remote cursor and each event injects the same fraction
        /// locally, so local physical size never matters.
        pub fn set_absolute_target(&self, width: u32, height: u32) {
            if let Ok(mut guard) = self.absolute.lock() {
                guard.target = (width >= 2 && height >= 2).then_some((width, height));
            }
        }

        /// Re-anchor the absolute accumulator to an entry warp
        /// destination. The warp arrives in LOCAL-logical pixels (the
        /// daemon's space); map it into the remote space both sides
        /// integrate in. Unknown local dims fall back 1:1 (today's
        /// behavior on unscaled primaries).
        pub fn note_warp(&self, x: u32, y: u32) {
            if let Ok(mut guard) = self.absolute.lock() {
                let Some((remote_width, remote_height)) = guard.target else {
                    guard.pos = (i64::from(x), i64::from(y));
                    return;
                };
                match display_logical_dims() {
                    Some((local_width, local_height)) => {
                        guard.pos = (
                            i64::from(map_span(x, local_width, remote_width)),
                            i64::from(map_span(y, local_height, remote_height)),
                        );
                    }
                    None => {
                        guard.pos = (i64::from(x), i64::from(y));
                    }
                }
            }
        }

        /// Render one pinch-delta. DEFAULT is a real two-finger touch
        /// gesture at the cursor (viewport pinch-zoom: optical zoom
        /// anchored at the cursor, no reflow, no address-bar badge —
        /// what a local trackpad pinch does in Chrome/Edge). Touch
        /// failures degrade INSIDE this function to Ctrl+wheel (page
        /// zoom) so a gesture never fails the send; `THEKVM_WHEEL_PINCH=1`
        /// forces the page-zoom rendering for comparison. A gesture must
        /// never kill the session.
        pub fn inject_pinch(&self, delta: i32) -> Result<(), PlatformError> {
            let mut pinch = self
                .pinch
                .lock()
                .map_err(|_| PlatformError::Win32("pinch state lock poisoned".into()))?;
            // Explicit opt-out: page zoom instead of viewport zoom.
            if std::env::var("THEKVM_WHEEL_PINCH").as_deref() == Ok("1") {
                return self.fallback_pinch_wheel(&mut pinch, delta);
            }
            if pinch.touch_ready.is_none() {
                let ready = unsafe { InitializeTouchInjection(2, TOUCH_FEEDBACK_NONE) }.is_ok();
                pinch.touch_ready = Some(ready);
            }
            if pinch.touch_ready != Some(true) {
                return self.fallback_pinch_wheel(&mut pinch, delta);
            }
            let now = std::time::Instant::now();
            if pinch.active
                && pinch.last_update.is_some_and(|when| {
                    now.duration_since(when) > std::time::Duration::from_secs(2)
                })
            {
                let _ = Self::inject_touch_pair(&pinch, POINTER_FLAG_UP);
                pinch.active = false;
            }
            if !pinch.active {
                let Some(center) = Self::cursor_physical() else {
                    return self.fallback_pinch_wheel(&mut pinch, delta);
                };
                pinch.center = center;
                pinch.separation_px = 120.0;
                if let Err(error) = Self::inject_touch_pair(&pinch, POINTER_FLAG_DOWN) {
                    pinch.active = false;
                    tracing::warn!(%error, "pinch touch DOWN failed; degrading gesture to Ctrl+wheel");
                    return self.fallback_pinch_wheel(&mut pinch, delta);
                }
                pinch.active = true;
            }
            pinch.separation_px = pinch_separation(pinch.separation_px, delta);
            pinch.frame = pinch.frame.wrapping_add(1);
            if let Err(error) = Self::inject_touch_pair(&pinch, POINTER_FLAG_UPDATE) {
                let _ = Self::inject_touch_pair(&pinch, POINTER_FLAG_UP);
                pinch.active = false;
                tracing::warn!(%error, "pinch touch UPDATE failed; degrading gesture to Ctrl+wheel");
                return self.fallback_pinch_wheel(&mut pinch, delta);
            }
            pinch.last_update = Some(now);
            Ok(())
        }

        /// Lift pinch contacts / release the fallback Ctrl. Best-effort
        /// and silent: called on gesture end and session teardown, where
        /// there is nothing useful left to fail with.
        pub fn end_pinch(&self) {
            let Ok(mut pinch) = self.pinch.lock() else {
                return;
            };
            if pinch.active {
                let _ = Self::inject_touch_pair(&pinch, POINTER_FLAG_UP);
                pinch.active = false;
            }
            if pinch.fallback_ctrl {
                const HID_LEFT_CTRL: u16 = 0xe0;
                let up = keybd_input(0, 0x1d, false, false);
                let sent = unsafe { SendInput(&[up], std::mem::size_of::<INPUT>() as i32) };
                if sent == 1 {
                    if let Ok(mut held) = self.pressed_keys.lock() {
                        held.remove(&HID_LEFT_CTRL);
                    }
                }
                pinch.fallback_ctrl = false;
            }
        }

        /// Whether a key is currently held in this injector. Feeds the
        /// receiver-side pinch fallback so the synthetic zoom Ctrl never
        /// fights a physically held one.
        pub fn key_pressed(&self, usage: HidUsage) -> bool {
            self.pressed_keys
                .lock()
                .map(|held| held.contains(&usage))
                .unwrap_or(false)
        }

        /// Current cursor in physical screen px (touch injection speaks
        /// physical pixels; the entry warp already placed the cursor).
        /// Multi-monitor negative origins pass through untouched.
        fn cursor_physical() -> Option<(i32, i32)> {
            let mut point = POINT::default();
            unsafe { GetCursorPos(&mut point) }.ok()?;
            Some((point.x, point.y))
        }

        /// One touch frame: the symmetric contact pair for the gesture
        /// state, with the lifecycle phase (DOWN / UPDATE / UP). UP drops
        /// INCONTACT (the touch is gone); DOWN/UPDATE carry it.
        fn inject_touch_pair(
            state: &PinchTouch,
            phase: POINTER_FLAGS,
        ) -> Result<(), PlatformError> {
            fn contact(
                id: u32,
                x: i32,
                y: i32,
                frame: u32,
                flags: POINTER_FLAGS,
            ) -> POINTER_TOUCH_INFO {
                POINTER_TOUCH_INFO {
                    pointerInfo: POINTER_INFO {
                        pointerType: PT_TOUCH,
                        pointerId: id,
                        frameId: frame,
                        pointerFlags: flags,
                        sourceDevice: HANDLE::default(),
                        hwndTarget: HWND::default(),
                        ptPixelLocation: POINT { x, y },
                        ptHimetricLocation: POINT { x, y },
                        ptPixelLocationRaw: POINT { x, y },
                        ptHimetricLocationRaw: POINT { x, y },
                        dwTime: 0,
                        historyCount: 0,
                        InputData: 0,
                        dwKeyStates: 0,
                        PerformanceCount: 0,
                        ButtonChangeType: POINTER_CHANGE_NONE,
                    },
                    touchFlags: TOUCH_FLAG_NONE,
                    touchMask: TOUCH_MASK_CONTACTAREA
                        | TOUCH_MASK_ORIENTATION
                        | TOUCH_MASK_PRESSURE,
                    rcContact: RECT {
                        left: x - 2,
                        top: y - 2,
                        right: x + 2,
                        bottom: y + 2,
                    },
                    rcContactRaw: RECT {
                        left: x - 2,
                        top: y - 2,
                        right: x + 2,
                        bottom: y + 2,
                    },
                    orientation: 90,
                    pressure: 32000,
                }
            }
            let flags = if phase == POINTER_FLAG_UP {
                POINTER_FLAG_UP | POINTER_FLAG_INRANGE
            } else {
                phase | POINTER_FLAG_INRANGE | POINTER_FLAG_INCONTACT
            };
            let (left_x, right_x) = pinch_contacts(state.center.0, state.separation_px);
            let contacts = [
                contact(0, left_x, state.center.1, state.frame, flags),
                contact(1, right_x, state.center.1, state.frame, flags),
            ];
            unsafe { InjectTouchInput(&contacts) }
                .map_err(|error| PlatformError::Win32(format!("InjectTouchInput failed: {error}")))
        }

        /// Ctrl+wheel fallback for machines where touch injection is
        /// unavailable: the old universal behavior, with our OWN hold bit
        /// so a physically held Ctrl is never stolen or released by us.
        fn fallback_pinch_wheel(
            &self,
            pinch: &mut PinchTouch,
            delta: i32,
        ) -> Result<(), PlatformError> {
            const HID_LEFT_CTRL: u16 = 0xe0;
            if !pinch.fallback_warned {
                pinch.fallback_warned = true;
                tracing::warn!("touch injection unavailable; pinch-zoom degrades to Ctrl+wheel");
            }
            if delta != 0 {
                let physical = self
                    .pressed_keys
                    .lock()
                    .map(|held| held.contains(&HID_LEFT_CTRL))
                    .unwrap_or(false);
                if !pinch.fallback_ctrl && !physical {
                    let down = keybd_input(0, 0x1d, false, true);
                    let sent = unsafe { SendInput(&[down], std::mem::size_of::<INPUT>() as i32) };
                    if sent != 1 {
                        return Err(PlatformError::Win32(format!(
                            "pinch fallback Ctrl SendInput failed: {}",
                            unsafe { GetLastError().0 }
                        )));
                    }
                    if let Ok(mut held) = self.pressed_keys.lock() {
                        held.insert(HID_LEFT_CTRL);
                    }
                    pinch.fallback_ctrl = true;
                }
                let inputs = wheel_inputs(delta, 0);
                let sent = unsafe { SendInput(&inputs, std::mem::size_of::<INPUT>() as i32) };
                if sent as usize != inputs.len() {
                    return Err(PlatformError::Win32(format!(
                        "pinch fallback wheel SendInput failed: {}",
                        unsafe { GetLastError().0 }
                    )));
                }
            }
            Ok(())
        }

        /// Whether the latest motion_input injected absolute units.
        /// Drives the helper's per-session mode receipts (the journal
        /// proof of which path carried the drive).
        pub fn last_motion_absolute(&self) -> bool {
            self.absolute
                .lock()
                .map(|guard| guard.last_absolute)
                .unwrap_or(false)
        }

        /// Human-readable absolute-motion verdict for the journal (via
        /// the helper receipts): names WHY motion rides absolute or
        /// relative on this machine — the one line that settles
        /// dims/DPI/multi-monitor questions without remote debugging.
        pub fn absolute_detail(&self) -> String {
            let (target, single) = match self.absolute.lock() {
                Ok(guard) => (guard.target, single_monitor()),
                Err(_) => (None, false),
            };
            let mut detail = describe_absolute(target, single);
            let opted_in = std::env::var("THEKVM_ABSOLUTE_MOTION")
                .ok()
                .is_some_and(|v| v == "1");
            if !opted_in {
                detail = "relative: default (THEKVM_ABSOLUTE_MOTION unset)".to_owned();
            }
            if let Some((width, height)) = primary_dims() {
                detail.push_str(&format!(" (local {width}x{height} @{}dpi)", display_dpi()));
            }
            detail
        }

        /// Build the motion INPUT: absolute when a sane remote target is
        /// announced on a single-monitor primary (see absolute_eligible),
        /// relative otherwise. Returns None only when the motion state is
        /// unavailable (lock poisoned): the caller then skips the event
        /// rather than injecting a stale position.
        fn motion_input(&self, dx: i32, dy: i32) -> Option<INPUT> {
            let mut guard = self.absolute.lock().ok()?;
            if let Some(target) = guard.target {
                if absolute_eligible(target) {
                    guard.pos.0 += i64::from(dx);
                    guard.pos.1 += i64::from(dy);
                    guard.last_absolute = true;
                    return Some(absolute_move_input(guard.pos, target));
                }
                // Armed but not exact on this machine (multi-monitor or
                // dims drift): relative, exactly as before.
            }
            guard.last_absolute = false;
            Some(INPUT {
                r#type: INPUT_MOUSE,
                Anonymous: INPUT_0 {
                    mi: MOUSEINPUT {
                        dx,
                        dy,
                        mouseData: 0,
                        dwFlags: MOUSEEVENTF_MOVE,
                        time: 0,
                        dwExtraInfo: crate::ECHO_TAG,
                    },
                },
            })
        }

        /// Whether this machine can map an absolute placement honestly:
        /// one monitor (the normalized space covers the primary only) and
        /// no explicit opt-out. Read by the helper when it advertises
        /// `PlaceAbsolute` support, so the service never sends placements
        /// a multi-monitor receiver would refuse (which would silently
        /// drop motion).
        pub fn absolute_placement_supported(&self) -> bool {
            single_monitor() && !absolute_disabled()
        }

        /// Place the visible cursor at an exact LOCAL-logical point with
        /// absolute SendInput. Absolute motion is immune to pointer
        /// acceleration, so the receiver's visible cursor lands exactly on
        /// the position the daemon tracks instead of drifting with the
        /// ballistics curve. Returns false when this machine cannot map the
        /// point honestly (multi-monitor absolute space is primary-only
        /// here; an explicit `THEKVM_ABSOLUTE_MOTION=0` opts out), and the
        /// caller falls back to relative injection.
        pub fn place_absolute(&self, x: u32, y: u32, width: u32, height: u32) -> bool {
            if width < 2 || height < 2 || !self.absolute_placement_supported() {
                return false;
            }
            let Ok(mut guard) = self.absolute.lock() else {
                return false;
            };
            let target = (width, height);
            guard.target = Some(target);
            guard.pos = (i64::from(x.min(width - 1)), i64::from(y.min(height - 1)));
            guard.last_absolute = true;
            let input = absolute_move_input(guard.pos, target);
            drop(guard);
            let sent = unsafe { SendInput(&[input], std::mem::size_of::<INPUT>() as i32) };
            sent == 1
        }

        pub fn send(&self, event: InputEvent) -> Result<(), PlatformError> {
            // Wheel events fan out to up to two INPUTs (vertical +
            // horizontal): the old code sent only one axis and dropped the
            // other, losing diagonal trackpad scroll.
            let mut inputs: Vec<INPUT> = match event {
                InputEvent::MouseMove { dx, dy } => {
                    // Absolute when armed (ballistics-proof); relative
                    // otherwise. A poisoned motion lock skips the event
                    // rather than injecting from a stale accumulator.
                    self.motion_input(dx, dy).into_iter().collect()
                }
                InputEvent::MouseButton { button, pressed } => {
                    let (flags, mouse_data) = mouse_button_flags(button, pressed);
                    vec![INPUT {
                        r#type: INPUT_MOUSE,
                        Anonymous: INPUT_0 {
                            mi: MOUSEINPUT {
                                dx: 0,
                                dy: 0,
                                mouseData: mouse_data,
                                dwFlags: flags,
                                time: 0,
                                dwExtraInfo: crate::ECHO_TAG,
                            },
                        },
                    }]
                }
                // Detent wheel: one WHEEL_DELTA (120) per detent, both axes.
                InputEvent::Wheel(delta) => {
                    self.wheel_with_debt(delta.y as i32 * 120, delta.x as i32 * 120)
                }
                // Touchpad smooth scroll: already in 120ths, injected raw so
                // apps receive the same fine motion as local scrolling.
                InputEvent::SmoothWheel { x, y } => self.wheel_with_debt(y, x),
                // Native OS-level pinch (see inject_pinch): a real two-finger
                // touch gesture at the cursor — every gesture-aware app
                // responds exactly as to a local trackpad pinch. Touch
                // failures degrade INSIDE the driver (Ctrl+wheel tail), so
                // a gesture can never fail the send or kill the session.
                InputEvent::Pinch { delta } => {
                    self.inject_pinch(delta)?;
                    Vec::new()
                }
                InputEvent::PinchEnd => {
                    self.end_pinch();
                    Vec::new()
                }
                InputEvent::Key(key) => {
                    // Pause has an E1-prefixed make code that SendInput does
                    // not represent through KEYEVENTF_SCANCODE, and the
                    // media keys (mute/volume) have no AT scancode at all:
                    // both travel as virtual keys, which is also how the
                    // hook captures them (VK_PAUSE / VK_VOLUME_*), so the
                    // cross-device round trip is VK -> HID -> VK with no
                    // scancode in the middle.
                    let (virtual_key, scan_code, extended) = match key_virtual_key(key.usage) {
                        Some(virtual_path) => virtual_path,
                        None => {
                            // Log-and-drop unknown usages: one exotic key
                            // (macro/Fn layer from a Linux peer) must never
                            // tear down the whole receiver session.
                            let Some((scan_code, extended)) = hid_to_scan_code(key.usage) else {
                                tracing::warn!(
                                    usage = format!("{:#x}", key.usage),
                                    "dropping unsupported HID keyboard usage at Windows injector"
                                );
                                return Ok(());
                            };
                            (0, scan_code, extended)
                        }
                    };
                    let held = self
                        .pressed_keys
                        .lock()
                        .map(|pressed| pressed.contains(&key.usage))
                        .unwrap_or(false);
                    key_inputs_for(
                        virtual_key,
                        scan_code,
                        extended,
                        key.pressed,
                        held,
                        key.repeat,
                    )
                }
            };
            // Flush banked wheel travel on the next ordinary event too:
            // after a flick ends, the tail beyond the per-call bound
            // used to sit in debt until the NEXT wheel event (or
            // forever, if the user stopped scrolling) — visible as a
            // scroll that stops short, then jumps on the next flick.
            // Motion/keys piggyback the flush ahead of their own input.
            if matches!(event, InputEvent::MouseMove { .. } | InputEvent::Key(_)) {
                let flush = self.wheel_with_debt(0, 0);
                if !flush.is_empty() {
                    let mut merged = flush;
                    merged.extend(inputs);
                    inputs = merged;
                }
            }
            if inputs.is_empty() {
                return Ok(());
            }
            let sent = unsafe { SendInput(&inputs, std::mem::size_of::<INPUT>() as i32) };
            if sent as usize != inputs.len() {
                return Err(PlatformError::Win32(format!(
                    "SendInput failed: {}",
                    unsafe { GetLastError().0 }
                )));
            }
            match event {
                InputEvent::Key(key) => {
                    if let Ok(mut pressed) = self.pressed_keys.lock() {
                        if key.pressed {
                            pressed.insert(key.usage);
                        } else {
                            pressed.remove(&key.usage);
                        }
                    }
                }
                InputEvent::MouseButton {
                    button,
                    pressed: down,
                } => {
                    if let Ok(mut pressed) = self.pressed_buttons.lock() {
                        if down {
                            pressed.insert(button);
                        } else {
                            pressed.remove(&button);
                        }
                    }
                }
                _ => {}
            }
            Ok(())
        }

        /// Inject arbitrary Unicode text from a controller-only client.
        /// `paste = false` synthesizes true keystrokes with KEYEVENTF_UNICODE
        /// (one down+up per UTF-16 code unit) — works in every app, even ones
        /// that ignore WM_CHAR. `paste = true` stages the text on the clipboard
        /// and sends Ctrl+V, for apps where unicode keystrokes are unwanted.
        pub fn send_text(
            &self,
            text: &str,
            paste: bool,
            _display: Option<&str>,
        ) -> Result<(), PlatformError> {
            if paste {
                let mut clipboard = crate::clipboard::SystemClipboard::create()?;
                clipboard.set_text(text.to_owned())?;
                let ctrl_down = keybd_input(0x11, 0, false, true);
                let v_down = keybd_input(0x56, 0, false, true);
                let v_up = keybd_input(0x56, 0, false, false);
                let ctrl_up = keybd_input(0x11, 0, false, false);
                let inputs = [ctrl_down, v_down, v_up, ctrl_up];
                let sent = unsafe { SendInput(&inputs, std::mem::size_of::<INPUT>() as i32) };
                if sent as usize != inputs.len() {
                    return Err(PlatformError::Win32(format!(
                        "SendInput (paste) failed: {}",
                        unsafe { GetLastError().0 }
                    )));
                }
                return Ok(());
            }

            // One UTF-16 unit per SendInput down+up pair. The old batched call
            // stopped halfway on failure inserted a prefix, errored, and a
            // caller retry then DUPLICATED the prefix already typed. Per-unit
            // calls keep the stream exact: a refused down types nothing for
            // that unit; a refused up is retried once so no key strands down
            // repeating its character in the target app.
            fn unicode_input(unit: u16, key_up: bool) -> INPUT {
                INPUT {
                    r#type: INPUT_KEYBOARD,
                    Anonymous: INPUT_0 {
                        ki: KEYBDINPUT {
                            wVk: VIRTUAL_KEY(0),
                            wScan: unit,
                            dwFlags: if key_up {
                                KEYEVENTF_UNICODE | KEYEVENTF_KEYUP
                            } else {
                                KEYEVENTF_UNICODE
                            },
                            time: 0,
                            dwExtraInfo: crate::ECHO_TAG,
                        },
                    },
                }
            }
            let size = std::mem::size_of::<INPUT>() as i32;
            for unit in text.encode_utf16() {
                let down = unicode_input(unit, false);
                let sent = unsafe { SendInput(std::slice::from_ref(&down), size) };
                if sent == 0 {
                    return Err(PlatformError::Win32(format!(
                        "SendInput (unicode text down) failed: {}",
                        unsafe { GetLastError().0 }
                    )));
                }
                let up = unicode_input(unit, true);
                let mut sent_up = unsafe { SendInput(std::slice::from_ref(&up), size) };
                while sent_up == 0 {
                    sent_up = unsafe { SendInput(std::slice::from_ref(&up), size) };
                    if sent_up == 0 {
                        return Err(PlatformError::Win32(format!(
                            "SendInput (unicode text up) failed: {}",
                            unsafe { GetLastError().0 }
                        )));
                    }
                }
            }
            Ok(())
        }

        pub fn release_all(&self) -> Result<(), PlatformError> {
            // A session that ends mid-pinch must not leave touch contacts
            // down (or the fallback Ctrl held): lift everything first,
            // then release keys/buttons as usual. Best-effort both halves:
            // the old `?` aborted the button releases when one key release
            // failed, stranding a held button that reads as "clicks dead"
            // while motion keeps injecting. A stuck modifier/drag is the
            // freeze shape; collect the first error but always finish.
            // Flush banked wheel travel before clearing (the old code
            // cleared the debt twice and discarded it): a stall-merged
            // flick banks its tail beyond the per-call bound, and
            // dropping it here scrolled short — while letting it
            // survive detonated the tail into the next unrelated
            // scroll. Drain via the same bounded path until zero.
            for _ in 0..1024 {
                let inputs = self.wheel_with_debt(0, 0);
                if inputs.is_empty() {
                    break;
                }
                let sent = unsafe { SendInput(&inputs, std::mem::size_of::<INPUT>() as i32) };
                if sent as usize != inputs.len() {
                    break;
                }
            }
            if let Ok(mut debt) = self.wheel_debt.lock() {
                *debt = (0, 0);
            }
            self.end_pinch();
            let keys = self
                .pressed_keys
                .lock()
                .map_err(|_| PlatformError::Win32("key state lock poisoned".into()))?
                .iter()
                .copied()
                .collect::<Vec<_>>();
            let buttons = self
                .pressed_buttons
                .lock()
                .map_err(|_| PlatformError::Win32("button state lock poisoned".into()))?
                .iter()
                .copied()
                .collect::<Vec<_>>();
            let mut first_error: Option<PlatformError> = None;
            for usage in keys {
                if let Err(error) = self.send(InputEvent::Key(kvm_core::KeyEvent {
                    usage,
                    pressed: false,
                    repeat: false,
                })) {
                    first_error.get_or_insert(error);
                }
            }
            for button in buttons {
                if let Err(error) = self.send(InputEvent::MouseButton {
                    button,
                    pressed: false,
                }) {
                    first_error.get_or_insert(error);
                }
            }
            if let Some(error) = first_error {
                return Err(error);
            }
            Ok(())
        }
    }

    impl Drop for Win32Injector {
        fn drop(&mut self) {
            let _ = self.release_all();
        }
    }

    impl Win32Injector {
        /// Wheel injection with debt carry: merge banked travel, send
        /// at most the per-call bound (100 notches/axis, see
        /// `wheel_chunks`), and bank the remainder for the next call
        /// instead of clamping it away.
        fn wheel_with_debt(&self, vertical_120ths: i32, horizontal_120ths: i32) -> Vec<INPUT> {
            const BOUND: i32 = 120 * 100;
            let mut debt = self
                .wheel_debt
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            let total_y = debt.1.saturating_add(vertical_120ths);
            let total_x = debt.0.saturating_add(horizontal_120ths);
            let send_y = total_y.clamp(-BOUND, BOUND);
            let send_x = total_x.clamp(-BOUND, BOUND);
            debt.1 = total_y - send_y;
            debt.0 = total_x - send_x;
            drop(debt);
            wheel_inputs(send_y, send_x)
        }
    }

    /// Split one scroll axis into per-notch chunks (each within
    /// [-120, 120]) for `wheel_inputs`. Pure for tests. Apps accumulate
    /// wheel deltas toward whole notches, so chunking preserves the exact
    /// total while letting the OS deliver it as N smooth messages instead
    /// of one jump. Absurd deltas saturate at 100 notches per axis: beyond
    /// any real gesture, this only bounds one SendInput call against a
    /// pathological flood sum.
    fn wheel_chunks(delta_120ths: i32) -> Vec<i32> {
        const NOTCH: i32 = 120;
        const MAX_NOTCHES: i32 = 100;
        let clamped = delta_120ths.clamp(-NOTCH * MAX_NOTCHES, NOTCH * MAX_NOTCHES);
        if clamped == 0 {
            return Vec::new();
        }
        let sign = clamped.signum();
        let mut remaining = clamped.abs();
        let mut chunks = Vec::new();
        while remaining > 0 {
            let take = remaining.min(NOTCH);
            chunks.push(sign * take);
            remaining -= take;
        }
        chunks
    }

    /// One INPUT per non-zero scroll axis, in 120ths (WHEEL_DELTA units).
    /// A zero axis sends nothing: a zero-amount wheel INPUT is wire noise
    /// that some apps still scroll on.
    ///
    /// Large deltas are split into per-notch INPUTs (see `wheel_chunks`):
    /// apps accumulate wheel messages, so one 3840-unit INPUT scrolls as a
    /// single violent jump while thirty-two 120-unit INPUTs in the same
    /// SendInput call scroll as the smooth glide the sender captured.
    fn wheel_inputs(vertical_120ths: i32, horizontal_120ths: i32) -> Vec<INPUT> {
        let mut inputs = Vec::new();
        for chunk in wheel_chunks(vertical_120ths) {
            inputs.push(INPUT {
                r#type: INPUT_MOUSE,
                Anonymous: INPUT_0 {
                    mi: MOUSEINPUT {
                        dx: 0,
                        dy: 0,
                        mouseData: chunk as u32,
                        dwFlags: MOUSEEVENTF_WHEEL,
                        time: 0,
                        dwExtraInfo: crate::ECHO_TAG,
                    },
                },
            });
        }
        for chunk in wheel_chunks(horizontal_120ths) {
            inputs.push(INPUT {
                r#type: INPUT_MOUSE,
                Anonymous: INPUT_0 {
                    mi: MOUSEINPUT {
                        dx: 0,
                        dy: 0,
                        mouseData: chunk as u32,
                        dwFlags: MOUSEEVENTF_HWHEEL,
                        time: 0,
                        dwExtraInfo: crate::ECHO_TAG,
                    },
                },
            });
        }
        inputs
    }

    /// One keyboard INPUT for a press/release transition. Pure
    /// constructor so the hold/repeat/tap composition below stays
    /// testable without touching SendInput.
    fn keybd_input(virtual_key: u16, scan_code: u16, extended: bool, pressed: bool) -> INPUT {
        let mut flags = if scan_code == 0 {
            Default::default()
        } else {
            KEYEVENTF_SCANCODE
        };
        if !pressed {
            flags |= KEYEVENTF_KEYUP;
        }
        if extended {
            flags |= KEYEVENTF_EXTENDEDKEY;
        }
        INPUT {
            r#type: INPUT_KEYBOARD,
            Anonymous: INPUT_0 {
                ki: KEYBDINPUT {
                    wVk: VIRTUAL_KEY(virtual_key),
                    wScan: scan_code,
                    dwFlags: flags,
                    time: 0,
                    dwExtraInfo: crate::ECHO_TAG,
                },
            },
        }
    }

    /// How one incoming key transition renders, given whether the usage
    /// is already held. Pure so the repeat contract is unit-tested:
    /// fresh presses hold (modifiers/shortcuts intact), releases lift,
    /// and repeats on held keys re-tap atomically (UP then DOWN in one
    /// SendInput): one more char per repeat, while the hold still reads
    /// unbroken to async-state readers (games) and modifiers. Needed
    /// because Windows never auto-repeats an injected hold (proven: a
    /// 3s injected hold deletes one char).
    ///
    /// A press that is NOT marked repeat while the key is already held is
    /// a duplicate, not a second keystroke (a capture glitch or a lost
    /// release): re-tapping it would type an extra character, so it is
    /// ignored. Genuine re-presses after a loss are restored by the
    /// release reconcile (StateSync releases everything first).
    fn key_inputs_for(
        virtual_key: u16,
        scan_code: u16,
        extended: bool,
        pressed: bool,
        held: bool,
        repeat: bool,
    ) -> Vec<INPUT> {
        if pressed && held {
            if !repeat {
                return Vec::new();
            }
            vec![
                keybd_input(virtual_key, scan_code, extended, false),
                keybd_input(virtual_key, scan_code, extended, true),
            ]
        } else {
            vec![keybd_input(virtual_key, scan_code, extended, pressed)]
        }
    }

    fn mouse_button_flags(
        button: MouseButton,
        pressed: bool,
    ) -> (
        windows::Win32::UI::Input::KeyboardAndMouse::MOUSE_EVENT_FLAGS,
        u32,
    ) {
        match (button, pressed) {
            (MouseButton::Left, true) => (MOUSEEVENTF_LEFTDOWN, 0),
            (MouseButton::Left, false) => (MOUSEEVENTF_LEFTUP, 0),
            (MouseButton::Right, true) => (MOUSEEVENTF_RIGHTDOWN, 0),
            (MouseButton::Right, false) => (MOUSEEVENTF_RIGHTUP, 0),
            (MouseButton::Middle, true) => (MOUSEEVENTF_MIDDLEDOWN, 0),
            (MouseButton::Middle, false) => (MOUSEEVENTF_MIDDLEUP, 0),
            (MouseButton::Back, true) => (MOUSEEVENTF_XDOWN, 1),
            (MouseButton::Back, false) => (MOUSEEVENTF_XUP, 1),
            (MouseButton::Forward, true) => (MOUSEEVENTF_XDOWN, 2),
            (MouseButton::Forward, false) => (MOUSEEVENTF_XUP, 2),
        }
    }

    /// Convert USB HID usages to Set 1 scan codes. Scan-code injection keeps
    /// the receiver's keyboard layout in charge instead of hard-coding US
    /// virtual-key meanings into the protocol.
    /// Virtual-key escape hatch for usages SendInput cannot express as AT
    /// scancodes: Pause (E1 prefix) and the media keys (mute/volume up /
    /// volume down). Returns (virtual_key, scan_code = 0, extended);
    /// None means "use the scancode table". The codes mirror hid_from_vk
    /// in capture, so F-row media keys round-trip VK -> HID -> VK.
    fn key_virtual_key(usage: u16) -> Option<(u16, u16, bool)> {
        Some(match usage {
            0x48 => (0x13, 0, false), // Pause -> VK_PAUSE
            0x7f => (0xAD, 0, false), // mute -> VK_VOLUME_MUTE
            0x80 => (0xAF, 0, false), // volume up -> VK_VOLUME_UP
            0x81 => (0xAE, 0, false), // volume down -> VK_VOLUME_DOWN
            _ => return None,
        })
    }

    fn hid_to_scan_code(usage: u16) -> Option<(u16, bool)> {
        Some(match usage {
            0x04 => (0x1e, false),
            0x05 => (0x30, false),
            0x06 => (0x2e, false),
            0x07 => (0x20, false),
            0x08 => (0x12, false),
            0x09 => (0x21, false),
            0x0a => (0x22, false),
            0x0b => (0x23, false),
            0x0c => (0x17, false),
            0x0d => (0x24, false),
            0x0e => (0x25, false),
            0x0f => (0x26, false),
            0x10 => (0x32, false),
            0x11 => (0x31, false),
            0x12 => (0x18, false),
            0x13 => (0x19, false),
            0x14 => (0x10, false),
            0x15 => (0x13, false),
            0x16 => (0x1f, false),
            0x17 => (0x14, false),
            0x18 => (0x16, false),
            0x19 => (0x2f, false),
            0x1a => (0x11, false),
            0x1b => (0x2d, false),
            0x1c => (0x15, false),
            0x1d => (0x2c, false),
            0x1e => (0x02, false),
            0x1f => (0x03, false),
            0x20 => (0x04, false),
            0x21 => (0x05, false),
            0x22 => (0x06, false),
            0x23 => (0x07, false),
            0x24 => (0x08, false),
            0x25 => (0x09, false),
            0x26 => (0x0a, false),
            0x27 => (0x0b, false),
            0x28 => (0x1c, false),
            0x29 => (0x01, false),
            0x2a => (0x0e, false),
            0x2b => (0x0f, false),
            0x2c => (0x39, false),
            0x2d => (0x0c, false),
            0x2e => (0x0d, false),
            0x2f => (0x1a, false),
            0x30 => (0x1b, false),
            0x31 => (0x2b, false),
            0x33 => (0x27, false),
            0x34 => (0x28, false),
            0x35 => (0x29, false),
            0x36 => (0x33, false),
            0x37 => (0x34, false),
            0x38 => (0x35, false),
            0x39 => (0x3a, false),
            0x3a..=0x44 => (0x3b + (usage - 0x3a), false),
            0x45 => (0x58, false),
            0x46 => (0x37, true),
            0x47 => (0x46, false),
            0x49 => (0x52, true),
            0x4a => (0x47, true),
            0x4b => (0x4b, true),
            0x4c => (0x53, true),
            0x4d => (0x4d, true),
            0x4e => (0x51, true),
            0x4f => (0x4d, true),
            0x50 => (0x4b, true),
            0x51 => (0x50, true),
            0x52 => (0x48, true),
            0x53 => (0x45, true), // NumLock: extended E0 45 (Pause goes via VK path)
            0x54 => (0x35, true),
            0x55 => (0x37, false),
            0x56 => (0x4a, false),
            0x57 => (0x4e, false),
            0x58 => (0x1c, true),
            0x59 => (0x4f, false),
            0x5a => (0x50, false),
            0x5b => (0x51, false),
            0x5c => (0x4b, false),
            0x5d => (0x4c, false),
            0x5e => (0x4d, false),
            0x5f => (0x47, false),
            0x60 => (0x48, false),
            0x61 => (0x49, false),
            0x62 => (0x52, false),
            0x63 => (0x53, false),
            0x64 => (0x56, false),
            0x65 => (0x5d, true),
            0x68..=0x72 => (0x64 + (usage - 0x68), false),
            0x73 => (0x76, false),
            0xe0 => (0x1d, false),
            0xe1 => (0x2a, false),
            0xe2 => (0x38, false),
            0xe3 => (0x5b, true),
            0xe4 => (0x1d, true),
            0xe5 => (0x36, false),
            0xe6 => (0x38, true),
            0xe7 => (0x5c, true),
            _ => return None,
        })
    }

    #[cfg(test)]
    mod tests {
        use super::hid_to_scan_code;
        use super::key_virtual_key;

        #[test]
        fn wheel_chunks_split_large_deltas_into_notches() {
            // Small glides pass through untouched; folded bursts split
            // into per-notch pieces with the exact total preserved, so
            // the OS delivers smooth motion instead of one jump.
            assert_eq!(super::wheel_chunks(0), Vec::<i32>::new());
            assert_eq!(super::wheel_chunks(120), vec![120]);
            assert_eq!(super::wheel_chunks(60), vec![60]);
            assert_eq!(super::wheel_chunks(300), vec![120, 120, 60]);
            assert_eq!(super::wheel_chunks(-250), vec![-120, -120, -10]);
            // Pathological floods saturate instead of building a
            // thousand-INPUT SendInput call; direction is preserved.
            let huge = super::wheel_chunks(1_000_000);
            assert_eq!(huge.len(), 100);
            assert!(huge.iter().all(|chunk| *chunk == 120));
            assert_eq!(super::wheel_chunks(-1_000_000).iter().sum::<i32>(), -12000);
        }

        #[test]
        fn pinch_separation_tracks_deltas_within_clamps() {
            // Symmetric contacts around the center; separation grows with
            // zoom-in deltas, shrinks with zoom-out, and clamps instead of
            // running away on a pathological flood. Calmed gain: 120 units
            // earn 3px (not 9.6), spikes clamp to 10px (not 30).
            assert_eq!(super::pinch_contacts(960, 120.0), (900, 1020));
            assert!((super::pinch_separation(120.0, 120) - 121.68).abs() < 1e-9);
            assert!((super::pinch_separation(120.0, -120) - 118.32).abs() < 1e-9);
            assert!((super::pinch_separation(120.0, 0) - 120.0).abs() < 1e-9);
            // Single-event spikes clamp to a 10px step instead of leaping.
            assert!((super::pinch_separation(120.0, 10_000) - 126.0).abs() < 1e-9);
            assert!((super::pinch_separation(120.0, -10_000) - 114.0).abs() < 1e-9);
            assert!((super::pinch_separation(690.0, 10_000) - 696.0).abs() < 1e-9);
            assert!((super::pinch_separation(50.0, -10_000) - 44.0).abs() < 1e-9);
        }

        #[test]
        fn uses_physical_scan_codes_for_common_keys() {
            assert_eq!(hid_to_scan_code(0x04), Some((0x1e, false))); // A
            assert_eq!(hid_to_scan_code(0x1e), Some((0x02, false))); // 1
            assert_eq!(hid_to_scan_code(0xe4), Some((0x1d, true))); // right Ctrl
            assert_eq!(hid_to_scan_code(0x4f), Some((0x4d, true))); // right arrow
            assert_eq!(hid_to_scan_code(0x59), Some((0x4f, false))); // keypad 1
            assert_eq!(hid_to_scan_code(0x58), Some((0x1c, true))); // keypad Enter
            assert_eq!(hid_to_scan_code(0x73), Some((0x76, false))); // F24
            assert_eq!(hid_to_scan_code(0x65), Some((0x5d, true))); // application
        }

        #[test]
        fn full_letter_rows_and_win_keys_emit_exact_scans() {
            // (USB HID usage, scan code, extended, key). The reverse trip:
            // Mint driving Windows must land the same physical keys.
            let pairs: &[(u16, (u16, bool), &str)] = &[
                (0x04, (0x1e, false), "A"),
                (0x05, (0x30, false), "B"),
                (0x06, (0x2e, false), "C"),
                (0x07, (0x20, false), "D"),
                (0x08, (0x12, false), "E"),
                (0x09, (0x21, false), "F"),
                (0x0a, (0x22, false), "G"),
                (0x0b, (0x23, false), "H"),
                (0x0c, (0x17, false), "I"),
                (0x0d, (0x24, false), "J"),
                (0x0e, (0x25, false), "K"),
                (0x0f, (0x26, false), "L"),
                (0x10, (0x32, false), "M"),
                (0x11, (0x31, false), "N"),
                (0x12, (0x18, false), "O"),
                (0x13, (0x19, false), "P"),
                (0x14, (0x10, false), "Q"),
                (0x15, (0x13, false), "R"),
                (0x16, (0x1f, false), "S"),
                (0x17, (0x14, false), "T"),
                (0x18, (0x16, false), "U"),
                (0x19, (0x2f, false), "V"),
                (0x1a, (0x11, false), "W"),
                (0x1b, (0x2d, false), "X"),
                (0x1c, (0x15, false), "Y"),
                (0x1d, (0x2c, false), "Z"),
                (0xe3, (0x5b, true), "LWin"),
                (0xe7, (0x5c, true), "RWin"),
                (0xe0, (0x1d, false), "LCtrl"),
                (0xe2, (0x38, false), "LAlt"),
                (0x47, (0x46, false), "ScrollLock"),
            ];
            for (usage, scan, name) in pairs {
                assert_eq!(hid_to_scan_code(*usage), Some(*scan), "key {name}");
            }
        }

        #[test]
        fn absolute_units_span_the_full_range() {
            // 1536-wide target: origin maps to 0, far edge to 65535,
            // midpoint near half scale; out-of-range clamps; degenerate
            // spans map to the origin instead of dividing by zero.
            assert_eq!(super::absolute_units(0, 1535), 0);
            assert_eq!(super::absolute_units(1535, 1535), 65535);
            assert_eq!(super::absolute_units(767, 1535), 32746);
            assert_eq!(super::absolute_units(-40, 1535), 0);
            assert_eq!(super::absolute_units(99999, 1535), 65535);
            assert_eq!(super::absolute_units(100, 0), 0);
            assert_eq!(super::absolute_units(100, -5), 0);
        }

        #[test]
        fn motion_without_target_stays_relative() {
            // No SetTargetSize seen (or a degenerate one): byte-identical
            // relative motion to every previous release — the fail-open
            // path for multi-monitor machines and missing announces.
            let injector = super::Win32Injector::create().unwrap();
            injector.set_absolute_target(0, 0);
            let input = injector.motion_input(3, -2).unwrap();
            let mouse = unsafe { input.Anonymous.mi };
            assert_eq!(mouse.dx, 3);
            assert_eq!(mouse.dy, -2);
            assert_eq!(
                mouse.dwFlags,
                super::MOUSEEVENTF_MOVE,
                "relative motion must not carry ABSOLUTE"
            );
        }

        #[test]
        fn describe_absolute_names_every_verdict() {
            // The journal line operators read: each shape names its cause.
            // Fractions arm on any sane remote target — only a missing
            // target or multi-monitor pins relative now (DPI scaling and
            // mismatched peer sizes ride absolute, by design).
            use super::describe_absolute;
            assert_eq!(
                describe_absolute(None, true),
                "relative: no target announced"
            );
            assert_eq!(
                describe_absolute(Some((1536, 864)), false),
                "relative: multi-monitor"
            );
            assert_eq!(
                describe_absolute(Some((1536, 864)), true),
                "absolute armed remote 1536x864"
            );
            assert_eq!(
                describe_absolute(Some((1, 864)), true),
                "relative: no target announced"
            );
        }

        #[test]
        fn span_mapping_preserves_edges() {
            // Remote-logical to local-logical for warp anchoring: edges
            // stay edges, midpoints stay proportional, degenerate spans
            // map to the origin instead of dividing by zero.
            use super::map_span;
            assert_eq!(map_span(0, 1536, 864), 0);
            assert_eq!(map_span(1535, 1536, 864), 863);
            assert_eq!(map_span(767, 1536, 864), 431);
            assert_eq!(map_span(99999, 1536, 864), 863);
            assert_eq!(map_span(100, 0, 864), 0);
            assert_eq!(map_span(100, 1536, 1), 0);
        }

        #[test]
        fn warp_scaling_converts_logical_to_physical() {
            // The daemon speaks logical pixels; the DPI-aware helper's
            // SetCursorPos speaks physical. 125% (120dpi): 1536x960
            // logical lands on 1920x1200 physical, edges preserved.
            use super::scale_warp_to_physical;
            assert_eq!(scale_warp_to_physical(0, 0, 120), (0, 0));
            assert_eq!(scale_warp_to_physical(1535, 959, 120), (1919, 1199));
            assert_eq!(scale_warp_to_physical(100, 200, 96), (100, 200));
            assert_eq!(scale_warp_to_physical(100, 200, 0), (100, 200));
        }

        #[test]
        fn media_keys_and_pause_travel_as_virtual_keys() {
            // No AT scancode exists for these; the VK path must carry them
            // or Mint driving Windows can never mute/adjust volume.
            assert_eq!(key_virtual_key(0x48), Some((0x13, 0, false))); // Pause
            assert_eq!(key_virtual_key(0x7f), Some((0xAD, 0, false))); // mute
            assert_eq!(key_virtual_key(0x80), Some((0xAF, 0, false))); // vol up
            assert_eq!(key_virtual_key(0x81), Some((0xAE, 0, false))); // vol down
                                                                       // Ordinary keys stay on the scancode table.
            assert_eq!(key_virtual_key(0x04), None);
            assert_eq!(key_virtual_key(0xe0), None);
        }

        #[test]
        fn held_key_repeats_render_up_then_down() {
            // Fresh presses hold (one DOWN, modifiers/shortcuts intact),
            // releases lift (one UP), and repeats on held keys re-tap
            // (UP then DOWN): Windows never auto-repeats an injected
            // hold, so each repeat must carry its own transition. A
            // duplicate press that is NOT a repeat types nothing.
            use super::key_inputs_for;
            use super::{KEYEVENTF_KEYUP, KEYEVENTF_SCANCODE};
            let flags = |input: &super::INPUT| unsafe { input.Anonymous.ki.dwFlags };
            let fresh = key_inputs_for(0, 0x1e, false, true, false, false);
            assert_eq!(fresh.len(), 1);
            assert_eq!(flags(&fresh[0]), KEYEVENTF_SCANCODE);
            let retap = key_inputs_for(0, 0x1e, false, true, true, true);
            assert_eq!(retap.len(), 2);
            assert_eq!(flags(&retap[0]), KEYEVENTF_SCANCODE | KEYEVENTF_KEYUP);
            assert_eq!(flags(&retap[1]), KEYEVENTF_SCANCODE);
            let duplicate = key_inputs_for(0, 0x1e, false, true, true, false);
            assert!(duplicate.is_empty());
            let release = key_inputs_for(0, 0x1e, false, false, true, false);
            assert_eq!(release.len(), 1);
            assert_eq!(flags(&release[0]), KEYEVENTF_SCANCODE | KEYEVENTF_KEYUP);
        }

        /// Live proof that absolute SendInput reaches the WHOLE primary
        /// screen, not just the foreground window (the old opt-in
        /// failure). Ignored by default because it moves the real cursor;
        /// run it only while no TheKVM drive is active (a live drive glues
        /// the cursor to its park point and every placement reads back
        /// there): `cargo test -p kvm-platform -- --ignored
        /// live_absolute_placement`.
        #[test]
        #[ignore = "moves the real cursor; run on an interactive desktop"]
        fn live_absolute_placement_reaches_every_corner() {
            use super::{display_dpi, display_logical_dims, scale_warp_to_physical, Win32Injector};
            use windows::Win32::UI::HiDpi::{
                SetProcessDpiAwarenessContext, DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2,
            };
            // The helper is per-monitor aware in production; match it so
            // cursor read-back is in the same physical space.
            let _ = unsafe {
                SetProcessDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2)
            };
            let Some((width, height)) = display_logical_dims() else {
                return;
            };
            let dpi = display_dpi();
            let injector = Win32Injector::create().unwrap();
            let saved = crate::capture::current_cursor_position()
                .unwrap()
                .unwrap_or((0, 0));
            let points = [
                (0, 0),
                (width - 1, 0),
                (0, height - 1),
                (width - 1, height - 1),
                (width / 2, height / 2),
            ];
            for (x, y) in points {
                assert!(
                    injector.place_absolute(x, y, width, height),
                    "absolute placement refused at {x},{y}"
                );
                std::thread::sleep(std::time::Duration::from_millis(40));
                let actual = crate::capture::current_cursor_position()
                    .unwrap()
                    .expect("interactive cursor read-back");
                let expected = scale_warp_to_physical(x, y, dpi);
                assert!(
                    (actual.0 as i32 - expected.0).abs() <= 2
                        && (actual.1 as i32 - expected.1).abs() <= 2,
                    "asked {x},{y} (physical {expected:?}), cursor at {actual:?}"
                );
            }
            let _ = crate::capture::warp_cursor(saved.0, saved.1);
        }
    }
}

#[cfg(target_os = "windows")]
pub use win32_inject::Win32Injector as Injector;
#[cfg(target_os = "windows")]
pub use win32_inject::{
    display_dpi, display_logical_dims, display_physical_dims, scale_warp_to_physical,
};

/// Compile-time fallback for desktop targets without an evdev/uinput or
/// Windows backend. Keeping the type available lets the shared daemon,
/// protocol, and UI build on those targets without pretending that a null
/// backend provides functional KVM input.
#[cfg(not(any(target_os = "linux", target_os = "freebsd", target_os = "windows")))]
pub struct UnsupportedInjector;

#[cfg(not(any(target_os = "linux", target_os = "freebsd", target_os = "windows")))]
impl UnsupportedInjector {
    pub fn create() -> Result<Self, PlatformError> {
        Err(PlatformError::Uinput(
            "no native input injector is implemented for this operating system".into(),
        ))
    }

    pub fn send(&self, _event: kvm_core::InputEvent) -> Result<(), PlatformError> {
        Err(PlatformError::Uinput(
            "no native input injector is implemented for this operating system".into(),
        ))
    }

    pub fn send_text(
        &self,
        _text: &str,
        _paste: bool,
        _display: Option<&str>,
    ) -> Result<(), PlatformError> {
        Err(PlatformError::Uinput(
            "no native input injector is implemented for this operating system".into(),
        ))
    }

    pub fn release_all(&self) -> Result<(), PlatformError> {
        Ok(())
    }
}

#[cfg(not(any(target_os = "linux", target_os = "freebsd", target_os = "windows")))]
pub use UnsupportedInjector as Injector;
