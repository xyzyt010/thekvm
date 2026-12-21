//! Input capture backends (sender side).

use crate::PlatformError;
use kvm_core::InputEvent;
use std::sync::atomic::AtomicBool;

pub trait CaptureBackend: Send {
    /// Blocking; yields events while this machine is the active controller.
    /// Implementations must periodically observe `stop`, including while no
    /// physical input is arriving, so a grabbed device is released promptly.
    fn next_event(
        &mut self,
        stop: &AtomicBool,
        exclusive: &AtomicBool,
        release: &AtomicBool,
    ) -> Result<InputEvent, PlatformError>;

    /// Release a compositor-mediated capture without changing the desired
    /// exclusivity state. Kernel and hook backends do not need this operation.
    fn release(&mut self) -> Result<(), PlatformError> {
        Ok(())
    }

    /// Make the backend exclusive. Fixed-peer capture uses this to prevent
    /// physical events from being delivered both locally and remotely.
    fn set_exclusive(&mut self, _exclusive: bool) -> Result<(), PlatformError> {
        Ok(())
    }

    /// Shared flag mirroring the exclusivity state this backend has
    /// ACTUALLY APPLIED (acknowledged by the remote helper), for
    /// backends whose `set_exclusive` is fire-and-forget framing. The
    /// sender's homecoming warp waits (bounded) for a pending release
    /// to flip this flag before warping, so the warp cannot be glued
    /// back to the drive park by a helper that hasn't released yet.
    /// In-process backends apply synchronously and return None.
    fn exclusive_applied_flag(&self) -> Option<std::sync::Arc<AtomicBool>> {
        None
    }

    /// Shared "show the local cursor now" request flag for backends
    /// whose park/shield lives in ANOTHER process (SYSTEM helper): the
    /// sender sets it after its homecoming landing warp; the backend's
    /// next_event loop frames it to the helper, which lifts the shield
    /// hold so the arrow appears AT the landing (see
    /// win32_hooks::show_cursor). In-process backends show directly via
    /// `crate::capture::show_cursor` and return None here.
    fn show_cursor_flag(&self) -> Option<std::sync::Arc<AtomicBool>> {
        None
    }
}

/// Warp the local pointer when a topology handoff returns control. Windows
/// can perform this in the active interactive session, while X11 can perform
/// it through the root window. Wayland intentionally remains a no-op because
/// arbitrary pointer warping is compositor-controlled and not exposed by the
/// input-capture portal.
#[cfg(target_os = "windows")]
pub fn warp_cursor(x: u32, y: u32) -> Result<(), PlatformError> {
    use windows::Win32::UI::WindowsAndMessaging::SetCursorPos;

    unsafe { SetCursorPos(x.min(i32::MAX as u32) as i32, y.min(i32::MAX as u32) as i32) }
        .map_err(|error| PlatformError::Win32(format!("SetCursorPos failed: {error}")))
}

/// Read the current pointer position when the platform exposes it to the
/// controller process. Topology starts from this value instead of assuming
/// the pointer is centered in the configured screen. Wayland intentionally
/// returns `None` because a generic pointer query is not available to an
/// ordinary client.
#[cfg(target_os = "windows")]
pub fn current_cursor_position() -> Result<Option<(u32, u32)>, PlatformError> {
    use windows::Win32::Foundation::POINT;
    use windows::Win32::UI::WindowsAndMessaging::GetCursorPos;

    let mut point = POINT::default();
    unsafe { GetCursorPos(&mut point) }
        .map_err(|error| PlatformError::Win32(format!("GetCursorPos failed: {error}")))?;
    if point.x < 0 || point.y < 0 {
        return Ok(None);
    }
    Ok(Some((point.x as u32, point.y as u32)))
}

/// Measured primary-desktop size in pixels (Deskflow `getShape` parity).
/// The crossing edge must sit on the visible edge: a layout working in
/// fallback dims while the pointer lives in physical ones is the whole
/// "exits while visibly far from the edge" class. `None` where the
/// platform exposes no truth (the router keeps its configured dims).
#[cfg(target_os = "windows")]
pub fn screen_size() -> Result<Option<(u32, u32)>, PlatformError> {
    use windows::Win32::UI::WindowsAndMessaging::{GetSystemMetrics, SM_CXSCREEN, SM_CYSCREEN};

    let width = unsafe { GetSystemMetrics(SM_CXSCREEN) };
    let height = unsafe { GetSystemMetrics(SM_CYSCREEN) };
    if width <= 0 || height <= 0 {
        return Ok(None);
    }
    Ok(Some((width as u32, height as u32)))
}

/// Update the Windows hook's suppression flag immediately. The capture loop
/// also observes the shared flag, but handoff transitions should not wait for
/// its next input poll before local physical events are blocked or released.
#[cfg(target_os = "windows")]
pub fn set_exclusive(exclusive: bool) {
    win32_hooks::set_exclusive(exclusive);
}

/// Emergency, process-wide release of local input. Unlike `set_exclusive`,
/// this survives the capture backend's per-poll re-assert loop: a latch
/// makes `Win32Capture::next_event` stop re-arming `BLOCK_LOCAL` until a
/// fresh `set_exclusive(true)` explicitly re-engages a drive.
#[cfg(target_os = "windows")]
pub fn force_release_local_input() {
    win32_hooks::force_release_local_input();
}

#[cfg(not(target_os = "windows"))]
pub fn force_release_local_input() {}

/// Lift the drive-park shield hold so the local cursor becomes visible
/// (see win32_hooks::show_cursor). The daemon calls this right after a
/// homecoming landing warp: warp-while-hidden, then show AT the landing.
/// No-op where no park exists.
#[cfg(target_os = "windows")]
pub fn show_cursor() {
    win32_hooks::show_cursor();
}

#[cfg(not(target_os = "windows"))]
pub fn show_cursor() {}

/// One-shot homecoming hint from the Windows drive park: the point the
/// cursor was glued to while driving, valid only while the cursor is still
/// there. The daemon consumes it to avoid adopting the park as desktop
/// truth (the park is the screen center while driving, not where control
/// landed). Always None on other platforms, where no park exists.
#[cfg(target_os = "windows")]
pub fn take_park_hint() -> Option<(i32, i32)> {
    win32_hooks::take_park_hint()
}

#[cfg(not(target_os = "windows"))]
pub fn take_park_hint() -> Option<(i32, i32)> {
    None
}

/// The Windows drive-park point: virtual-desktop centre, computed with
/// the exact metrics `scroll_guard_pixel` parks at (SM_XVIRTUALSCREEN +
/// width/2). The homecoming guard compares OS truth against THIS point
/// — comparing against a layout screen's centre instead misses on
/// multi-monitor / negative-origin desktops, which is how park residue
/// slipped past the Dec-10 guard. None on other platforms (no park).
#[cfg(target_os = "windows")]
pub fn virtual_centre() -> Option<(u32, u32)> {
    use windows::Win32::UI::WindowsAndMessaging::{
        GetSystemMetrics, SM_CXVIRTUALSCREEN, SM_CYVIRTUALSCREEN, SM_XVIRTUALSCREEN,
        SM_YVIRTUALSCREEN,
    };
    let width = unsafe { GetSystemMetrics(SM_CXVIRTUALSCREEN) };
    let height = unsafe { GetSystemMetrics(SM_CYVIRTUALSCREEN) };
    if width <= 0 || height <= 0 {
        return None;
    }
    let x = unsafe { GetSystemMetrics(SM_XVIRTUALSCREEN) } + width / 2;
    let y = unsafe { GetSystemMetrics(SM_YVIRTUALSCREEN) } + height / 2;
    if x < 0 || y < 0 {
        return None;
    }
    Some((x as u32, y as u32))
}

#[cfg(not(target_os = "windows"))]
pub fn virtual_centre() -> Option<(u32, u32)> {
    None
}

/// Warp and PROVE the landing: re-warp until a readback agrees (bounded
/// ~150ms), because a homecoming warp can race a still-releasing capture
/// helper whose glue re-parks the cursor at the drive centre within
/// microseconds (the warp's own generated motion event). One verified
/// warp after the release lands is final; a raced warp is retried until
/// the glue disengages. Platforms with no pointer query (Wayland) keep
/// the single-shot behaviour. Final failure is logged here so discarded
/// results upstream still leave evidence.
pub fn warp_cursor_verified(x: u32, y: u32) -> Result<(), PlatformError> {
    // Only Windows has an out-of-process capture helper whose park glue
    // can race a warp. On every other platform warp_cursor is
    // synchronous and lands exactly once; re-warping on a readback
    // mismatch there is actively harmful: the user's hand is still
    // moving right after a crossing/return, so the old retry loop
    // yanked the visible cursor back to the landing pixel up to ten
    // times over ~300ms — the "spring back and forth" glitch on
    // entry and exit. Single-shot is both honest and smooth.
    #[cfg(not(target_os = "windows"))]
    {
        return warp_cursor(x, y);
    }
    #[cfg(target_os = "windows")]
    {
    const TOLERANCE_PX: i64 = 8;
    fn landed(actual: Option<(u32, u32)>, x: u32, y: u32) -> Option<bool> {
        actual.map(|(cx, cy)| {
            (i64::from(cx) - i64::from(x)).abs() <= TOLERANCE_PX
                && (i64::from(cy) - i64::from(y)).abs() <= TOLERANCE_PX
        })
    }
    // Acceptance test, two tiers (see the fling evidence 2026-12-12:
    // most homecomings at speed reported verified_ok=false because the
    // hand is still moving — the cursor legitimately travels between
    // warp retries, so a strict ±8px readback almost never passes):
    //  1. exact: within tolerance of the target;
    //  2. carried: far from the park (>64px) and closer to the target
    //     than to the park — the warp demonstrably beat the glue and
    //     the hand is carrying the cursor from the landing. A relapse
    //     (cursor back AT park) fails both tiers and keeps retrying.
    // Tier 2 is what the anti-relapse guarantee actually needs; tier 1
    // additionally proves still-hand precision when it applies.
    fn accepted(actual: Option<(u32, u32)>, x: u32, y: u32) -> bool {
        if landed(actual, x, y) == Some(true) {
            return true;
        }
        let Some((cx, cy)) = actual else {
            return false;
        };
        let Some((px, py)) = virtual_centre() else {
            return false;
        };
        let dist_target =
            (i64::from(cx) - i64::from(x)).abs() + (i64::from(cy) - i64::from(y)).abs();
        let dist_park =
            (i64::from(cx) - i64::from(px)).abs() + (i64::from(cy) - i64::from(py)).abs();
        dist_park > 64 && dist_target < dist_park
    }
    warp_cursor(x, y)?;
    // None (unqueryable) = cannot verify; the warp above is the best
    // this platform can do, exactly as before.
    let Some(first) = current_cursor_position().ok().flatten() else {
        return Ok(());
    };
    if accepted(Some(first), x, y) {
        // Delayed final confirmation: the warp's OWN generated motion
        // event is still queued in the hook when an immediate readback
        // passes; a still-exclusive helper's glue re-parks the cursor
        // when that event dispatches (the fast-fling centre relapse).
        // Re-read after a settle beat — glue fires within ~1ms of
        // dispatch, so 25ms catches it — and keep retrying if reverted.
        std::thread::sleep(std::time::Duration::from_millis(25));
        if accepted(current_cursor_position().ok().flatten(), x, y) {
            return Ok(());
        }
    }
    for _ in 0..10 {
        std::thread::sleep(std::time::Duration::from_millis(15));
        warp_cursor(x, y)?;
        if accepted(current_cursor_position().ok().flatten(), x, y) {
            std::thread::sleep(std::time::Duration::from_millis(25));
            if accepted(current_cursor_position().ok().flatten(), x, y) {
                return Ok(());
            }
        }
    }
    tracing::warn!(
        x,
        y,
        "warp_cursor_verified: cursor did not land on the warp target after retries"
    );
    Err(PlatformError::Capture("warp did not land on target".into()))
    }
}

#[cfg(not(target_os = "windows"))]
pub fn set_exclusive(_exclusive: bool) {
    #[cfg(target_os = "linux")]
    notify_capture_wake();
}

/// Process-wide non-blocking eventfd used to wake Linux capture `poll()`
/// immediately on `set_exclusive` / stop transitions instead of busy-polling.
#[cfg(target_os = "linux")]
pub(crate) fn capture_wake_fd() -> Option<std::os::fd::RawFd> {
    static WAKE_FD: std::sync::OnceLock<Option<std::os::fd::RawFd>> = std::sync::OnceLock::new();
    *WAKE_FD.get_or_init(|| {
        let fd = unsafe { libc::eventfd(0, libc::EFD_NONBLOCK | libc::EFD_CLOEXEC) };
        (fd >= 0).then_some(fd)
    })
}

#[cfg(target_os = "linux")]
pub fn notify_capture_wake() {
    if let Some(fd) = capture_wake_fd() {
        let val: u64 = 1;
        unsafe {
            let _ = libc::write(fd, (&val as *const u64).cast::<libc::c_void>(), 8);
        }
    }
}

#[cfg(target_os = "linux")]
pub(crate) fn drain_capture_wake() {
    if let Some(fd) = capture_wake_fd() {
        let mut val: u64 = 0;
        unsafe {
            let _ = libc::read(fd, (&mut val as *mut u64).cast::<libc::c_void>(), 8);
        }
    }
}

#[cfg(target_os = "linux")]
static LAST_SCREEN_WIDTH: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);
#[cfg(target_os = "linux")]
static LAST_SCREEN_HEIGHT: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);

/// Record truthful screen dimensions for kernel-level uinput warps on
/// Linux (used by the headless receiver daemon, which has no `$DISPLAY`
/// of its own).
#[cfg(target_os = "linux")]
pub fn note_screen_size(width: u32, height: u32) {
    if width > 0 && height > 0 {
        LAST_SCREEN_WIDTH.store(width, std::sync::atomic::Ordering::Relaxed);
        LAST_SCREEN_HEIGHT.store(height, std::sync::atomic::Ordering::Relaxed);
    }
}

/// True when the current Linux desktop session runs under a Wayland
/// compositor (`WAYLAND_DISPLAY` set or `XDG_SESSION_TYPE=wayland`).
/// In a Wayland session `$DISPLAY` points at rootless `Xwayland`, which
/// sees no global desktop input, cannot grab hardware devices, and
/// ignores `XWarpPointer` for the visible cursor.
#[cfg(target_os = "linux")]
pub fn is_wayland_session() -> bool {
    static IS_WAYLAND: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    let env_wayland = *IS_WAYLAND.get_or_init(|| {
        classify_wayland_session(
            std::env::var("WAYLAND_DISPLAY").ok().as_deref(),
            std::env::var("XDG_SESSION_TYPE").ok().as_deref(),
        )
    });
    env_wayland || SESSION_WAYLAND.load(std::sync::atomic::Ordering::Relaxed)
}

/// Session-type fact published by the logged-in UI sidecar. A headless
/// system daemon has no WAYLAND_DISPLAY of its own, so without this it would
/// misclassify a Wayland receiver as X11 and skip the kernel-level absolute
/// pointer warp that actually moves the visible cursor there.
#[cfg(target_os = "linux")]
static SESSION_WAYLAND: std::sync::atomic::AtomicBool =
    std::sync::atomic::AtomicBool::new(false);

#[cfg(target_os = "linux")]
pub fn note_session_wayland(wayland: bool) {
    SESSION_WAYLAND.store(wayland, std::sync::atomic::Ordering::Relaxed);
}

/// Pure session classifier behind `is_wayland_session` (ungated so it is
/// unit-tested on every platform): any Wayland compositor — Cinnamon,
/// Hyprland (`WAYLAND_DISPLAY=wayland-1`), Sway, GNOME — reports either
/// a `WAYLAND_DISPLAY` socket or `XDG_SESSION_TYPE=wayland`, while X11
/// sessions (bare Xorg, XFCE4) report neither. No per-compositor branches
/// exist: Cinnamon, Hyprland, XFCE4 and X11 all flow through this one
/// predicate plus the kernel-level evdev/uinput backends below it.
pub fn classify_wayland_session(wayland_display: Option<&str>, session_type: Option<&str>) -> bool {
    wayland_display.is_some_and(|val| !val.is_empty())
        || session_type.is_some_and(|val| val.eq_ignore_ascii_case("wayland"))
}

/// Manual backend selection for multi-DE machines (XFCE4 one boot,
/// Hyprland the next): `THEKVM_CAPTURE=evdev|x11|wayland|auto`
/// (unset/empty/`auto` = automatic). A forced backend is tried FIRST and
/// the standard session order below still runs on failure, so a wrong
/// override degrades to the automatic choice instead of killing input.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CaptureOverride {
    Evdev,
    X11,
    Wayland,
}

/// Parse `THEKVM_CAPTURE` (pure for tests): unknown values yield `None`
/// (automatic) rather than failing the capture setup.
pub fn parse_capture_override(raw: &str) -> Option<CaptureOverride> {
    match raw.trim().to_ascii_lowercase().as_str() {
        "evdev" => Some(CaptureOverride::Evdev),
        "x11" => Some(CaptureOverride::X11),
        "wayland" => Some(CaptureOverride::Wayland),
        _ => None,
    }
}

/// Read the `THEKVM_CAPTURE` override from the environment.
pub fn capture_override() -> Option<CaptureOverride> {
    std::env::var("THEKVM_CAPTURE")
        .ok()
        .and_then(|raw| parse_capture_override(&raw))
}

#[cfg(target_os = "linux")]
pub fn warp_cursor(x: u32, y: u32) -> Result<(), PlatformError> {
    warp_cursor_on(None, x, y)
}

/// Warp the pointer on Linux. Wayland uses the kernel-level `TheKVM
/// Virtual AbsMouse` uinput device first (XWarpPointer only moves
/// Xwayland's fake root), while X11 uses `warp_pointer` first so our own
/// injector device never echoes raw motion back into the capture backend.
/// Uinput remains the fallback when the X11 warp fails (no display auth
/// in a greeter).
#[cfg(target_os = "linux")]
type X11CacheEntry = (
    Option<String>,
    x11rb::rust_connection::RustConnection,
    u32,
    u32,
    u32,
);

#[cfg(target_os = "linux")]
fn x11_cached_cache() -> &'static std::sync::Mutex<Option<X11CacheEntry>> {
    static CACHE: std::sync::OnceLock<std::sync::Mutex<Option<X11CacheEntry>>> =
        std::sync::OnceLock::new();
    CACHE.get_or_init(|| std::sync::Mutex::new(None))
}

#[cfg(target_os = "linux")]
pub fn warp_cursor_on(display: Option<&str>, x: u32, y: u32) -> Result<(), PlatformError> {
    let mut width = LAST_SCREEN_WIDTH.load(std::sync::atomic::Ordering::Relaxed);
    let mut height = LAST_SCREEN_HEIGHT.load(std::sync::atomic::Ordering::Relaxed);
    let wayland = is_wayland_session();

    let try_uinput = |width: u32, height: u32| -> Result<(), PlatformError> {
        if width == 0 || height == 0 {
            return Err(PlatformError::Uinput(
                "screen dimensions unknown for uinput warp".into(),
            ));
        }
        crate::inject::warp_cursor_uinput(x, y, width, height)
    };

    // Wayland needs the kernel-level absolute pointer (XWarpPointer only
    // moves Xwayland's fake root). On X11 use XWarpPointer ONLY: a
    // redundant uinput warp emits raw motion from our own virtual device,
    // which the passive capture backend counts as inbound peer echo and
    // can trigger a false native-reclaim that drops the live drive
    // mid-screen. Uinput remains a fallback if the X11 warp fails (e.g. no
    // display auth in a greeter).
    if wayland {
        if let Ok(()) = try_uinput(width, height) {
            // Still best-effort update Xwayland's root coordinate.
            let _ = warp_cursor_x11(display, x, y, &mut width, &mut height);
            return Ok(());
        }
    }

    let x11_result = warp_cursor_x11(display, x, y, &mut width, &mut height);
    if x11_result.is_ok() {
        return Ok(());
    }
    let uinput_result = try_uinput(width, height);
    if uinput_result.is_ok() {
        return Ok(());
    }
    x11_result.or(uinput_result)
}

#[cfg(target_os = "linux")]
fn warp_cursor_x11(
    display: Option<&str>,
    x: u32,
    y: u32,
    width: &mut u32,
    height: &mut u32,
) -> Result<(), PlatformError> {
    use x11rb::connection::Connection;
    use x11rb::protocol::xproto::ConnectionExt;

    let mut guard = x11_cached_cache()
        .lock()
        .map_err(|_| PlatformError::Capture("X11 cache poisoned".into()))?;
    let display_owned = display.map(str::to_owned);
    let needs_connect = guard
        .as_ref()
        .is_none_or(|(cached_disp, _, _, _, _)| *cached_disp != display_owned);
    if needs_connect {
        let (connection, screen) = x11rb::connect(display)
            .map_err(|error| PlatformError::Capture(format!("connect to X11 for pointer warp: {error}")))?;
        let info = connection
            .setup()
            .roots
            .get(screen)
            .ok_or_else(|| PlatformError::Capture("X11 screen does not exist".into()))?;
        let w = info.width_in_pixels as u32;
        let h = info.height_in_pixels as u32;
        let root = info.root;
        if w > 0 && h > 0 {
            note_screen_size(w, h);
        }
        *guard = Some((display_owned, connection, root, w, h));
    }
    let (_, connection, root, w, h) = guard.as_ref().expect("just initialized");
    if (*width == 0 || *height == 0) && *w > 0 && *h > 0 {
        *width = *w;
        *height = *h;
        note_screen_size(*width, *height);
    }
    let warped = connection
        .warp_pointer(
            x11rb::NONE,
            *root,
            0,
            0,
            0,
            0,
            x.min(i16::MAX as u32) as i16,
            y.min(i16::MAX as u32) as i16,
        )
        .map_err(|error| PlatformError::Capture(format!("warp X11 pointer: {error}")))
        .and_then(|cookie| {
            cookie
                .check()
                .map_err(|error| PlatformError::Capture(format!("warp X11 pointer: {error}")))
        })
        .and_then(|()| {
            connection.flush().map_err(|error| {
                PlatformError::Capture(format!("flush X11 pointer warp: {error}"))
            })
        });
    if warped.is_err() {
        *guard = None;
    }
    warped
}

#[cfg(target_os = "linux")]
pub fn current_cursor_position() -> Result<Option<(u32, u32)>, PlatformError> {
    use x11rb::connection::Connection;
    use x11rb::protocol::xproto::ConnectionExt;

    // In a Wayland session, `$DISPLAY` is Xwayland, whose root pointer
    // coordinate is frozen whenever the cursor is not over a legacy X11
    // window. Returning Xwayland's stale coordinate resets the edge
    // router every 50ms and triggers mid-screen exits.
    if is_wayland_session() {
        return Ok(None);
    }

    let mut guard = x11_cached_cache()
        .lock()
        .map_err(|_| PlatformError::Capture("X11 pointer cache poisoned".into()))?;
    if guard
        .as_ref()
        .is_none_or(|(disp, _, _, _, _)| disp.is_some())
    {
        let (connection, screen) = x11rb::connect(None).map_err(|error| {
            PlatformError::Capture(format!("connect to X11 for pointer query: {error}"))
        })?;
        let info = connection
            .setup()
            .roots
            .get(screen)
            .ok_or_else(|| PlatformError::Capture("X11 screen does not exist".into()))?;
        let root = info.root;
        let w = info.width_in_pixels as u32;
        let h = info.height_in_pixels as u32;
        if w > 0 && h > 0 {
            note_screen_size(w, h);
        }
        *guard = Some((None, connection, root, w, h));
    }
    let reply_result = {
        let (_, connection, root, _, _) =
            guard.as_ref().expect("X11 pointer cache was just filled");
        connection
            .query_pointer(*root)
            .map_err(|error| PlatformError::Capture(format!("query X11 pointer: {error}")))
            .and_then(|cookie| {
                cookie
                    .reply()
                    .map_err(|error| PlatformError::Capture(format!("read X11 pointer: {error}")))
            })
    };
    let reply = match reply_result {
        Ok(reply) => reply,
        Err(error) => {
            // Drop the connection so the next call reconnects from scratch
            // (a restarted X server invalidates both the socket and root).
            *guard = None;
            return Err(error);
        }
    };
    if reply.root_x < 0 || reply.root_y < 0 {
        return Ok(None);
    }
    Ok(Some((reply.root_x as u32, reply.root_y as u32)))
}

/// Pointer query on an EXPLICIT display (the session sidecar's), for
/// callers whose process has no usable `$DISPLAY` — the headless Mint
/// receiver daemon. `current_cursor_position()` connects via the
/// process environment, which fails there, silently disabling the
/// receiver truth veto. Per-call connect: vetoes run at hop rate, not
/// per packet. XAUTHORITY comes from the process env (seeded by the
/// daemon from the sidecar before calling, same as the entry warp).
#[cfg(target_os = "linux")]
pub fn current_cursor_position_on(
    display: Option<&str>,
) -> Result<Option<(u32, u32)>, PlatformError> {
    use x11rb::connection::Connection;
    use x11rb::protocol::xproto::ConnectionExt;
    if is_wayland_session() {
        return Ok(None);
    }
    let (connection, screen) = x11rb::connect(display).map_err(|error| {
        PlatformError::Capture(format!("connect to X11 for pointer query: {error}"))
    })?;
    let root = connection
        .setup()
        .roots
        .get(screen)
        .ok_or_else(|| PlatformError::Capture("X11 screen does not exist".into()))?
        .root;
    let reply = connection
        .query_pointer(root)
        .map_err(|error| PlatformError::Capture(format!("query X11 pointer: {error}")))?
        .reply()
        .map_err(|error| PlatformError::Capture(format!("read X11 pointer: {error}")))?;
    if reply.root_x < 0 || reply.root_y < 0 {
        return Ok(None);
    }
    Ok(Some((reply.root_x as u32, reply.root_y as u32)))
}

#[cfg(not(target_os = "linux"))]
pub fn current_cursor_position_on(
    _display: Option<&str>,
) -> Result<Option<(u32, u32)>, PlatformError> {
    current_cursor_position()
}

/// Measured X11 root size in pixels (see the Windows twin above). Reuses
/// the cached X11 connection instead of opening a new socket per call.
#[cfg(target_os = "linux")]
pub fn screen_size() -> Result<Option<(u32, u32)>, PlatformError> {
    use x11rb::connection::Connection;
    use x11rb::protocol::xproto::ConnectionExt;

    let mut guard = x11_cached_cache()
        .lock()
        .map_err(|_| PlatformError::Capture("X11 screen size cache poisoned".into()))?;
    if guard
        .as_ref()
        .is_none_or(|(disp, _, _, _, _)| disp.is_some())
    {
        let (connection, screen) = x11rb::connect(None).map_err(|error| {
            PlatformError::Capture(format!("connect to X11 for screen size: {error}"))
        })?;
        let info = connection
            .setup()
            .roots
            .get(screen)
            .ok_or_else(|| PlatformError::Capture("X11 screen does not exist".into()))?;
        let root = info.root;
        let w = info.width_in_pixels as u32;
        let h = info.height_in_pixels as u32;
        if w > 0 && h > 0 {
            note_screen_size(w, h);
        }
        *guard = Some((None, connection, root, w, h));
    }
    let query_result = {
        let (_, connection, root, _, _) = guard.as_ref().expect("just initialized");
        connection
            .get_geometry(*root)
            .map_err(|error| PlatformError::Capture(format!("query X11 root geometry: {error}")))
            .and_then(|cookie| {
                cookie.reply().map_err(|error| {
                    PlatformError::Capture(format!("read X11 root geometry: {error}"))
                })
            })
    };
    match query_result {
        Ok(geom) => {
            if geom.width == 0 || geom.height == 0 {
                return Ok(None);
            }
            let width = geom.width as u32;
            let height = geom.height as u32;
            note_screen_size(width, height);
            if let Some((_, _, _, w, h)) = guard.as_mut() {
                *w = width;
                *h = height;
            }
            Ok(Some((width, height)))
        }
        Err(error) => {
            *guard = None;
            Err(error)
        }
    }
}

#[cfg(all(not(target_os = "windows"), not(target_os = "linux")))]
pub fn warp_cursor(_x: u32, _y: u32) -> Result<(), PlatformError> {
    Ok(())
}

/// Platforms without a screen query keep the configured layout dims.
#[cfg(all(not(target_os = "windows"), not(target_os = "linux")))]
pub fn screen_size() -> Result<Option<(u32, u32)>, PlatformError> {
    Ok(None)
}

/// Backend receipt census: (hook keys, hook buttons, hook fallback
/// motion, hook wheel, raw motion, raw wheel, precision-touchpad scroll)
/// delivered into our channel since process start. Zeros elsewhere; the
/// daemon logs it once a minute so input-path reports are evidence, not
/// guesses.
#[cfg(target_os = "windows")]
pub fn backend_census() -> (u64, u64, u64, u64, u64, u64, u64) {
    win32_hooks::census()
}

/// Platforms without channel split report no census.
#[cfg(all(not(target_os = "windows"), not(target_os = "linux")))]
pub fn backend_census() -> (u64, u64, u64, u64, u64, u64, u64) {
    (0, 0, 0, 0, 0, 0, 0)
}

/// Linux census: sums X11 and evdev translated arrivals into the
/// key/button/move/wheel slots.
#[cfg(target_os = "linux")]
pub fn backend_census() -> (u64, u64, u64, u64, u64, u64, u64) {
    let (xk, xb, xm, xw) = crate::x11_capture::census();
    let (ek, eb, em, ew) = crate::evdev_capture::census();
    (
        xk.saturating_add(ek),
        xb.saturating_add(eb),
        xm.saturating_add(em),
        xw.saturating_add(ew),
        0,
        0,
        0,
    )
}

/// Which census bucket an own-injector arrival belongs to while local
/// capture is running:
/// - grabbed: the peer drove into our own outbound suppression grab, the
///   divert/auto-yield signal (`inbound_while_driving_count`);
/// - ungrabbed: the peer is driving THIS machine through our receiver
///   injector while local capture is passive — the native-reclaim echo
///   signal (`inbound_echo_count`). Kept in a separate counter so the
///   round-16 regression (own injector noise counted into the divert
///   baseline while a crossing is opening) can never return.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OwnEventCensus {
    Diverted,
    Echo,
}

/// Pure bucket selector for an own-injector arrival (see
/// [`OwnEventCensus`]).
pub fn own_event_census(grab_active: bool) -> OwnEventCensus {
    if grab_active {
        OwnEventCensus::Diverted
    } else {
        OwnEventCensus::Echo
    }
}

/// Inbound-while-driving signal for the topology child's auto-yield:
/// peer-injected arrivals observed while our own drive holds the local
/// suppression. Linux counts own-uinput arrivals diverted by the XI grab;
/// Windows counts ECHO_TAG-tagged hook arrivals (this child injects
/// nothing itself while driving out, and its own warps use the untagged
/// SetCursorPos path, so tagged arrivals are the peer driving us).
/// The child snapshots this when a drive starts and yields the outbound
/// drive when it grows — otherwise the peer cursor stays invisible and
/// its clicks die in our grab until the local mouse returns home.
#[cfg(target_os = "windows")]
pub fn inbound_while_driving_count() -> u64 {
    win32_hooks::inbound_echo_count()
}

/// Inbound peer-echo census for native-presence reclaim while local
/// capture is NOT holding a suppression grab. Linux counts own-injector
/// arrivals seen by the passive capture backend (X11 raw events from our
/// virtual uinput slaves / absolute pointer, evdev reports from our
/// virtual mouse/keyboard); Windows uses the same tagged hook echo count
/// as [`inbound_while_driving_count`]. Consumed only by `NativeReclaim`,
/// never by the outbound auto-yield path.
#[cfg(target_os = "windows")]
pub fn inbound_echo_count() -> u64 {
    win32_hooks::inbound_echo_count()
}

/// Linux half of [`inbound_echo_count`]: own-injector arrivals observed
/// while local capture is ungrabbed (see OwnEventCensus).
#[cfg(target_os = "linux")]
pub fn inbound_echo_count() -> u64 {
    crate::x11_capture::inbound_echo_count()
        .saturating_add(crate::evdev_capture::inbound_echo_count())
}

/// Platforms without a passive own-injector census report no echo.
#[cfg(all(not(target_os = "windows"), not(target_os = "linux")))]
pub fn inbound_echo_count() -> u64 {
    0
}

/// Relay setters for capture running in a SYSTEM helper process (see
/// win32_hooks::note_external_echo): the daemon's SYSTEM-helper capture
/// backend streams the helper's echo count, park hints and channel census
/// home through these, so router logic (auto-yield above, homecoming
/// resync, the minute census) reads helper truth unchanged. No-ops where
/// capture cannot be remote.
#[cfg(target_os = "windows")]
pub fn note_inbound_echo(count: u64) {
    win32_hooks::note_external_echo(count);
}

#[cfg(target_os = "windows")]
pub fn note_backend_census(values: (u64, u64, u64, u64, u64, u64, u64)) {
    win32_hooks::note_external_census(values);
}

#[cfg(target_os = "windows")]
pub fn note_park_hint(point: (i32, i32)) {
    win32_hooks::note_park_hint(point);
}

/// Relayed helper park-warp witness (see PARK_WARP_COUNT): logs in the
/// daemon journal so executed park warps correlate with crossing
/// records. A warp whose at-warp BLOCK_LOCAL is false is the
/// fast-fling centre-relapse signature.
#[cfg(target_os = "windows")]
pub fn note_helper_park_warps(count: u64, block_local_at_warp: bool, _warp_uptime_ms: u64) {
    tracing::info!(
        count,
        block_local_at_warp,
        "crossing record: helper PARK WARP relayed"
    );
}

#[cfg(not(target_os = "windows"))]
pub fn note_helper_park_warps(_count: u64, _block_local_at_warp: bool, _warp_uptime_ms: u64) {}

/// Helper-side readers for the relay above.
#[cfg(target_os = "windows")]
pub fn helper_park_warp_state() -> (u64, bool) {
    (
        win32_hooks::park_warp_count(),
        win32_hooks::block_local_now(),
    )
}

#[cfg(not(target_os = "windows"))]
pub fn helper_park_warp_state() -> (u64, bool) {
    (0, false)
}

/// At-warp witness for the relay: (count, BLOCK_LOCAL at warp time,
/// warp uptime ms). The helper stamps its own receipt-side age when
/// relaying so the daemon can place the warp on its journal timeline.
#[cfg(target_os = "windows")]
pub fn helper_park_warp_witness() -> (u64, bool, u64) {
    win32_hooks::park_warp_witness()
}

#[cfg(not(target_os = "windows"))]
pub fn helper_park_warp_witness() -> (u64, bool, u64) {
    (0, false, 0)
}

/// Whether the suppression watchdog has latched a force-release in this
/// process. Remote capture backends poll this to mirror the in-process
/// re-assert rule (`exclusive && !force_released`).
#[cfg(target_os = "windows")]
pub fn suppression_force_released() -> bool {
    win32_hooks::force_released()
}

#[cfg(not(target_os = "windows"))]
pub fn note_inbound_echo(_count: u64) {}

#[cfg(not(target_os = "windows"))]
pub fn note_backend_census(_values: (u64, u64, u64, u64, u64, u64, u64)) {}

#[cfg(not(target_os = "windows"))]
pub fn note_park_hint(_point: (i32, i32)) {}

#[cfg(not(target_os = "windows"))]
pub fn suppression_force_released() -> bool {
    false
}

/// Current physical Left-button state when the platform can report it
/// truthfully (X11 `XQueryPointer` on a non-Wayland session). None on
/// Wayland/other platforms, where callers keep captured state as-is.
///
/// Windows deliberately stays None: `GetAsyncKeyState(VK_LBUTTON)` reads
/// the physical button (ignoring SM_SWAPBUTTON), may return zero for an
/// elevated foreground under UIPI, and a false "up" here would clear a
/// genuine held drag across a crossing. Helper/backend teardown instead
/// releases held state explicitly (see windows_helper + capture rebuild).
pub fn current_primary_button_down() -> Option<bool> {
    #[cfg(target_os = "linux")]
    {
        if is_wayland_session() {
            return None;
        }
        crate::x11_capture::primary_button_down()
    }
    #[cfg(not(target_os = "linux"))]
    {
        None
    }
}

/// Linux half of the inbound-while-driving signal (see above).
#[cfg(target_os = "linux")]
pub fn inbound_while_driving_count() -> u64 {
    crate::x11_capture::inbound_diverted_count()
        .saturating_add(crate::evdev_capture::inbound_diverted_count())
}

/// Platforms without a suppression grab never divert inbound input.
#[cfg(all(not(target_os = "windows"), not(target_os = "linux")))]
pub fn inbound_while_driving_count() -> u64 {
    0
}

#[cfg(all(not(target_os = "windows"), not(target_os = "linux")))]
pub fn current_cursor_position() -> Result<Option<(u32, u32)>, PlatformError> {
    Ok(None)
}

#[cfg(any(target_os = "linux", target_os = "freebsd"))]
pub use crate::evdev_capture::EvdevCapture as DefaultCapture;

#[cfg(target_os = "windows")]
pub use win32_hooks::Win32Capture as DefaultCapture;

/// Select the sender-side input backend. Session matrix (Linux):
/// X11 sessions (bare Xorg, XFCE4) → XInput2 raw capture, evdev fallback.
/// ANY Wayland compositor (Cinnamon, Hyprland, Sway, GNOME) → portal, then
/// kernel `EvdevCapture` (`/dev/input/event*`), then Xwayland fallback.
/// `THEKVM_CAPTURE=evdev|x11|wayland` forces one backend first (for
/// multi-DE machines); failure still falls through to the matrix below.
pub fn create_capture(
    _prefer_wayland: bool,
    _exclusive: bool,
) -> Result<Box<dyn CaptureBackend>, PlatformError> {
    #[cfg(target_os = "linux")]
    {
        // Only Wayland needs uinput absolute placement in the capture
        // process (cursor sync). On X11 keeping a process-owned AbsMouse
        // alive just creates an extra own-device echo source.
        if is_wayland_session() {
            crate::inject::prewarm_abs_pointer();
        }
        // Manual escape hatch for multi-DE machines: the forced backend
        // runs first, then the standard session order below on failure.
        match capture_override() {
            Some(CaptureOverride::Evdev) => match DefaultCapture::create() {
                Ok(capture) => {
                    tracing::info!("using evdev kernel capture backend (THEKVM_CAPTURE override)");
                    return Ok(Box::new(capture));
                }
                Err(error) => {
                    tracing::debug!(%error, "forced evdev backend unavailable; continuing automatically")
                }
            },
            Some(CaptureOverride::X11) => match crate::x11_capture::X11Capture::create() {
                Ok(capture) => {
                    tracing::info!("using XInput2 raw capture backend (THEKVM_CAPTURE override)");
                    return Ok(Box::new(capture));
                }
                Err(error) => {
                    tracing::debug!(%error, "forced X11 backend unavailable; continuing automatically")
                }
            },
            Some(CaptureOverride::Wayland) => {
                match crate::wayland_capture::WaylandCapture::create(_exclusive, true) {
                    Ok(capture) => {
                        tracing::info!(
                            "using Wayland input-capture portal backend (THEKVM_CAPTURE override)"
                        );
                        return Ok(Box::new(capture));
                    }
                    Err(error) => {
                        tracing::debug!(%error, "forced Wayland portal unavailable; continuing automatically")
                    }
                }
            }
            None => {}
        }
        // The portal is attempted only on actual Wayland sessions (plus
        // the explicit override above): topology startup passes
        // prefer_wayland=true unconditionally, and prompting for portal
        // consent on a pure X11 session is wrong (and slow to fail).
        if is_wayland_session() {
            match crate::wayland_capture::WaylandCapture::create(_exclusive, true) {
                Ok(capture) => {
                    tracing::info!("using Wayland input-capture portal backend");
                    return Ok(Box::new(capture));
                }
                Err(error) => {
                    tracing::debug!(%error, "Wayland input-capture portal unavailable; trying evdev")
                }
            }
            match DefaultCapture::create() {
                Ok(capture) => {
                    tracing::info!("using evdev kernel capture backend for Wayland session");
                    return Ok(Box::new(capture));
                }
                Err(error) => {
                    // No Xwayland XInput2 fallback here: it connects
                    // happily but only ever sees X11-window input, never
                    // native Wayland surfaces — a backend that reports
                    // ready while topology is silently dead. Fail loudly
                    // with the actionable fix instead.
                    return Err(PlatformError::Capture(format!(
                        "Wayland session: input-capture portal unavailable or denied and evdev capture unavailable ({error}); approve the portal prompt, or add this user to the 'input' group and log in again"
                    )));
                }
            }
        }
        match crate::x11_capture::X11Capture::create() {
            Ok(capture) => {
                tracing::info!("using XInput2 raw capture backend");
                return Ok(Box::new(capture));
            }
            Err(error) => {
                tracing::debug!(%error, "XInput2 capture unavailable; trying evdev")
            }
        }
    }

    Ok(Box::new(DefaultCapture::create()?))
}

#[cfg(target_os = "windows")]
mod win32_hooks {
    use super::{CaptureBackend, InputEvent, PlatformError};
    use kvm_core::{KeyEvent, MouseButton};
    use std::sync::atomic::{AtomicBool, AtomicIsize, AtomicU32, AtomicU64, Ordering};
    use std::sync::mpsc::{self, Receiver, Sender};
    use std::sync::{Mutex, OnceLock};
    use windows::core::PCWSTR;
    use windows::Win32::Foundation::{
        CloseHandle, COLORREF, HINSTANCE, HWND, LPARAM, LRESULT, POINT, WPARAM,
    };
    use windows::Win32::Graphics::Gdi::{GetDC, GetDeviceCaps, ReleaseDC, DESKTOPHORZRES};
    use windows::Win32::System::LibraryLoader::GetModuleHandleW;
    use windows::Win32::System::Threading::{
        GetCurrentThreadId, OpenProcess, QueryFullProcessImageNameW, PROCESS_NAME_WIN32,
        PROCESS_QUERY_LIMITED_INFORMATION,
    };
    use windows::Win32::UI::Input::{
        GetRawInputData, RegisterRawInputDevices, HRAWINPUT, MOUSE_MOVE_ABSOLUTE, RAWINPUTDEVICE,
        RAWINPUTHEADER, RAWMOUSE, RIDEV_INPUTSINK, RIDEV_NOLEGACY, RIDEV_REMOVE, RID_INPUT,
        RIM_TYPEHID, RIM_TYPEMOUSE,
    };
    use windows::Win32::UI::WindowsAndMessaging::{
        CallNextHookEx, CreateCursor, CreateWindowExW, DefWindowProcW, DestroyWindow,
        DispatchMessageW, GetCursorPos, GetMessageW, GetSystemMetrics, GetWindowThreadProcessId,
        KillTimer, LoadCursorW, PeekMessageW, PostThreadMessageW, RegisterClassW, SetCursor,
        SetCursorPos, SetLayeredWindowAttributes, SetTimer, SetWindowPos, SetWindowsHookExW,
        ShowWindow, TranslateMessage, UnhookWindowsHookEx, WindowFromPoint, HC_ACTION, HMENU,
        HWND_MESSAGE, HWND_TOPMOST, IDC_ARROW, KBDLLHOOKSTRUCT, LWA_ALPHA, MSG, MSLLHOOKSTRUCT,
        PM_NOREMOVE, SM_CXSCREEN, SM_CXVIRTUALSCREEN, SM_CYVIRTUALSCREEN, SM_XVIRTUALSCREEN,
        SM_YVIRTUALSCREEN, SWP_NOACTIVATE, SWP_NOSIZE, SWP_SHOWWINDOW, SW_SHOWNOACTIVATE,
        WH_KEYBOARD_LL, WH_MOUSE_LL, WINDOW_EX_STYLE, WINDOW_STYLE, WM_INPUT, WM_KEYDOWN, WM_KEYUP,
        WM_LBUTTONDOWN, WM_LBUTTONUP, WM_MBUTTONDOWN, WM_MBUTTONUP, WM_MOUSEHWHEEL, WM_MOUSEMOVE,
        WM_MOUSEWHEEL, WM_QUIT, WM_RBUTTONDOWN, WM_RBUTTONUP, WM_SETCURSOR, WM_SYSKEYDOWN,
        WM_SYSKEYUP, WM_TIMER, WM_XBUTTONDOWN, WM_XBUTTONUP, WNDCLASSW, WS_EX_LAYERED,
        WS_EX_NOACTIVATE, WS_EX_TOOLWINDOW, WS_EX_TOPMOST, WS_POPUP, XBUTTON1, XBUTTON2,
    };

    static SENDER: OnceLock<Mutex<Option<Sender<InputEvent>>>> = OnceLock::new();
    static LAST_POINT: OnceLock<Mutex<Option<POINT>>> = OnceLock::new();
    // DUAL-SCROLL CONTRACT — read before touching anything in this
    // module that mentions suppression, NOLEGACY, guard, echo, or dedup.
    // While this machine drives a peer, a trackpad/mouse scroll must reach
    // ONLY the peer. Local delivery leaks through THREE independent OS
    // paths, each closed by its own layer below; removing ANY layer
    // reopens dual scroll (both machines scroll) on some hardware:
    //   1. hook swallow (mouse_hook/keyboard_hook return 1 while
    //      BLOCK_LOCAL): stops legacy wheel the hook sees. Precision
    //      touchpads bypass the hook, so this alone never suffices.
    //   2. RIDEV_NOLEGACY re-registration (apply_raw_legacy_suppression):
    //      stops the OS synthesizing legacy WM_MOUSEWHEEL for our usages.
    //      The PTP digitizer collection bypasses it, so this alone never
    //      suffices either.
    //   3. scroll-guard pixel (scroll_guard_pixel + repark_guard_pixel):
    //      a 1x1 topmost window under the cursor that catches the PTP
    //      stack's direct-to-window translation.
    //   3b. cursor/pixel glue (glue_cursor_to_park on swallowed motion +
    //      slow_glue_tick every capture-loop iteration): the pixel only
    //      catches translation aimed AT the pixel, so the parked cursor
    //      is snapped home and the pixel re-asserted whenever anything
    //      (touchscreen jumps, echo motion, absolute devices) moves the
    //      OS cursor past the hook fast path.
    // Symptom of a broken layer: scroll on the peer ALSO scrolls the
    // local app under the parked cursor, usually "sometimes" (race or
    // hardware dependent). See also the echo oracle + WheelDedup below:
    // they keep our own injected wheel from looping back as a phantom
    // drive, which is the same visible symptom from the opposite side.
    static BLOCK_LOCAL: AtomicBool = AtomicBool::new(false);
    /// Set by the suppression watchdog (or any emergency teardown). While
    /// set, the capture loop must not re-arm `BLOCK_LOCAL` from the shared
    /// exclusive flag — that re-arm used to undo the watchdog within 100ms
    /// and leave the desktop's keyboard and mouse dead indefinitely.
    static SUPPRESSION_FORCE_RELEASE: AtomicBool = AtomicBool::new(false);
    static RAW_INPUT_ACTIVE: AtomicBool = AtomicBool::new(false);
    // Hook-thread rendezvous for the trackpad-scroll suppression toggle:
    // the daemon flips exclusivity from any thread, but RawInput
    // registration belongs to the thread that owns the RawInput window.
    static HOOK_THREAD_ID: AtomicU32 = AtomicU32::new(0);
    static RAW_WINDOW: AtomicIsize = AtomicIsize::new(0);
    static RAW_NOLEGACY: AtomicBool = AtomicBool::new(false);
    static PTP_NOLEGACY: AtomicBool = AtomicBool::new(false);
    static CONSUMER_NOLEGACY: AtomicBool = AtomicBool::new(false);
    /// Scroll-guard window (see scroll_guard_pixel): 0 when absent.
    static GUARD_PIXEL: AtomicIsize = AtomicIsize::new(0);
    /// True when the guard is the full-virtual-screen shield rather than
    /// the legacy 1x1 pixel. The shield catches PTP translation aimed
    /// ANYWHERE, so reparking is unnecessary.
    static GUARD_SHIELD: AtomicBool = AtomicBool::new(false);
    /// Last packed `(x, y)` coordinate passed to `SetWindowPos` for the
    /// guard pixel (`u64::MAX` when unplaced), avoiding redundant DWM calls.
    static GUARD_POS: AtomicU64 = AtomicU64::new(u64::MAX);
    /// Cached `IDC_ARROW` cursor handle.
    static ARROW_CURSOR: AtomicIsize = AtomicIsize::new(0);

    fn arrow_cursor() -> windows::Win32::UI::WindowsAndMessaging::HCURSOR {
        let cached = ARROW_CURSOR.load(Ordering::Relaxed);
        if cached != 0 {
            return windows::Win32::UI::WindowsAndMessaging::HCURSOR(
                cached as *mut std::ffi::c_void,
            );
        }
        if let Ok(cursor) = unsafe { LoadCursorW(None, IDC_ARROW) } {
            ARROW_CURSOR.store(cursor.0 as isize, Ordering::Relaxed);
            return cursor;
        }
        windows::Win32::UI::WindowsAndMessaging::HCURSOR::default()
    }

    /// Cached fully-transparent cursor handle (see driving_cursor).
    static INVISIBLE_CURSOR: AtomicIsize = AtomicIsize::new(0);

    /// The cursor forced while driving: fully transparent. The parked
    /// local cursor is a sampling anchor glued to screen centre — it is
    /// not a position the user is pointing at, and showing an arrow
    /// there reads as "my cursor is stuck in the middle" for the whole
    /// drive (Deskflow hides its server cursor the same way; the peer's
    /// cursor is the only visible one). A SetCursor shape (not a
    /// ShowCursor counter change) restores itself the moment forcing
    /// stops — releasing suppression ends the forcing and the shield
    /// window dies, so the landing edge shape returns with no balance
    /// to keep. 16x16 monochrome pair: AND plane all-ones (screen bits
    /// pass through), XOR plane all-zero. Falls back to the arrow on
    /// any creation failure — visible beats nothing.
    fn driving_cursor() -> windows::Win32::UI::WindowsAndMessaging::HCURSOR {
        let cached = INVISIBLE_CURSOR.load(Ordering::Relaxed);
        if cached != 0 {
            return windows::Win32::UI::WindowsAndMessaging::HCURSOR(
                cached as *mut std::ffi::c_void,
            );
        }
        // Rows are padded to 16-bit boundaries: 16 wide = 2 bytes/row.
        let and_mask = [0xFFu8; 32];
        let xor_mask = [0u8; 32];
        let instance: HINSTANCE = unsafe { GetModuleHandleW(None) }
            .map(|module| HINSTANCE(module.0))
            .unwrap_or_default();
        if let Ok(cursor) = unsafe {
            CreateCursor(
                instance,
                0,
                0,
                16,
                16,
                and_mask.as_ptr().cast(),
                xor_mask.as_ptr().cast(),
            )
        } {
            INVISIBLE_CURSOR.store(cursor.0 as isize, Ordering::Relaxed);
            return cursor;
        }
        arrow_cursor()
    }
    /// Cursor park point the guard pixel (and the cursor glue below) hold
    /// while driving: packed x/i32-low + y/i32-high. Written when the
    /// pixel parks, read on every swallowed motion tick. PARK_VALID gates
    /// it: no park yet (or lifted) means no glue.
    static PARK_POINT: AtomicU64 = AtomicU64::new(0);
    static PARK_VALID: AtomicBool = AtomicBool::new(false);
    /// Serializes position sampling between the hook proc and the raw-input
    /// window proc: both may observe the same moved cursor, and without the
    /// lock each would forward it (double motion). Inside the lock the
    /// cursor is read, the delta taken, and the cursor warped home - so the
    /// second caller always reads the park point and forwards nothing.
    static SAMPLE_LOCK: Mutex<()> = Mutex::new(());
    /// Sub-pixel remainders (in physical*96 numerator units) for the
    /// hook sampler's physical->logical delta conversion. Guarded by
    /// SAMPLE_LOCK at every access (sample_hook_motion holds it;
    /// park establishment resets it). Banking is what makes slow
    /// motion at 125%+ DPI move at all: converting each event's point
    /// independently truncated to 0 logical px half the time, and the
    /// re-park warp destroyed the fraction instead of carrying it.
    static HOOK_FRAC_BANK: Mutex<(i64, i64)> = Mutex::new((0, 0));
    /// The park point of the drive that just ended, kept after PARK_VALID is
    /// cleared. Homecoming re-pins the router to OS truth, but a cursor
    /// still sitting on the park is NOT desktop truth (the park is the
    /// center of the screen while driving) - the daemon checks this hint and
    /// warps to its own landing point instead of adopting the park.
    static LAST_PARK: AtomicU64 = AtomicU64::new(0);
    static LAST_PARK_VALID: AtomicBool = AtomicBool::new(false);
    /// Where the cursor was immediately before it was parked (Deskflow's
    /// PRE_WARP baseline). Hook events queued before the park carry points
    /// computed from this old position; they are stale and must be
    /// discarded, never forwarded as phantom motion.
    static PARKED_FROM: AtomicU64 = AtomicU64::new(0);
    static PARKED_FROM_VALID: AtomicBool = AtomicBool::new(false);

    /// Runtime-gated, bounded motion diagnostic (set `THEKVM_MOTION_DIAG=1`
    /// on the daemon). While driving, every motion sample - hook, raw, or
    /// slow-tick - logs its FULL context: the source, the hook's own message
    /// point, the live OS cursor, the park point, the delta baseline, and the
    /// decision (forward/bogus/stale/zero). A phantom jump is then read from
    /// exact numbers instead of inferred from the downstream trace. Off by
    /// default; the budget caps a hot drive at a few thousand lines so the
    /// journal never floods. Also armed by `THEKVM_MOTION_DIAG=all` for an
    /// unbounded run. Reads the env once per process.
    static MOTION_DIAG_ENABLED: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    static MOTION_DIAG_BUDGET: AtomicU64 = AtomicU64::new(0);

    fn motion_diag_enabled() -> bool {
        *MOTION_DIAG_ENABLED.get_or_init(|| {
            // Toggle from the environment, or a sentinel file in the user
            // state dir so a shipped build can be put into deep motion
            // diagnosis without rebuilding or editing service env.
            let sentinel = std::env::var("APPDATA").ok().map(|base| {
                std::path::PathBuf::from(base)
                    .join("TheKVM")
                    .join("motion-diag.on")
            });
            let from_file = sentinel.as_deref().is_some_and(std::path::Path::exists);
            let from_env = match std::env::var("THEKVM_MOTION_DIAG") {
                Ok(value) => !value.is_empty() && value != "0",
                Err(_) => false,
            };
            if from_env || from_file {
                let bounded = std::env::var("THEKVM_MOTION_DIAG").as_deref() != Ok("all");
                MOTION_DIAG_BUDGET.store(if bounded { 4000 } else { u64::MAX }, Ordering::Relaxed);
                true
            } else {
                false
            }
        })
    }

    /// One diag line per sampled motion event. `parked_from` is included so a
    /// stale pre-warp rejection is visible, and `last` (the delta baseline
    /// before this sample) so a compounded baseline reads directly.
    #[allow(clippy::too_many_arguments)]
    fn motion_diag(
        source: &str,
        info: Option<(i32, i32)>,
        cursor: Option<(i32, i32)>,
        park: (i32, i32),
        last: Option<(i32, i32)>,
        decision: &str,
        dx: i32,
        dy: i32,
    ) {
        if !motion_diag_enabled() {
            return;
        }
        let left = MOTION_DIAG_BUDGET.fetch_update(Ordering::Relaxed, Ordering::Relaxed, |n| {
            (n > 0).then_some(n - 1)
        });
        if left.is_err() {
            return;
        }
        let parked_from = if PARKED_FROM_VALID.load(Ordering::Acquire) {
            let packed = PARKED_FROM.load(Ordering::Acquire);
            Some((packed as u32 as i32, (packed >> 32) as u32 as i32))
        } else {
            None
        };
        tracing::info!(
            target: "thekvm::motion_diag",
            source,
            info_x = info.map(|p| p.0),
            info_y = info.map(|p| p.1),
            cursor_x = cursor.map(|p| p.0),
            cursor_y = cursor.map(|p| p.1),
            park_x = park.0,
            park_y = park.1,
            last_x = last.map(|p| p.0),
            last_y = last.map(|p| p.1),
            from_x = parked_from.map(|p| p.0),
            from_y = parked_from.map(|p| p.1),
            decision,
            dx,
            dy,
            "motion diag"
        );
    }

    /// One-shot journal verdicts (see apply_raw_legacy_suppression and
    /// scroll_guard_pixel): deterministic platform refusals log once per
    /// process instead of hiding at debug or spamming per drive.
    static WARNED_PTP_NOLEGACY: AtomicBool = AtomicBool::new(false);
    static WARNED_CONSUMER_NOLEGACY: AtomicBool = AtomicBool::new(false);
    static WARNED_GUARD_PIXEL: AtomicBool = AtomicBool::new(false);
    /// Private thread message (WM_APP range): "re-read the local suppression
    /// state now." The payload is deliberately ignored: this message is
    /// posted from drive start, teardown and watchdog threads, and the queue
    /// can reorder them. Applying a stale payload would re-arm suppression
    /// after a release (or clear it after an arm); BLOCK_LOCAL, written under
    /// SUPPRESSION_LOCK, is the single source of truth.
    const WM_THEKVM_NOLEGACY: u32 = 0x8000 + 11;
    /// Guard-pixel-only retry (see request_guard_pixel_retry). Kept
    /// separate from WM_THEKVM_NOLEGACY: a retry queued just before a
    /// return-home release must NOT re-arm suppression or recreate the
    /// pixel after the drive ended (that parked a guard over the freed
    /// desktop and ate local scroll for a second).
    const WM_THEKVM_GUARD_RETRY: u32 = 0x8000 + 12;
    /// Thread-timer id for the deferred shield destruction (see
    /// SHIELD_HOLD_UNTIL_MS): armed when a release defers the destroy,
    /// fires the destroy once the hold lapses if no show_cursor came.
    const SHIELD_TIMER_ID: usize = 0x7_544D;
    /// Shield-destruction hold (ms): set_exclusive(false) keeps the
    /// guard shield (and thus the cursor's transparent shape) alive for
    /// this long AFTER suppression releases, so the daemon's landing
    /// warp completes while the cursor is still concealed and the arrow
    /// appears AT THE LANDING, not at the park centre. show_cursor()
    /// (called by the daemon right after its warp) destroys immediately;
    /// the timer destroys on expiry for crash/no-warp paths. Input is
    /// NOT held: BLOCK_LOCAL flips immediately, only the visual shield
    /// lingers.
    const SHIELD_HOLD_MS: u64 = 600;
    static SHIELD_HOLD_UNTIL_MS: AtomicU64 = AtomicU64::new(0);
    static SHIELD_FORCE_DESTROY: AtomicBool = AtomicBool::new(false);

    fn uptime_ms() -> u64 {
        static START: std::sync::OnceLock<std::time::Instant> = std::sync::OnceLock::new();
        START
            .get_or_init(std::time::Instant::now)
            .elapsed()
            .as_millis() as u64
    }

    fn shield_release_due() -> bool {
        SHIELD_FORCE_DESTROY.load(Ordering::Acquire)
            || uptime_ms() >= SHIELD_HOLD_UNTIL_MS.load(Ordering::Acquire)
    }

    /// Executed park warps (see the PARK WARP log in scroll_guard_pixel):
    /// relayed to the sender daemon by the capture helper so park warps
    /// are visible in its journal with their BLOCK_LOCAL context — the
    /// helper's own logs go nowhere (Session-0 stderr black hole).
    static PARK_WARP_COUNT: AtomicU64 = AtomicU64::new(0);

    pub(super) fn park_warp_count() -> u64 {
        PARK_WARP_COUNT.load(Ordering::Relaxed)
    }

    pub(super) fn block_local_now() -> bool {
        BLOCK_LOCAL.load(Ordering::Acquire)
    }

    /// (count, BLOCK_LOCAL captured AT the last warp execution, uptime
    /// ms of that warp) — relayed home for relapse forensics. The
    /// at-warp snapshot matters: a poll-time read would usually observe
    /// the NEXT state, not the gating state that allowed the warp.
    static PARK_WARP_LAST_BLOCK: AtomicBool = AtomicBool::new(false);
    static PARK_WARP_LAST_MS: AtomicU64 = AtomicU64::new(0);

    pub(super) fn park_warp_witness() -> (u64, bool, u64) {
        (
            PARK_WARP_COUNT.load(Ordering::Relaxed),
            PARK_WARP_LAST_BLOCK.load(Ordering::Acquire),
            PARK_WARP_LAST_MS.load(Ordering::Relaxed),
        )
    }

    /// Backend receipt census: what each OS channel actually delivered
    /// into our channel (hook keys/buttons/fallback-motion/wheel, raw
    /// motion/wheel). Read by the daemon once a minute into the journal:
    /// the groundwork that settles "this input never arrives" reports
    /// from evidence instead of by guessing.
    static HOOK_KEY: AtomicU64 = AtomicU64::new(0);
    static HOOK_BUTTON: AtomicU64 = AtomicU64::new(0);
    static HOOK_MOVE: AtomicU64 = AtomicU64::new(0);
    static HOOK_WHEEL: AtomicU64 = AtomicU64::new(0);
    static RAW_MOVE: AtomicU64 = AtomicU64::new(0);
    static RAW_WHEEL: AtomicU64 = AtomicU64::new(0);
    /// Precision-touchpad two-finger scroll ticks derived from the HID
    /// digitizer channel (0x0D/0x05). The third wheel source alongside
    /// hook and raw-mouse: gestures the OS synthesizes straight into
    /// app windows reach neither of those taps.
    static PTP_SCROLL: AtomicU64 = AtomicU64::new(0);
    /// Own-echo arrivals skipped by tag (see keyboard_hook/mouse_hook):
    /// every ECHO_TAG-tagged event the hooks observe. While this child
    /// drives out it injects nothing itself, so tagged arrivals mean
    /// the service/helper is injecting the PEER's drive locally — the
    /// Windows half of the inbound-while-driving signal (see
    /// inbound_while_driving_count): the peer cursor cannot move here
    /// until this drive yields, exactly like the X11 divert shape.
    static INBOUND_ECHO: AtomicU64 = AtomicU64::new(0);
    /// Relayed inbound-echo count from a SYSTEM capture helper (see
    /// note_inbound_echo): when capture runs in the helper process this
    /// process's own hooks never see the tagged arrivals, so the helper
    /// streams its cumulative count home and the auto-yield logic reads
    /// the max of both.
    static EXTERNAL_INBOUND_ECHO: AtomicU64 = AtomicU64::new(0);
    /// Relayed backend census from a SYSTEM capture helper (same shape as
    /// census()). `None` until the first relay arrives; installs that
    /// capture in-process never set it and keep reading their own counters.
    static EXTERNAL_CENSUS: std::sync::OnceLock<
        Mutex<Option<(u64, u64, u64, u64, u64, u64, u64)>>,
    > = std::sync::OnceLock::new();
    /// Set once any relay arrives: capture is remote (SYSTEM helper), so
    /// this process intentionally has no hook thread and the
    /// suppression-toggle warnings must not fire for its absence.
    static REMOTE_CAPTURE: AtomicBool = AtomicBool::new(false);

    pub(super) fn census() -> (u64, u64, u64, u64, u64, u64, u64) {
        if let Some(relayed) = EXTERNAL_CENSUS
            .get()
            .and_then(|slot| slot.lock().ok())
            .and_then(|slot| *slot)
        {
            return relayed;
        }
        (
            HOOK_KEY.load(Ordering::Relaxed),
            HOOK_BUTTON.load(Ordering::Relaxed),
            HOOK_MOVE.load(Ordering::Relaxed),
            HOOK_WHEEL.load(Ordering::Relaxed),
            RAW_MOVE.load(Ordering::Relaxed),
            RAW_WHEEL.load(Ordering::Relaxed),
            PTP_SCROLL.load(Ordering::Relaxed),
        )
    }

    pub(super) fn inbound_echo_count() -> u64 {
        INBOUND_ECHO
            .load(Ordering::Relaxed)
            .max(EXTERNAL_INBOUND_ECHO.load(Ordering::Relaxed))
    }

    /// Relay setters for capture running in a SYSTEM helper process (see
    /// EXTERNAL_INBOUND_ECHO): the daemon's helper backend calls these so
    /// the router-side logic (auto-yield, homecoming resync, census
    /// journal) reads helper truth exactly as it read in-process truth.
    pub(super) fn note_external_echo(count: u64) {
        REMOTE_CAPTURE.store(true, Ordering::Relaxed);
        // Cumulative from the helper: keep the high-water mark so a
        // reordered relay can never rewind the auto-yield signal.
        EXTERNAL_INBOUND_ECHO.fetch_max(count, Ordering::Relaxed);
    }

    pub(super) fn note_external_census(values: (u64, u64, u64, u64, u64, u64, u64)) {
        REMOTE_CAPTURE.store(true, Ordering::Relaxed);
        let slot = EXTERNAL_CENSUS.get_or_init(|| Mutex::new(None));
        if let Ok(mut guard) = slot.lock() {
            *guard = Some(values);
        }
    }

    pub(super) fn note_park_hint(point: (i32, i32)) {
        LAST_PARK.store(
            (point.0 as u32 as u64) | ((point.1 as u32 as u64) << 32),
            Ordering::Release,
        );
        LAST_PARK_VALID.store(true, Ordering::Release);
    }

    /// Whether the suppression watchdog has latched a force-release here.
    /// A remote (helper) backend polls this so the watchdog's
    /// process-local release still disarms the helper within one poll,
    /// exactly as the in-process capture loop re-reads the latch.
    pub(super) fn force_released() -> bool {
        SUPPRESSION_FORCE_RELEASE.load(Ordering::Acquire)
    }

    /// Serializes every read-modify-write of the suppression flags. The
    /// capture loop re-asserts BLOCK_LOCAL from its shared `exclusive`
    /// flag; without this lock an iteration that loaded the OLD
    /// (exclusive, force-release) pair could store `false` right after a
    /// drive armed `true`. Live journal proof: an arm line reported
    /// `block_local=false` 0.2 ms after a drive started, which leaves the
    /// hooks forwarding input AND passing it to local apps (dual scroll /
    /// double click) until the next loop tick (up to 250 ms). All three
    /// writers take this lock, so the last completed transition wins and
    /// a stale loop read can never clobber it.
    static SUPPRESSION_LOCK: Mutex<()> = Mutex::new(());

    fn lock_suppression() -> std::sync::MutexGuard<'static, ()> {
        SUPPRESSION_LOCK
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    pub(super) fn set_exclusive(exclusive: bool) {
        // A fresh drive explicitly re-engages; anything else that releases
        // (normal teardown OR the watchdog) arms the latch so a wedged
        // capture loop cannot silently swallow local input again.
        {
            let _state = lock_suppression();
            SUPPRESSION_FORCE_RELEASE.store(!exclusive, Ordering::Release);
            BLOCK_LOCAL.store(
                exclusive && !SUPPRESSION_FORCE_RELEASE.load(Ordering::Acquire),
                Ordering::Release,
            );
        }
        // Shield hold (see SHIELD_HOLD_UNTIL_MS): a release keeps the
        // cursor concealed at the park until the daemon's landing warp
        // signals show_cursor(); an arm clears any pending hold.
        if exclusive {
            SHIELD_HOLD_UNTIL_MS.store(0, Ordering::Release);
            SHIELD_FORCE_DESTROY.store(false, Ordering::Release);
        } else {
            SHIELD_FORCE_DESTROY.store(false, Ordering::Release);
            SHIELD_HOLD_UNTIL_MS.store(
                uptime_ms().saturating_add(SHIELD_HOLD_MS),
                Ordering::Release,
            );
        }
        // Re-seed the hook's motion anchor on the next event, both ways:
        // arming moves the cursor to its park point, and releasing lets the
        // daemon warp it to the landing edge. A delta measured across
        // either warp is phantom motion (and a phantom echo note would
        // swallow genuine input).
        reset_motion_anchor();
        // Precision-touchpad scroll never produces a hook-visible wheel
        // event, so the hook swallow above cannot stop it reaching local
        // windows. Ask the hook thread (which owns the RawInput window)
        // to toggle legacy suppression; the WM_INPUT channel keeps
        // flowing, so forwarding is unaffected. A lost post (dead hook
        // thread) warns loudly: silent loss here IS dual scroll with no
        // evidence, the worst kind.
        let thread_id = HOOK_THREAD_ID.load(Ordering::Acquire);
        if thread_id != 0 {
            unsafe {
                if PostThreadMessageW(thread_id, WM_THEKVM_NOLEGACY, WPARAM(0), LPARAM(0)).is_err()
                {
                    tracing::warn!(
                        exclusive,
                        "suppression toggle lost: hook thread gone; local scroll may apply while driving"
                    );
                }
            }
        } else if exclusive && !REMOTE_CAPTURE.load(Ordering::Relaxed) {
            // The hook thread owns the RawInput window and the guard pixel;
            // without it a drive would forward scroll while local delivery is
            // untouched (dual scroll). Startup force-applies the live flag
            // once the thread is up (see hook_thread init), so this is only
            // reachable if the thread died under a live drive: say so.
            // Remote (SYSTEM-helper) capture has no hook thread HERE by
            // design — the helper owns suppression — so relayed truth
            // (REMOTE_CAPTURE) silences this verdict.
            tracing::warn!(
                "suppression toggle skipped: hook thread not running; local scroll may apply while driving"
            );
        }
    }

    /// Emergency release used by the watchdog. Latch first, then clear the
    /// flag: the latch wins even if the capture loop is midway through a
    /// re-assert from the shared `exclusive` flag.
    pub(super) fn force_release_local_input() {
        let _state = lock_suppression();
        SUPPRESSION_FORCE_RELEASE.store(true, Ordering::Release);
        BLOCK_LOCAL.store(false, Ordering::Release);
        reset_motion_anchor();
        // Emergency release: no shield hold — the user needs a visible
        // cursor NOW, not after a landing warp that may never come.
        SHIELD_HOLD_UNTIL_MS.store(0, Ordering::Release);
        SHIELD_FORCE_DESTROY.store(true, Ordering::Release);
        // Wake the hook thread to lift RIDEV_NOLEGACY and destroy the
        // topmost guard shield NOW. Without this post, a secure-desktop
        // takeover or watchdog release left the guard armed invisibly
        // until the next drive transition.
        let thread_id = HOOK_THREAD_ID.load(Ordering::Acquire);
        if thread_id != 0 {
            unsafe {
                if PostThreadMessageW(thread_id, WM_THEKVM_NOLEGACY, WPARAM(0), LPARAM(0)).is_err()
                {
                    tracing::warn!(
                        "emergency suppression release lost: hook thread gone; guard/NOLEGACY may persist until process exit"
                    );
                }
            }
        }
    }

    /// Lift the shield hold and destroy the shield now (see
    /// SHIELD_HOLD_UNTIL_MS): the daemon calls this right after its
    /// homecoming landing warp, so the arrow becomes visible AT the
    /// landing edge instead of flashing at the park centre.
    pub(super) fn show_cursor() {
        SHIELD_HOLD_UNTIL_MS.store(0, Ordering::Release);
        SHIELD_FORCE_DESTROY.store(true, Ordering::Release);
        let thread_id = HOOK_THREAD_ID.load(Ordering::Acquire);
        if thread_id != 0 {
            unsafe {
                let _ = PostThreadMessageW(thread_id, WM_THEKVM_NOLEGACY, WPARAM(0), LPARAM(0));
            }
        }
    }

    /// Drop the hook's last-seen pointer position so the next event only
    /// seeds the anchor. Called whenever suppression releases: the daemon
    /// may have warped the cursor meanwhile, and a delta across that warp
    /// is phantom motion.
    fn reset_motion_anchor() {
        if let Ok(mut guard) = LAST_POINT.get_or_init(|| Mutex::new(None)).lock() {
            *guard = None;
        }
    }

    fn sender() -> &'static Mutex<Option<Sender<InputEvent>>> {
        SENDER.get_or_init(|| Mutex::new(None))
    }

    fn send(event: InputEvent) {
        if let Ok(guard) = sender().lock() {
            if let Some(tx) = guard.as_ref() {
                let _ = tx.send(event);
            }
        }
    }

    pub struct Win32Capture {
        receiver: Receiver<InputEvent>,
        thread_id: u32,
    }

    impl Win32Capture {
        pub fn create() -> Result<Self, PlatformError> {
            let (tx, receiver) = mpsc::channel();
            let (ready_tx, ready_rx) = mpsc::sync_channel(1);
            let thread = std::thread::Builder::new()
                .name("thekvm-windows-hooks".into())
                .spawn(move || hook_thread(tx, ready_tx))
                .map_err(|e| PlatformError::Capture(format!("start Windows hook thread: {e}")))?;
            drop(thread);
            let thread_id = match ready_rx.recv_timeout(std::time::Duration::from_secs(5)) {
                Ok(Ok(thread_id)) => thread_id,
                Ok(Err(error)) => {
                    return Err(PlatformError::Capture(error));
                }
                Err(error) => {
                    return Err(PlatformError::Capture(format!(
                        "Windows hook thread did not initialize: {error}"
                    )));
                }
            };
            // Detaching is intentional: the receiver owns the channel and the
            // hook thread exits when its message loop receives WM_QUIT.
            Ok(Self {
                receiver,
                thread_id,
            })
        }
    }

    impl CaptureBackend for Win32Capture {
        fn next_event(
            &mut self,
            stop: &AtomicBool,
            exclusive: &AtomicBool,
            _release: &AtomicBool,
        ) -> Result<InputEvent, PlatformError> {
            loop {
                // Re-assert suppression for this backend, but under the
                // same lock as set_exclusive: an unlocked read-then-store
                // here can overwrite a drive's fresh `true` with a stale
                // `false` (the live dual-input arm line in the journal).
                let is_exclusive = {
                    let _state = lock_suppression();
                    let value = exclusive.load(Ordering::Acquire)
                        && !SUPPRESSION_FORCE_RELEASE.load(Ordering::Acquire);
                    BLOCK_LOCAL.store(value, Ordering::Release);
                    value
                };
                // Slow-path cursor/pixel glue (see slow_glue_tick): every
                // iteration while exclusive, so a cursor that escaped past
                // the hook fast path is pulled home within one tick.
                if is_exclusive {
                    slow_glue_tick();
                    // A guard pixel that failed to create at drive start
                    // leaves precision-touchpad scroll applying locally for
                    // the whole drive: ask the hook thread to retry (see
                    // request_guard_pixel_retry) until it is back.
                    if GUARD_PIXEL.load(Ordering::Acquire) == 0 {
                        request_guard_pixel_retry();
                    }
                }
                if stop.load(Ordering::Acquire) {
                    return Err(PlatformError::Capture("capture stopped".into()));
                }
                let timeout = if is_exclusive {
                    std::time::Duration::from_millis(100)
                } else {
                    std::time::Duration::from_millis(250)
                };
                match self.receiver.recv_timeout(timeout) {
                    Ok(event) => return Ok(event),
                    Err(mpsc::RecvTimeoutError::Timeout) => continue,
                    Err(mpsc::RecvTimeoutError::Disconnected) => {
                        return Err(PlatformError::Capture("Windows hook stopped".into()))
                    }
                }
            }
        }

        fn set_exclusive(&mut self, exclusive: bool) -> Result<(), PlatformError> {
            set_exclusive(exclusive);
            Ok(())
        }
    }

    impl Drop for Win32Capture {
        fn drop(&mut self) {
            set_exclusive(false);
            unsafe {
                let _ = PostThreadMessageW(self.thread_id, WM_QUIT, WPARAM(0), LPARAM(0));
            }
        }
    }

    fn hook_thread(tx: Sender<InputEvent>, ready: mpsc::SyncSender<Result<u32, String>>) {
        // The low-level hook runs on this thread; keep it ahead of
        // ordinary work so motion never waits behind a background task.
        crate::process::raise_current_thread_priority();
        if let Ok(mut guard) = sender().lock() {
            *guard = Some(tx);
        }

        let module = unsafe { GetModuleHandleW(None) }
            .map(|module| HINSTANCE(module.0))
            .unwrap_or_default();
        let keyboard = unsafe { SetWindowsHookExW(WH_KEYBOARD_LL, Some(keyboard_hook), module, 0) };
        let mouse = unsafe { SetWindowsHookExW(WH_MOUSE_LL, Some(mouse_hook), module, 0) };
        let (keyboard, mouse) = match (keyboard, mouse) {
            (Ok(keyboard), Ok(mouse)) => (keyboard, mouse),
            (keyboard, mouse) => {
                if let Ok(keyboard) = keyboard {
                    unsafe {
                        let _ = UnhookWindowsHookEx(keyboard);
                    }
                }
                if let Ok(mouse) = mouse {
                    unsafe {
                        let _ = UnhookWindowsHookEx(mouse);
                    }
                }
                let _ = ready.send(Err("SetWindowsHookExW failed".into()));
                if let Ok(mut guard) = sender().lock() {
                    *guard = None;
                }
                return;
            }
        };
        if let Ok(mut guard) = LAST_POINT.get_or_init(|| Mutex::new(None)).lock() {
            *guard = None;
        }

        // Low-level hooks provide reliable keyboard/buttons/wheel events, but
        // their WM_MOUSEMOVE points are bounded by the local desktop. Raw
        // Input gives us relative mouse deltas, so movement remains available
        // when the pointer is parked at a topology edge. If registration is
        // unavailable, keep the hook-based motion fallback rather than making
        // the whole capture backend unusable.
        let raw_input_window = match create_raw_input_window(module) {
            Ok(window) => {
                RAW_INPUT_ACTIVE.store(true, Ordering::Release);
                Some(window)
            }
            Err(error) => {
                tracing::warn!(%error, "Windows Raw Input unavailable; using hook motion fallback");
                None
            }
        };
        let thread_id = unsafe { GetCurrentThreadId() };
        let mut queue_probe = MSG::default();
        unsafe {
            let _ = PeekMessageW(&mut queue_probe, None, 0, 0, PM_NOREMOVE);
        }
        // Publish the rendezvous only after the queue exists, so a posted
        // WM_THEKVM_NOLEGACY can never land on a queue-less thread.
        HOOK_THREAD_ID.store(thread_id, Ordering::Release);
        if let Some(window) = raw_input_window {
            RAW_WINDOW.store(window.0 as isize, Ordering::Release);
        }
        // A suppress that arrived before the window existed parked the
        // flags un-applied (see apply_raw_legacy_suppression): force the
        // live BLOCK_LOCAL state now, or an early drive start leaks local
        // scroll for the whole session. The pre-reset makes this a real
        // transition even when the flags happen to match already.
        let exclusive = BLOCK_LOCAL.load(Ordering::Acquire);
        RAW_NOLEGACY.store(!exclusive, Ordering::Release);
        PTP_NOLEGACY.store(!exclusive, Ordering::Release);
        apply_raw_legacy_suppression(exclusive);
        let _ = ready.send(Ok(thread_id));

        let mut message = MSG::default();
        loop {
            let result = unsafe { GetMessageW(&mut message, None, 0, 0) };
            if result.0 <= 0 {
                break;
            }
            // Thread message from set_exclusive: apply the CURRENT local
            // suppression state on the thread that owns the RawInput
            // window. Never trust a payload here: cross-thread posts can
            // arrive out of order, and the live journal caught an arm line
            // reading `block_local=false` right after a drive start (the
            // capture loop's stale re-assert). BLOCK_LOCAL under the lock is
            // the authority; a message is only a wake-up.
            if message.hwnd.0.is_null() && message.message == WM_THEKVM_NOLEGACY {
                let suppress = {
                    let _state = lock_suppression();
                    BLOCK_LOCAL.load(Ordering::Acquire)
                };
                apply_raw_legacy_suppression(suppress);
                continue;
            }
            // Guard-only retry: never re-arms suppression, and skips even
            // the pixel once a release cleared blocking (a stale retry must
            // not park a 1x1 window over the freed desktop).
            if message.hwnd.0.is_null() && message.message == WM_THEKVM_GUARD_RETRY {
                if BLOCK_LOCAL.load(Ordering::Acquire) {
                    let _ = scroll_guard_pixel(true);
                } else if GUARD_PIXEL.load(Ordering::Acquire) != 0 {
                    // Deferred shield destruction whose hold lapsed (the
                    // call self-gates on hold expiry / force).
                    let _ = scroll_guard_pixel(false);
                }
                continue;
            }
            // Shield-hold expiry timer (see SHIELD_HOLD_UNTIL_MS): destroy
            // the deferred shield unless a new drive re-armed meanwhile.
            if message.hwnd.0.is_null() && message.message == WM_TIMER {
                if !BLOCK_LOCAL.load(Ordering::Acquire) && GUARD_PIXEL.load(Ordering::Acquire) != 0
                {
                    let _ = scroll_guard_pixel(false);
                }
                continue;
            }
            unsafe {
                let _ = TranslateMessage(&message);
                DispatchMessageW(&message);
            }
        }
        unsafe {
            let _ = UnhookWindowsHookEx(keyboard);
            let _ = UnhookWindowsHookEx(mouse);
            // Thread-owned windows die with it, but lift suppression state
            // explicitly so a lingering flag can never outlive the hooks.
            // Forced: a dying thread must not leave a held shield behind.
            SHIELD_HOLD_UNTIL_MS.store(0, Ordering::Release);
            SHIELD_FORCE_DESTROY.store(true, Ordering::Release);
            let _ = scroll_guard_pixel(false);
            RAW_INPUT_ACTIVE.store(false, Ordering::Release);
            RAW_NOLEGACY.store(false, Ordering::Release);
            PTP_NOLEGACY.store(false, Ordering::Release);
            RAW_WINDOW.store(0, Ordering::Release);
            HOOK_THREAD_ID.store(0, Ordering::Release);
            if let Some(window) = raw_input_window {
                ptp_unsubscribe();
                // Unregister EVERY usage this thread registered, not just
                // the mouse: a NOLEGACY PTP/consumer registration left
                // behind by the suppression toggle would keep altering
                // legacy delivery (and look like a phantom hold) for the
                // rest of the process. Individual calls: RIDEV_REMOVE for
                // a usage that was never registered must not mask the
                // removals that matter.
                for device in [
                    RAWINPUTDEVICE {
                        usUsagePage: 0x01,
                        usUsage: 0x02,
                        dwFlags: RIDEV_REMOVE,
                        hwndTarget: HWND::default(),
                    },
                    RAWINPUTDEVICE {
                        usUsagePage: PTP_USAGE_PAGE,
                        usUsage: PTP_USAGE_TOUCHPAD,
                        dwFlags: RIDEV_REMOVE,
                        hwndTarget: HWND::default(),
                    },
                    RAWINPUTDEVICE {
                        usUsagePage: CONSUMER_USAGE_PAGE,
                        usUsage: CONSUMER_COLLECTION,
                        dwFlags: RIDEV_REMOVE,
                        hwndTarget: HWND::default(),
                    },
                ] {
                    let _ = RegisterRawInputDevices(
                        std::slice::from_ref(&device),
                        std::mem::size_of::<RAWINPUTDEVICE>() as u32,
                    );
                }
                let _ = DestroyWindow(window);
            }
        }
        if let Ok(mut guard) = sender().lock() {
            *guard = None;
        }
    }

    unsafe extern "system" fn keyboard_hook(code: i32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
        if code == HC_ACTION as i32 {
            let info = &*(lparam.0 as *const KBDLLHOOKSTRUCT);
            // Echo suppression by magic tag, not by INJECTED flag: our own
            // SendInput events carry ECHO_TAG and are skipped, while input
            // synthesized by vendor drivers (trackpad utilities, hotkey
            // tools) is real user input and must be captured. The old flag
            // check swallowed those. Skipped echoes still count (see
            // INBOUND_ECHO): while driving out, a tagged arrival is the
            // peer driving us.
            if info.dwExtraInfo != crate::ECHO_TAG {
                let message = wparam.0 as u32;
                let pressed = matches!(message, WM_KEYDOWN | WM_SYSKEYDOWN);
                if pressed || matches!(message, WM_KEYUP | WM_SYSKEYUP) {
                    let usage = hook_key_usage(
                        info.vkCode as u16,
                        info.scanCode as u16,
                        info.flags.0 & 0x01 != 0,
                    );
                    if let Some(usage) = usage {
                        HOOK_KEY.fetch_add(1, Ordering::Relaxed);
                        send(InputEvent::Key(KeyEvent {
                            usage,
                            pressed,
                            // The LL hook carries no repeat bit; record()
                            // tags presses-while-held as repeats.
                            repeat: false,
                        }));
                        if BLOCK_LOCAL.load(Ordering::Acquire) {
                            return LRESULT(1);
                        }
                    }
                }
            } else {
                INBOUND_ECHO.fetch_add(1, Ordering::Relaxed);
            }
        }
        CallNextHookEx(None, code, wparam, lparam)
    }

    unsafe extern "system" fn mouse_hook(code: i32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
        if code == HC_ACTION as i32 {
            let info = &*(lparam.0 as *const MSLLHOOKSTRUCT);
            // Own-echo oracle for the tag-less raw channel (see
            // WheelDedup): our SendInput wheel always traverses this hook
            // tagged, while the raw channel carries no tag at all.
            if info.dwExtraInfo == crate::ECHO_TAG {
                INBOUND_ECHO.fetch_add(1, Ordering::Relaxed);
                let own_message = wparam.0 as u32;
                let now = std::time::Instant::now();
                match own_message {
                    WM_MOUSEWHEEL => {
                        wheel_dedup().note_hook(0, (info.mouseData >> 16) as i16 as i32, true, now)
                    }
                    WM_MOUSEHWHEEL => {
                        wheel_dedup().note_hook((info.mouseData >> 16) as i16 as i32, 0, true, now)
                    }
                    WM_MOUSEMOVE => {
                        // Own-echo motion note for the tag-less raw
                        // channel (see MotionEcho): our SendInput motion
                        // always traverses this hook tagged, while raw
                        // reports carry no tag. The guard still advances
                        // past echo positions so later genuine deltas
                        // stay exact — only forwarding is skipped.
                        let point = info.pt;
                        let last = LAST_POINT.get_or_init(|| Mutex::new(None));
                        if let Ok(mut guard) = last.lock() {
                            if let Some(previous) = *guard {
                                let dx = point.x.saturating_sub(previous.x);
                                let dy = point.y.saturating_sub(previous.y);
                                if dx != 0 || dy != 0 {
                                    motion_echo().note_own(dx, dy, now);
                                }
                            }
                            *guard = Some(point);
                        }
                    }
                    _ => {}
                }
            }
            // Same tag rule as the keyboard hook: skip our own echo, keep
            // everything else including vendor-synthesized scroll.
            if info.dwExtraInfo != crate::ECHO_TAG {
                // The shield window under the parked cursor answers
                // WM_SETCURSOR for the whole drive. Force the transparent
                // driving cursor (see driving_cursor) for every local
                // event we swallow: no centre-parked arrow staring at the
                // user, and no busy app's hourglass showing through.
                if BLOCK_LOCAL.load(Ordering::Acquire) {
                    let cursor = driving_cursor();
                    if !cursor.0.is_null() {
                        unsafe {
                            SetCursor(cursor);
                        }
                    }
                }
                let message = wparam.0 as u32;
                match message {
                    WM_MOUSEMOVE => {
                        if BLOCK_LOCAL.load(Ordering::Acquire) {
                            if PARK_VALID.load(Ordering::Acquire) {
                                // Driving: forward the OS-accelerated offset
                                // from the park point (see
                                // sample_hook_motion - the message point is
                                // where the cursor WOULD go), keep it home,
                                // and swallow.
                                if let Some((dx, dy)) = sample_hook_motion(info.pt) {
                                    HOOK_MOVE.fetch_add(1, Ordering::Relaxed);
                                    send(InputEvent::MouseMove { dx, dy });
                                }
                                if let Some(park) = park_point() {
                                    repark_guard_pixel(park);
                                }
                                return LRESULT(1);
                            }
                            // No guard pixel (creation failed): drive unplaced
                            // through the ordinary channel instead of freezing.
                        } else if RAW_INPUT_ACTIVE.load(Ordering::Acquire) {
                            return CallNextHookEx(None, code, wparam, lparam);
                        }
                        let point = info.pt;
                        let last = LAST_POINT.get_or_init(|| Mutex::new(None));
                        if let Ok(mut guard) = last.lock() {
                            if let Some(previous) = *guard {
                                let dx = point.x.saturating_sub(previous.x);
                                let dy = point.y.saturating_sub(previous.y);
                                if dx != 0 || dy != 0 {
                                    HOOK_MOVE.fetch_add(1, Ordering::Relaxed);
                                    send(InputEvent::MouseMove { dx, dy });
                                }
                            }
                            *guard = Some(point);
                        }
                    }
                    WM_LBUTTONDOWN | WM_LBUTTONUP => {
                        HOOK_BUTTON.fetch_add(1, Ordering::Relaxed);
                        send(InputEvent::MouseButton {
                            button: MouseButton::Left,
                            pressed: message == WM_LBUTTONDOWN,
                        });
                        if BLOCK_LOCAL.load(Ordering::Acquire) {
                            return LRESULT(1);
                        }
                    }
                    WM_RBUTTONDOWN | WM_RBUTTONUP => {
                        HOOK_BUTTON.fetch_add(1, Ordering::Relaxed);
                        send(InputEvent::MouseButton {
                            button: MouseButton::Right,
                            pressed: message == WM_RBUTTONDOWN,
                        });
                        if BLOCK_LOCAL.load(Ordering::Acquire) {
                            return LRESULT(1);
                        }
                    }
                    WM_MBUTTONDOWN | WM_MBUTTONUP => {
                        HOOK_BUTTON.fetch_add(1, Ordering::Relaxed);
                        send(InputEvent::MouseButton {
                            button: MouseButton::Middle,
                            pressed: message == WM_MBUTTONDOWN,
                        });
                        if BLOCK_LOCAL.load(Ordering::Acquire) {
                            return LRESULT(1);
                        }
                    }
                    WM_XBUTTONDOWN | WM_XBUTTONUP => {
                        let button = match (info.mouseData >> 16) as u16 {
                            XBUTTON1 => MouseButton::Back,
                            XBUTTON2 => MouseButton::Forward,
                            _ => return CallNextHookEx(None, code, wparam, lparam),
                        };
                        send(InputEvent::MouseButton {
                            button,
                            pressed: message == WM_XBUTTONDOWN,
                        });
                        HOOK_BUTTON.fetch_add(1, Ordering::Relaxed);
                        if BLOCK_LOCAL.load(Ordering::Acquire) {
                            return LRESULT(1);
                        }
                    }
                    WM_MOUSEWHEEL => {
                        // Forward the raw 120ths (one WHEEL_DELTA) untouched:
                        // precision touchpads report smooth sub-detent motion
                        // and the old `/ 120` detent truncation rounded all
                        // of it to zero, so two-finger scroll never arrived
                        // remotely on any legacy KVM. The sender downgrades
                        // to detents for older peers. Filtered against the
                        // raw HID channel (same tick, raw arrived first).
                        let now = std::time::Instant::now();
                        let (_, y) =
                            wheel_dedup().filter_hook(0, (info.mouseData >> 16) as i16 as i32, now);
                        if y != 0 {
                            HOOK_WHEEL.fetch_add(1, Ordering::Relaxed);
                            send(InputEvent::SmoothWheel { x: 0, y });
                        }
                        if BLOCK_LOCAL.load(Ordering::Acquire) {
                            repark_guard_pixel(info.pt);
                            return LRESULT(1);
                        }
                    }
                    WM_MOUSEHWHEEL => {
                        let now = std::time::Instant::now();
                        let (x, _) =
                            wheel_dedup().filter_hook((info.mouseData >> 16) as i16 as i32, 0, now);
                        if x != 0 {
                            HOOK_WHEEL.fetch_add(1, Ordering::Relaxed);
                            send(InputEvent::SmoothWheel { x, y: 0 });
                        }
                        if BLOCK_LOCAL.load(Ordering::Acquire) {
                            repark_guard_pixel(info.pt);
                            return LRESULT(1);
                        }
                    }
                    _ => {}
                }
            }
        }
        CallNextHookEx(None, code, wparam, lparam)
    }

    /// Trackpad-scroll local suppression. Precision touchpads report
    /// two-finger scroll only through the raw HID channel (WM_INPUT),
    /// which is observe-only: the OS still delivers the matching legacy
    /// WM_MOUSEWHEEL to the window under the parked cursor, so the local
    /// machine scrolls while we drive the peer. Re-registering our mouse
    /// usage with RIDEV_NOLEGACY stops legacy delivery (the low-level
    /// hook still fires, so buttons/keys keep their hook swallow path,
    /// and WM_INPUT keeps flowing, so remote forwarding is untouched).
    /// The precision-touchpad digitizer collection (0x0D/0x05) is a
    /// separate HID top-level collection whose synthesized scroll bypasses
    /// the mouse-usage flag entirely, so it gets the same NOLEGACY toggle
    /// on the same sink window (WM_INPUT still flows for forwarding).
    /// Runs on the hook thread; idempotent across repeated transitions.
    ///
    /// Belt and braces for the digitizer path: the OS translates PTP pan
    /// straight into app windows (past both the hook and NOLEGACY), so
    /// the drive ALSO parks a 1x1 guard pixel under the held cursor (see
    /// scroll_guard_pixel) to catch that translation. Either layer alone
    /// leaks on some hardware; together they hold. DO NOT remove one
    /// side of this pairing to "simplify": that simplification is dual
    /// scroll (see the DUAL-SCROLL CONTRACT above).
    fn apply_raw_legacy_suppression(suppress: bool) {
        // Scaffolding: suppression transitions at the hook thread.
        tracing::debug!(
            suppress,
            block_local = BLOCK_LOCAL.load(Ordering::Acquire),
            "apply_raw_legacy_suppression"
        );
        // Park/lift the guard pixel on the same transition (same thread:
        // it owns the window, like the RawInput window above). The pixel
        // is independent of RawInput registration, so it parks even on a
        // RawInput-less machine and the PTP-direct path stays closed
        // there too. Idempotent: parking an existing pixel (or lifting a
        // missing one) is a no-op. A creation failure is retried by
        // slow_glue_tick while the drive holds suppression.
        let _ = scroll_guard_pixel(suppress);
        if !RAW_INPUT_ACTIVE.load(Ordering::Acquire) {
            // The RawInput window is not up yet: a suppress request now
            // must NOT consume the flag transition. The swaps below would
            // eat it (armed-but-never-applied) and the drive would scroll
            // locally forever with zero evidence. Park the flags
            // un-applied instead; hook-thread init force-applies the live
            // BLOCK_LOCAL right after creating the window (see
            // hook_thread), so an early drive start still holds.
            RAW_NOLEGACY.store(false, Ordering::Release);
            PTP_NOLEGACY.store(false, Ordering::Release);
            CONSUMER_NOLEGACY.store(false, Ordering::Release);
            return;
        }
        let mouse_changed = RAW_NOLEGACY.swap(suppress, Ordering::AcqRel) != suppress;
        let ptp_changed = PTP_NOLEGACY.swap(suppress, Ordering::AcqRel) != suppress;
        let consumer_changed = CONSUMER_NOLEGACY.swap(suppress, Ordering::AcqRel) != suppress;
        if !mouse_changed && !ptp_changed && !consumer_changed {
            return;
        }
        if !RAW_INPUT_ACTIVE.load(Ordering::Acquire) {
            // Window died between the check above and the swaps: un-eat
            // the transitions (see the park-unapplied comment above) so
            // the flags never claim a suppression that is not applied.
            RAW_NOLEGACY.store(false, Ordering::Release);
            PTP_NOLEGACY.store(false, Ordering::Release);
            CONSUMER_NOLEGACY.store(false, Ordering::Release);
            return;
        }
        let hwnd = HWND(RAW_WINDOW.load(Ordering::Acquire) as *mut std::ffi::c_void);
        if hwnd.0.is_null() {
            // Same strand shape as above (live-proven: the PTP flag sat
            // claimed-but-never-applied and its engage line never logged
            // again): un-eat, loudly, instead of returning claimed.
            RAW_NOLEGACY.store(false, Ordering::Release);
            PTP_NOLEGACY.store(false, Ordering::Release);
            CONSUMER_NOLEGACY.store(false, Ordering::Release);
            tracing::warn!(
                suppress,
                "suppression window missing at toggle time; flags parked un-applied, init force-applies"
            );
            return;
        }
        let flags = if suppress {
            RIDEV_INPUTSINK | RIDEV_NOLEGACY
        } else {
            RIDEV_INPUTSINK
        };
        if mouse_changed {
            let device = RAWINPUTDEVICE {
                usUsagePage: 0x01,
                usUsage: 0x02,
                dwFlags: flags,
                hwndTarget: hwnd,
            };
            match unsafe {
                RegisterRawInputDevices(
                    std::slice::from_ref(&device),
                    std::mem::size_of::<RAWINPUTDEVICE>() as u32,
                )
            } {
                Ok(_) => tracing::info!(
                    suppress,
                    "RawInput legacy delivery toggled for the drive session"
                ),
                Err(error) => {
                    // A failed registration must not leave the flag
                    // claiming suppression: the drive-start proof line
                    // below reads these flags, and a lie there is dual
                    // scroll with a clean journal — the worst kind.
                    RAW_NOLEGACY.store(false, Ordering::Release);
                    tracing::warn!(
                        %error,
                        suppress,
                        "RawInput legacy toggle failed; trackpad scroll may apply locally while driving"
                    );
                }
            }
        }
        if ptp_changed {
            // Digitizer-only toggle: observe-only WM_INPUT keeps flowing,
            // so the PTP scroll channel still forwards while local legacy
            // synthesis stops. Best effort — desktops without a touchpad
            // simply have nothing to suppress.
            let digitizer = RAWINPUTDEVICE {
                usUsagePage: PTP_USAGE_PAGE,
                usUsage: PTP_USAGE_TOUCHPAD,
                dwFlags: flags,
                hwndTarget: hwnd,
            };
            match unsafe {
                RegisterRawInputDevices(
                    std::slice::from_ref(&digitizer),
                    std::mem::size_of::<RAWINPUTDEVICE>() as u32,
                )
            } {
                Ok(_) => tracing::info!(
                    suppress,
                    "precision-touchpad legacy delivery toggled for the drive session"
                ),
                Err(error) => {
                    // Live-proven deterministic on some stacks (Windows
                    // rejects NOLEGACY for the digitizer collection): the
                    // flag must not claim it, and the refusal must be
                    // VISIBLE (once per process) — a debug here hid the
                    // missing layer for entire releases. The guard pixel
                    // below is then the only PTP-direct layer standing.
                    PTP_NOLEGACY.store(false, Ordering::Release);
                    if !WARNED_PTP_NOLEGACY.swap(true, Ordering::AcqRel) {
                        tracing::warn!(
                            %error,
                            "precision-touchpad NOLEGACY refused by Windows; guard pixel is the only PTP-direct suppression layer"
                        );
                    }
                }
            }
        }
        if consumer_changed {
            // Consumer media keys never produce a hook event, so the hook
            // swallow above cannot stop them reaching local apps: the
            // volume would change LOCALLY while driving. NOLEGACY stops
            // the legacy APPCOMMAND/VK synthesis; WM_INPUT keeps flowing,
            // so remote forwarding is untouched. Best effort with the
            // same never-lie flag discipline as the digitizer above.
            let consumer = RAWINPUTDEVICE {
                usUsagePage: CONSUMER_USAGE_PAGE,
                usUsage: CONSUMER_COLLECTION,
                dwFlags: flags,
                hwndTarget: hwnd,
            };
            match unsafe {
                RegisterRawInputDevices(
                    std::slice::from_ref(&consumer),
                    std::mem::size_of::<RAWINPUTDEVICE>() as u32,
                )
            } {
                Ok(_) => tracing::info!(
                    suppress,
                    "consumer media-key legacy delivery toggled for the drive session"
                ),
                Err(error) => {
                    CONSUMER_NOLEGACY.store(false, Ordering::Release);
                    if !WARNED_CONSUMER_NOLEGACY.swap(true, Ordering::AcqRel) {
                        tracing::warn!(
                            %error,
                            "consumer media-key NOLEGACY refused by Windows; volume keys may apply locally while driving"
                        );
                    }
                }
            }
        }
        if suppress {
            // Drive-start suppression proof: one INFO line naming every
            // layer's armed state, so the next dual-scroll report starts
            // from evidence (which layer stood down) instead of guesses.
            tracing::info!(
                block_local = BLOCK_LOCAL.load(Ordering::Acquire),
                raw_nolegacy = RAW_NOLEGACY.load(Ordering::Acquire),
                ptp_nolegacy = PTP_NOLEGACY.load(Ordering::Acquire),
                consumer_nolegacy = CONSUMER_NOLEGACY.load(Ordering::Acquire),
                guard_pixel = GUARD_PIXEL.load(Ordering::Acquire) != 0,
                raw_active = RAW_INPUT_ACTIVE.load(Ordering::Acquire),
                "local suppression armed for the drive session"
            );
        }
    }

    /// Scroll-guard pixel: a 1x1 topmost window parked exactly under the
    /// held cursor while driving. The OS translates precision-touchpad
    /// pan straight into the window under the cursor — past the low-level
    /// hook (which never sees it) and past RIDEV_NOLEGACY (which stops
    /// raw-legacy synthesis, not the PTP stack's own translation). Giving
    /// that translation OUR pixel to land on keeps local apps from
    /// scrolling while we drive the peer. The window ignores everything
    /// (DefWindowProc), never activates, never shows in the taskbar, and
    /// dies with the drive (or the thread): positioned under the cursor
    /// sprite it is invisible in practice. Best-effort creation — a
    /// missing pixel only costs the pre-existing behavior, never the
    /// drive. DO NOT delete this to "simplify" the three suppression
    /// layers: without it, precision-touchpad scroll applies locally on
    /// every drive (dual scroll), because neither the hook nor NOLEGACY
    /// can see that path. Paired with repark_guard_pixel below, which
    /// keeps it glued to a nudged cursor mid-drive.
    /// Returns true when a guard pixel is parked for `show == true` (created
    /// now or already up); false when placement failed, so the caller can
    /// retry (see [`slow_glue_tick`]). For `show == false` it always returns
    /// true. PARK_VALID is set only on a real create, so the cursor glue never
    /// runs with no pixel underneath it.
    fn scroll_guard_pixel(show: bool) -> bool {
        unsafe extern "system" fn guard_proc(
            hwnd: HWND,
            message: u32,
            wparam: WPARAM,
            lparam: LPARAM,
        ) -> LRESULT {
            // Deterministic cursor while driving: this shield sits under
            // the parked cursor, so the OS asks IT for the cursor shape.
            // Answer transparent (see driving_cursor): the parked centre
            // must not show as a stuck arrow mid-drive, and a frozen
            // hourglass from a busy app under the park must not show
            // either. Handled means TRUE.
            if message == WM_SETCURSOR {
                let cursor = driving_cursor();
                if !cursor.0.is_null() {
                    unsafe {
                        SetCursor(cursor);
                    }
                }
                return LRESULT(1);
            }
            // The shield is the PTP translation target for the whole
            // desktop while driving: swallow every wheel it receives so
            // no local window can scroll behind the drive.
            if message == WM_MOUSEWHEEL || message == WM_MOUSEHWHEEL {
                return LRESULT(0);
            }
            unsafe { DefWindowProcW(hwnd, message, wparam, lparam) }
        }
        unsafe {
            if !show {
                // Shield hold: suppression has already released (input is
                // free — BLOCK_LOCAL flips independently), but keep the
                // cursor CONCEALED at the park until the daemon's landing
                // warp signals show_cursor(). Without this the arrow
                // appears at screen centre the moment the shield dies and
                // only then teleports to the landing edge (visible centre
                // flash on every return, up to ~300ms). A timer destroys
                // the shield if no show ever comes (crash paths).
                if !shield_release_due() && GUARD_PIXEL.load(Ordering::Acquire) != 0 {
                    let _ = SetTimer(HWND::default(), SHIELD_TIMER_ID, 650, None);
                    return true;
                }
                let _ = KillTimer(HWND::default(), SHIELD_TIMER_ID);
                GUARD_SHIELD.store(false, Ordering::Release);
                let raw = GUARD_PIXEL.swap(0, Ordering::AcqRel);
                if raw != 0 {
                    let _ = DestroyWindow(HWND(raw as *mut std::ffi::c_void));
                }
                GUARD_POS.store(u64::MAX, Ordering::Release);
                // Publish the park as a one-shot homecoming hint before the
                // validity gate drops (see LAST_PARK): a resync that runs on
                // the next line must not adopt the park as desktop truth.
                LAST_PARK.store(PARK_POINT.load(Ordering::Acquire), Ordering::Release);
                LAST_PARK_VALID.store(PARK_VALID.load(Ordering::Acquire), Ordering::Release);
                PARKED_FROM_VALID.store(false, Ordering::Release);
                PARK_VALID.store(false, Ordering::Release);
                // The next local hook event must seed the delta baseline
                // instead of differencing against the park (a stale baseline
                // is one phantom jump after every drive).
                if let Ok(mut last) = LAST_POINT.get_or_init(|| Mutex::new(None)).lock() {
                    *last = None;
                }
                return true;
            }
            if GUARD_PIXEL.load(Ordering::Acquire) != 0 {
                // Shield survived a deferred release (hold still
                // pending): a re-arm cancels the destroy timer and the
                // existing shield/park stay valid as-is.
                let _ = KillTimer(HWND::default(), SHIELD_TIMER_ID);
                return true;
            }
            // Park at the CENTER of the virtual desktop. Deskflow does the
            // same (warpCursor(m_xCenter, m_yCenter)): while this machine is
            // being driven from elsewhere, the local cursor is glued to the
            // park, and every physical move is sampled as a displacement
            // from it (see sample_parked_motion). An edge-adjacent park has
            // no headroom in the outward direction - the cursor clips there
            // and exactly the deltas that continue a crossing are lost.
            let width = GetSystemMetrics(SM_CXVIRTUALSCREEN).max(1);
            let height = GetSystemMetrics(SM_CYVIRTUALSCREEN).max(1);
            let point = POINT {
                x: GetSystemMetrics(SM_XVIRTUALSCREEN) + width / 2,
                y: GetSystemMetrics(SM_YVIRTUALSCREEN) + height / 2,
            };
            // PRE_WARP baseline (see PARKED_FROM): queued hook events still
            // carry points computed from this position.
            let mut from = POINT::default();
            if unsafe { GetCursorPos(&mut from) }.is_ok() {
                PARKED_FROM.store(
                    (from.x as u32 as u64) | ((from.y as u32 as u64) << 32),
                    Ordering::Release,
                );
                PARKED_FROM_VALID.store(true, Ordering::Release);
            } else {
                PARKED_FROM_VALID.store(false, Ordering::Release);
            }
            // NOTE (conceal-before-warp): the shield is created AND the
            // transparent cursor shape is forced BEFORE the SetCursorPos
            // to the park below. Previously the warp ran first and the
            // shield after, so the normal arrow was drawn at screen
            // centre for at least a frame on EVERY crossing — this hook
            // thread cannot conceal anything while it is executing this
            // function. The park point store / LAST_POINT seed likewise
            // move after the shield: PARK_VALID (set at the tail) remains
            // the single "glue may run" gate.
            let instance: HINSTANCE = GetModuleHandleW(None).unwrap_or_default().into();
            const GUARD_CLASS: &[u16] = &[
                'T' as u16, 'h' as u16, 'e' as u16, 'K' as u16, 'v' as u16, 'm' as u16, 'G' as u16,
                'u' as u16, 'a' as u16, 'r' as u16, 'd' as u16, 0,
            ];
            let _ = RegisterClassW(&WNDCLASSW {
                lpfnWndProc: Some(guard_proc),
                hInstance: instance,
                hCursor: driving_cursor(),
                lpszClassName: PCWSTR(GUARD_CLASS.as_ptr()),
                ..Default::default()
            });
            const GUARD_NAME: &[u16] = &[0];
            let shield_x = GetSystemMetrics(SM_XVIRTUALSCREEN);
            let shield_y = GetSystemMetrics(SM_YVIRTUALSCREEN);
            let shield_w = GetSystemMetrics(SM_CXVIRTUALSCREEN).max(1);
            let shield_h = GetSystemMetrics(SM_CYVIRTUALSCREEN).max(1);
            let hwnd = CreateWindowExW(
                WS_EX_TOPMOST | WS_EX_TOOLWINDOW | WS_EX_NOACTIVATE | WS_EX_LAYERED,
                PCWSTR(GUARD_CLASS.as_ptr()),
                PCWSTR(GUARD_NAME.as_ptr()),
                WS_POPUP,
                shield_x,
                shield_y,
                shield_w,
                shield_h,
                HWND::default(),
                HMENU::default(),
                instance,
                None,
            );
            let shield_ok = match hwnd {
                Ok(window) => {
                    // Alpha 1: invisible to the user, still hit-testable
                    // (alpha 0 would make the window click-through and the
                    // PTP translation would land in the local app again).
                    let _ = SetLayeredWindowAttributes(window, COLORREF(0), 1, LWA_ALPHA);
                    let _ = SetWindowPos(
                        window,
                        HWND_TOPMOST,
                        shield_x,
                        shield_y,
                        shield_w,
                        shield_h,
                        SWP_NOACTIVATE | SWP_SHOWWINDOW,
                    );
                    let _ = ShowWindow(window, SW_SHOWNOACTIVATE);
                    GUARD_POS.store(u64::MAX, Ordering::Release);
                    GUARD_PIXEL.store(window.0 as isize, Ordering::Release);
                    GUARD_SHIELD.store(true, Ordering::Release);
                    log_park_window(point);
                    tracing::debug!("scroll-guard shield covering the virtual screen");
                    true
                }
                Err(error) => {
                    // Keep PARK_VALID false (see above) so the failed pixel
                    // leaves no blind glue; slow_glue_tick retries. A missing
                    // pixel used to hide at debug while the PTP NOLEGACY
                    // refusal hid beside it — both PTP-direct layers down with
                    // a clean journal. Warn once per process instead.
                    PARK_VALID.store(false, Ordering::Release);
                    if !WARNED_GUARD_PIXEL.swap(true, Ordering::AcqRel) {
                        tracing::warn!(%error, "scroll-guard pixel unavailable; precision-touchpad scroll may apply locally while driving");
                    }
                    false
                }
            };
            // Conceal, THEN warp: the shield (topmost, transparent class
            // cursor) is up and this thread's cursor shape is forced
            // transparent, so the teleport to the park centre is never
            // drawn. The hook re-asserts the same shape on every pumped
            // event while driving.
            // Scaffolding (park-relapse forensics): every executed park
            // warp leaves one line with the gating state — a warp that
            // fires while BLOCK_LOCAL is false is the relapse signature.
            tracing::info!(
                block_local = BLOCK_LOCAL.load(Ordering::Acquire),
                park_valid = PARK_VALID.load(Ordering::Acquire),
                hold_active = !shield_release_due(),
                "crossing record: PARK WARP executed"
            );
            PARK_WARP_COUNT.fetch_add(1, Ordering::Relaxed);
            PARK_WARP_LAST_BLOCK.store(BLOCK_LOCAL.load(Ordering::Acquire), Ordering::Release);
            PARK_WARP_LAST_MS.store(uptime_ms(), Ordering::Release);
            unsafe {
                let _ = SetCursor(driving_cursor());
                let _ = SetCursorPos(point.x, point.y);
            }
            // The park point doubles as the cursor glue below (see
            // glue_cursor_to_park). PARK_VALID is set only now that the
            // window really exists: a blind glue would yank the cursor
            // while nothing catches the PTP translation.
            let packed_point = (point.x as u32 as u64) | ((point.y as u32 as u64) << 32);
            PARK_POINT.store(packed_point, Ordering::Release);
            // A new park starts a new physical baseline: drop any
            // banked sub-pixel remainder from the previous drive so it
            // cannot emit a phantom pixel at the next entry.
            if let Ok(mut bank) = HOOK_FRAC_BANK.lock() {
                *bank = (0, 0);
            }
            if motion_diag_enabled() {
                let from = if PARKED_FROM_VALID.load(Ordering::Acquire) {
                    let packed = PARKED_FROM.load(Ordering::Acquire);
                    Some((packed as u32 as i32, (packed >> 32) as u32 as i32))
                } else {
                    None
                };
                tracing::info!(
                    target: "thekvm::motion_diag",
                    source = "park",
                    park_x = point.x,
                    park_y = point.y,
                    from_x = from.map(|p| p.0),
                    from_y = from.map(|p| p.1),
                    "motion diag"
                );
            }
            if let Ok(mut last) = LAST_POINT.get_or_init(|| Mutex::new(None)).lock() {
                *last = Some(point);
            }
            if shield_ok {
                PARK_VALID.store(true, Ordering::Release);
            }
            shield_ok
        }
    }

    /// Park-context telemetry (see the hourglass reports): name the window
    /// under the parked cursor once per drive. A parked cursor over a
    /// busy/loading app flickers that app's hourglass against the pixel's
    /// arrow as physical moves jitter past the glue — which reads as our
    /// glitch while the app underneath is the one busy. Best effort, one
    /// INFO line, no behavior change.
    fn log_park_window(point: POINT) {
        unsafe {
            let hwnd = WindowFromPoint(point);
            if hwnd.0.is_null() {
                return;
            }
            let mut pid = 0u32;
            GetWindowThreadProcessId(hwnd, Some(&mut pid));
            let mut name = String::from("?");
            if let Ok(handle) = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid) {
                let mut buf = [0u16; 260];
                let mut len = buf.len() as u32;
                if QueryFullProcessImageNameW(
                    handle,
                    PROCESS_NAME_WIN32,
                    windows::core::PWSTR(buf.as_mut_ptr()),
                    &mut len,
                )
                .is_ok()
                {
                    name = String::from_utf16_lossy(&buf[..len as usize]);
                }
                let _ = CloseHandle(handle);
            }
            tracing::info!(x = point.x, y = point.y, pid, window_process = %name, "drive parked over this window");
        }
    }

    /// Drag the guard pixel back under the live cursor. Parked once at
    /// suppression time, the pixel goes stale the moment a palm brush
    /// nudges the real cursor a pixel or two mid-drive — and the PTP
    /// stack translates into whatever window is under the cursor NOW,
    /// so one nudge reopens dual scroll for the rest of the drive.
    /// Called on every swallowed wheel tick (hook thread, no allocs, one
    /// syscall): the leak window closes after a single tick instead of
    /// staying open. No-op when the pixel was never parked.
    fn repark_guard_pixel(point: POINT) {
        if GUARD_SHIELD.load(Ordering::Acquire) {
            // The shield covers the whole virtual screen: there is no
            // under-cursor target to chase.
            return;
        }
        let raw = GUARD_PIXEL.load(Ordering::Acquire);
        if raw == 0 {
            return;
        }
        let packed = (point.x as u32 as u64) | ((point.y as u32 as u64) << 32);
        if GUARD_POS.swap(packed, Ordering::AcqRel) == packed {
            return;
        }
        unsafe {
            let _ = SetWindowPos(
                HWND(raw as *mut std::ffi::c_void),
                HWND_TOPMOST,
                point.x,
                point.y,
                0,
                0,
                SWP_NOSIZE | SWP_NOACTIVATE,
            );
        }
    }

    /// Repark the guard pixel under the LIVE cursor after a scroll the hook
    /// never saw (raw HID wheel, PTP pan). The hook paths above repark on
    /// every swallowed tick with the event's own coordinates; raw/PTP
    /// events carry none, so without this the pixel sits at the last hook
    /// position while the cursor drifted — and the PTP stack translates
    /// into the app under the drifted cursor (dual scroll) for pure-trackpad
    /// scrollers who generate no hook ticks at all. Throttled to one
    /// reposition per 50 ms; no-op when no drive parked a pixel.
    fn repark_guard_pixel_at_cursor() {
        static LAST_MS: AtomicU64 = AtomicU64::new(0);
        static T0: OnceLock<std::time::Instant> = OnceLock::new();
        if GUARD_SHIELD.load(Ordering::Acquire) {
            return;
        }
        if GUARD_PIXEL.load(Ordering::Acquire) == 0 {
            return;
        }
        let t0 = T0.get_or_init(std::time::Instant::now);
        let now_ms = t0.elapsed().as_millis() as u64;
        if now_ms.wrapping_sub(LAST_MS.load(Ordering::Relaxed)) < 50 {
            return;
        }
        LAST_MS.store(now_ms, Ordering::Relaxed);
        let mut point = POINT::default();
        if unsafe { GetCursorPos(&mut point) }.is_err() {
            return;
        }
        repark_guard_pixel(point);
    }

    /// Glue the local cursor back onto the park point while driving.
    /// Swallowing a motion event stops its DELIVERY, but absolute-position
    /// devices (and any reposition the hook never sees) still move the OS
    /// cursor itself — and the PTP stack translates into whatever window
    /// is under the cursor NOW, not where the pixel was parked. Snapping
    /// back keeps cursor, pixel, and translation target glued to one
    /// pixel for the whole drive (a parked cursor that cannot wander is
    /// also the honest UX: local input is driving the peer, not here).
    /// No-op unless parked, and a no-op syscall when already home — so
    /// the common case costs one packed-integer compare. Terminates: the
    /// snap-back motion re-enters the hook already home.
    fn glue_cursor_to_park(point: POINT) {
        // BLOCK_LOCAL gate (defense in depth; currently uncalled in
        // prod paths): PARK_VALID stays true through the post-release
        // shield hold, and gluing then would re-park a landed cursor.
        if !BLOCK_LOCAL.load(Ordering::Acquire) || !PARK_VALID.load(Ordering::Acquire) {
            return;
        }
        let packed = PARK_POINT.load(Ordering::Acquire);
        let park = POINT {
            x: packed as u32 as i32,
            y: (packed >> 32) as u32 as i32,
        };
        if point.x == park.x && point.y == park.y {
            return;
        }
        unsafe {
            let _ = SetCursorPos(park.x, park.y);
        }
    }

    /// Current park point, when one is parked. Read-only: used by the
    /// cursor glue and the guard-pixel repark.
    fn park_point() -> Option<POINT> {
        if !PARK_VALID.load(Ordering::Acquire) {
            return None;
        }
        let packed = PARK_POINT.load(Ordering::Acquire);
        Some(POINT {
            x: packed as u32 as i32,
            y: (packed >> 32) as u32 as i32,
        })
    }

    /// Displacement from the park point, or None when the cursor is home.
    /// Pure so the sampling arithmetic (including negative offsets on a
    /// multi-monitor desktop) is unit-tested away from the OS.
    fn parked_delta(point: (i32, i32), park: (i32, i32)) -> Option<(i32, i32)> {
        let dx = point.0.saturating_sub(park.0);
        let dy = point.1.saturating_sub(park.1);
        (dx != 0 || dy != 0).then_some((dx, dy))
    }

    /// Deskflow bogus-zone: a delta of roughly half the desktop is a
    /// warp-race artefact (a queued pre-warp position delivered after the
    /// warp), never a real mouse displacement. Pure for tests.
    fn is_bogus_delta(dx: i32, dy: i32, width: i32, height: i32) -> bool {
        let half_w = (width / 2 - 10).max(1);
        let half_h = (height / 2 - 10).max(1);
        dx.abs() > half_w || dy.abs() > half_h
    }

    /// Physical/logical scale in percent (96 = 100%) for THIS process.
    /// The capture process is DPI-unaware, so `GetDpiForSystem` reports 96 -
    /// but the low-level hook delivers `MSLLHOOKSTRUCT.pt` in PHYSICAL pixels
    /// while every other coordinate we hold (the park, `GetCursorPos`,
    /// `SetCursorPos`, `GetSystemMetrics`) is LOGICAL. Measuring
    /// physical/logical from the desktop caps bridges exactly those two
    /// spaces (a 1920-physical / 1536-logical primary is 125% -> 120). This
    /// is the fix for the phantom drift: without it every forwarded delta
    /// carried the park's DPI offset (e.g. +192,+120) and walked the peer
    /// cursor to an edge on its own, returning control instantly.
    fn capture_dpi() -> u32 {
        static DPI: OnceLock<u32> = OnceLock::new();
        *DPI.get_or_init(|| unsafe {
            let width = GetSystemMetrics(SM_CXSCREEN).max(1);
            let dc = GetDC(None);
            if !dc.0.is_null() {
                let physical = GetDeviceCaps(dc, DESKTOPHORZRES);
                let _ = ReleaseDC(None, dc);
                if physical > width {
                    return ((u64::from(physical as u32) * 96 + u64::from(width as u32) / 2)
                        / u64::from(width as u32)) as u32;
                }
            }
            // Aware caller (or no device caps): the API is then truthful.
            let api = windows::Win32::UI::HiDpi::GetDpiForSystem();
            if api > 96 {
                api
            } else {
                96
            }
        })
    }

    /// Convert a PHYSICAL point (the low-level hook's space) into the
    /// daemon's LOGICAL pixel space. Identity at 100%.
    fn physical_to_logical(point: (i32, i32)) -> (i32, i32) {
        scale_point_to_logical(point, capture_dpi())
    }

    /// Pure physical->logical conversion for a dpi (96 = 100%), so the
    /// scaling is unit-tested away from the OS.
    fn scale_point_to_logical(point: (i32, i32), dpi: u32) -> (i32, i32) {
        let dpi = i64::from(dpi);
        if dpi <= 96 {
            return point;
        }
        // Round-to-nearest (was truncating): a warped/converted point
        // must land on the pixel the OS would choose, or tracked and
        // visible cursors disagree by a pixel at every hop.
        let scale = |value: i32| -> i32 {
            let v = i64::from(value) * 96;
            let rounded = if v >= 0 {
                (v + dpi / 2) / dpi
            } else {
                -((-v + dpi / 2) / dpi)
            };
            rounded.clamp(i64::from(i32::MIN), i64::from(i32::MAX)) as i32
        };
        (scale(point.0), scale(point.1))
    }

    /// Banked physical-delta -> logical-delta conversion: the physical
    /// remainder carries across events, so creeping motion at 125% DPI
    /// (1 physical px per report from a re-parked cursor) emits a
    /// logical pixel every 1.25 reports instead of never. Pure for
    /// tests; `bank` is (x, y) remainders in physical*96 units, always
    /// kept in (-dpi, dpi) by construction. Truncation toward zero is
    /// deliberate: reversals spend the bank back symmetrically.
    fn banked_physical_delta(
        phys_dx: i64,
        phys_dy: i64,
        dpi: u32,
        bank: &mut (i64, i64),
    ) -> (i32, i32) {
        let dpi = i64::from(dpi.max(1));
        if dpi <= 96 {
            bank.0 = 0;
            bank.1 = 0;
            return (
                phys_dx.clamp(i64::from(i32::MIN), i64::from(i32::MAX)) as i32,
                phys_dy.clamp(i64::from(i32::MIN), i64::from(i32::MAX)) as i32,
            );
        }
        let axis = |delta: i64, remainder: &mut i64| -> i32 {
            let acc = delta.saturating_mul(96).saturating_add(*remainder);
            let emit = acc / dpi;
            *remainder = acc - emit * dpi;
            emit.clamp(i64::from(i32::MIN), i64::from(i32::MAX)) as i32
        };
        (axis(phys_dx, &mut bank.0), axis(phys_dy, &mut bank.1))
    }

    /// Logical park -> physical park, round-half-away-from-zero to match
    /// win32k's MulDiv conversion behind SetCursorPos/hook points.
    fn logical_park_to_physical(park: (i32, i32), dpi: u32) -> (i64, i64) {
        let dpi = i64::from(dpi.max(1));
        let conv = |v: i32| -> i64 {
            let scaled = i64::from(v) * dpi;
            if scaled >= 0 {
                (scaled + 48) / 96
            } else {
                -((-scaled + 48) / 96)
            }
        };
        (conv(park.0), conv(park.1))
    }

    /// Deskflow-parity motion sampling while driving: read the OS-ACCELERATED
    /// cursor offset from the park point, forward it, and warp the cursor
    /// home. The local cursor is glued to the park, so after the OS applies
    /// its pointer ballistics the visible offset from park IS the
    /// displacement the user's hand travelled - exactly what Deskflow's
    /// `onMouseMove` computes from `GetCursorPos`. Forwarding raw HID counts
    /// instead sends device units, not pixels: on a 125% display with
    /// pointer acceleration they run ahead of (or behind) the visible
    /// cursor, which is the "too fast and imprecise" feel and why the
    /// virtual edge was reached before the cursor visibly got there.
    ///
    /// Called from both the hook proc and the raw-input window proc, but the
    /// SAMPLE_LOCK plus the post-sample warp makes it exactly-once: the
    /// first caller consumes the displacement, the second reads the park
    /// and forwards nothing. A warp-race event (a queued pre-warp position
    /// delivered after the warp) is rejected by the bogus-zone check, the
    /// same guard Deskflow applies in `onMouseMove`.
    fn sample_parked_motion(source: &str) -> Option<(i32, i32)> {
        if !BLOCK_LOCAL.load(Ordering::Acquire) {
            return None;
        }
        let _serial = SAMPLE_LOCK
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let park = park_point()?;
        let diag = motion_diag_enabled();
        let last_before = if diag {
            LAST_POINT
                .get_or_init(|| Mutex::new(None))
                .lock()
                .ok()
                .and_then(|guard| *guard)
                .map(|p| (p.x, p.y))
        } else {
            None
        };
        // Bounded drain: read the displacement, warp home, and re-read. A
        // cursor update applied between a read and the warp would be
        // overwritten unseen; the next read still sees it and adds it. Three
        // rounds absorb every realistic burst, and anything later remains as
        // a fresh offset from park for the next event - nothing is lost.
        let mut total_x: i64 = 0;
        let mut total_y: i64 = 0;
        for _ in 0..3 {
            let mut point = POINT::default();
            if unsafe { GetCursorPos(&mut point) }.is_err() {
                break;
            }
            let Some((step_x, step_y)) = parked_delta((point.x, point.y), (park.x, park.y)) else {
                break;
            };
            total_x += i64::from(step_x);
            total_y += i64::from(step_y);
            // Never re-park after suppression released: a homecoming
            // warp racing this sampler must stick (the daemon's verified
            // warp retries regardless; this keeps the race window shut
            // in-process instead of relying on the retry).
            if BLOCK_LOCAL.load(Ordering::Acquire) {
                unsafe {
                    let _ = SetCursorPos(park.x, park.y);
                }
            }
        }
        let dx = total_x.clamp(i64::from(i32::MIN), i64::from(i32::MAX)) as i32;
        let dy = total_y.clamp(i64::from(i32::MIN), i64::from(i32::MAX)) as i32;
        if dx == 0 && dy == 0 {
            motion_diag(
                source,
                None,
                Some((park.x, park.y)),
                (park.x, park.y),
                last_before,
                "zero",
                0,
                0,
            );
            return None;
        }
        // Bogus-zone: a stale event from before the last warp reads as a
        // jump of roughly half the desktop. Deskflow drops those too
        // (bogusZoneSize) instead of injecting a phantom reverse motion.
        let (width, height) = unsafe {
            (
                GetSystemMetrics(SM_CXVIRTUALSCREEN),
                GetSystemMetrics(SM_CYVIRTUALSCREEN),
            )
        };
        let bogus = is_bogus_delta(dx, dy, width, height);
        if let Ok(mut last) = LAST_POINT.get_or_init(|| Mutex::new(None)).lock() {
            *last = Some(park);
        }
        if bogus {
            motion_diag(
                source,
                None,
                Some((dx + park.x, dy + park.y)),
                (park.x, park.y),
                last_before,
                "bogus",
                dx,
                dy,
            );
            return None;
        }
        // Own-echo filter (see MotionEcho): the peer's injection during a
        // dual drive moves this cursor away from park too, and must not be
        // forwarded back to it.
        let now = std::time::Instant::now();
        let (dx, dy) = motion_echo().filter_raw(dx, dy, now);
        let decision = if dx != 0 || dy != 0 {
            "forward"
        } else {
            "echo"
        };
        motion_diag(
            source,
            None,
            Some((dx + park.x, dy + park.y)),
            (park.x, park.y),
            last_before,
            decision,
            dx,
            dy,
        );
        (dx != 0 || dy != 0).then_some((dx, dy))
    }

    /// Hook-side sampler: the low-level hook runs BEFORE the cursor moves,
    /// so while we swallow the event GetCursorPos (see
    /// sample_parked_motion) still reads the park point and can never see a
    /// delta - the drive forwarded nothing at all. The hook's own message
    /// point is where Windows WOULD place the cursor, already accelerated:
    /// exactly Deskflow's `mx,my` in `onMouseMove`. Forward (point - park),
    /// keep the cursor parked, and let the caller swallow.
    fn sample_hook_motion(point: POINT) -> Option<(i32, i32)> {
        if !BLOCK_LOCAL.load(Ordering::Acquire) {
            return None;
        }
        let _serial = SAMPLE_LOCK
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let park = park_point()?;
        let diag = motion_diag_enabled();
        let (entry_cursor, last_before) = if diag {
            let mut cursor = POINT::default();
            let cursor = unsafe { GetCursorPos(&mut cursor) }
                .ok()
                .map(|()| (cursor.x, cursor.y));
            let last = LAST_POINT
                .get_or_init(|| Mutex::new(None))
                .lock()
                .ok()
                .and_then(|guard| *guard)
                .map(|p| (p.x, p.y));
            (cursor, last)
        } else {
            (None, None)
        };
        // The low-level hook's `pt` is delivered in PHYSICAL pixels; the
        // park, GetCursorPos and the daemon's router are all LOGICAL. Convert
        // before differencing, or every delta carries the park's DPI offset
        // (the phantom drift that walked the peer cursor to an edge).
        // The conversion now banks sub-pixel remainders across events
        // (see HOOK_FRAC_BANK): the cursor is re-parked after every
        // event, so an independent per-event conversion truncated slow
        // motion to zero about half the time at 125% DPI — the "rigid,
        // must wiggle" feel. `logical` (per-event rounded point) is
        // still computed for the stale/diag checks below.
        let logical = physical_to_logical((point.x, point.y));
        let dpi = capture_dpi();
        let phys_park = logical_park_to_physical((park.x, park.y), dpi);
        let (banked_dx, banked_dy) = {
            let mut bank = HOOK_FRAC_BANK
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            banked_physical_delta(
                i64::from(point.x) - phys_park.0,
                i64::from(point.y) - phys_park.1,
                dpi,
                &mut bank,
            )
        };
        // A banked conversion can emit a delta on an axis the rounded
        // point would call zero (that's the point) — but the bogus-zone
        // and stale checks below still reason about the rounded point.
        let Some((dx, dy)) = (banked_dx != 0 || banked_dy != 0).then_some((banked_dx, banked_dy)) else {
            motion_diag(
                "hook",
                Some(logical),
                entry_cursor,
                (park.x, park.y),
                last_before,
                "zero",
                0,
                0,
            );
            return None;
        };
        // Stale pre-warp event (Deskflow's PRE_WARP/POST_WARP discard): a
        // queued message computed from the position before the park reads
        // closer to that old point than to the park. Forwarding it injected
        // hundreds of px of phantom motion right after every handoff, which
        // walked the virtual cursor to an edge and killed the drive.
        if PARKED_FROM_VALID.load(Ordering::Acquire) {
            let packed = PARKED_FROM.load(Ordering::Acquire);
            let from = POINT {
                x: packed as u32 as i32,
                y: (packed >> 32) as u32 as i32,
            };
            let to_from = i64::from(logical.0.saturating_sub(from.x).abs())
                + i64::from(logical.1.saturating_sub(from.y).abs());
            let to_park = i64::from(logical.0.saturating_sub(park.x).abs())
                + i64::from(logical.1.saturating_sub(park.y).abs());
            if to_from + 32 < to_park {
                motion_diag(
                    "hook",
                    Some(logical),
                    entry_cursor,
                    (park.x, park.y),
                    last_before,
                    "stale",
                    dx,
                    dy,
                );
                if BLOCK_LOCAL.load(Ordering::Acquire) {
                    unsafe {
                        let _ = SetCursorPos(park.x, park.y);
                    }
                }
                return None;
            }
        }
        // Deskflow bogus-zone: a stale pre-warp position reads as a jump of
        // about half the desktop and is dropped, never injected.
        let (width, height) = unsafe {
            (
                GetSystemMetrics(SM_CXVIRTUALSCREEN),
                GetSystemMetrics(SM_CYVIRTUALSCREEN),
            )
        };
        // Absolute devices can move the real cursor past the hook: glue it
        // home so the next message point stays park-relative. Skipped
        // once suppression released (see the parked sampler): a warp
        // generated by the homecoming itself must not be glued back to
        // the park centre before it is discarded as bogus below.
        if BLOCK_LOCAL.load(Ordering::Acquire) {
            unsafe {
                let _ = SetCursorPos(park.x, park.y);
            }
        }
        if let Ok(mut last) = LAST_POINT.get_or_init(|| Mutex::new(None)).lock() {
            *last = Some(park);
        }
        if is_bogus_delta(dx, dy, width, height) {
            motion_diag(
                "hook",
                Some(logical),
                entry_cursor,
                (park.x, park.y),
                last_before,
                "bogus",
                dx,
                dy,
            );
            return None;
        }
        // Own-echo filter (see MotionEcho): the peer's injection during a
        // dual drive must not be forwarded back to it.
        let now = std::time::Instant::now();
        let (dx, dy) = motion_echo().filter_raw(dx, dy, now);
        let decision = if dx != 0 || dy != 0 {
            "forward"
        } else {
            "echo"
        };
        motion_diag(
            "hook",
            Some(logical),
            entry_cursor,
            (park.x, park.y),
            last_before,
            decision,
            dx,
            dy,
        );
        (dx != 0 || dy != 0).then_some((dx, dy))
    }

    /// Consume the homecoming park hint (see LAST_PARK).
    pub(super) fn take_park_hint() -> Option<(i32, i32)> {
        if !LAST_PARK_VALID.swap(false, Ordering::AcqRel) {
            return None;
        }
        let packed = LAST_PARK.load(Ordering::Acquire);
        Some((packed as u32 as i32, (packed >> 32) as u32 as i32))
    }

    /// Slow-path glue tick: the hook fast path above only sees motion the
    /// low-level hook delivers — touchscreen jumps, peer-injected echo
    /// motion during a dual drive, and absolute devices move the OS
    /// cursor past it, stranding cursor AND pixel apart until the next
    /// swallowed tick (or forever, for pure-PTP scrollers). The capture
    /// loop calls this every iteration (~10Hz idle, event-driven when
    /// busy): any escape is pulled home within one tick, and the pixel
    /// is re-asserted at the park point with it. Crash-safe by
    /// construction (no global clip state — a dead process simply stops
    /// gluing). No-op unless a drive holds suppression.
    fn slow_glue_tick() {
        if !BLOCK_LOCAL.load(Ordering::Acquire) || !PARK_VALID.load(Ordering::Acquire) {
            return;
        }
        // Forward BEFORE pulling the cursor home. The displacement is the
        // only copy of that motion: warping first erased every escape the
        // hook fast path missed, and a live drive captured zero motion for
        // 92 seconds while this tick ran at capture-loop rate. The sampler
        // drains and warps under the shared lock, so when the hook already
        // consumed the movement this reads the park and forwards nothing.
        if let Some((dx, dy)) = sample_parked_motion("slow") {
            HOOK_MOVE.fetch_add(1, Ordering::Relaxed);
            send(InputEvent::MouseMove { dx, dy });
        }
        if let Some(park) = park_point() {
            repark_guard_pixel(park);
        }
    }

    /// Ask the hook thread to retry creating the guard pixel after a
    /// drive-start creation failure. The 1x1 window MUST belong to the
    /// message-pumping hook thread (its proc answers WM_SETCURSOR, and only
    /// the owning thread may destroy it), so the capture loop cannot create it
    /// directly — it posts a guard-only retry (NOT the suppression toggle:
    /// a retry queued just before a return-home release must never re-arm
    /// suppression after the drive ended). Throttled to one post per
    /// 500 ms while the pixel is missing.
    fn request_guard_pixel_retry() {
        static LAST_MS: AtomicU64 = AtomicU64::new(0);
        static T0: OnceLock<std::time::Instant> = OnceLock::new();
        let thread_id = HOOK_THREAD_ID.load(Ordering::Acquire);
        if thread_id == 0 {
            return;
        }
        let t0 = T0.get_or_init(std::time::Instant::now);
        let now_ms = t0.elapsed().as_millis() as u64;
        if now_ms.wrapping_sub(LAST_MS.load(Ordering::Relaxed)) < 500 {
            return;
        }
        LAST_MS.store(now_ms, Ordering::Relaxed);
        unsafe {
            let _ = PostThreadMessageW(thread_id, WM_THEKVM_GUARD_RETRY, WPARAM(0), LPARAM(0));
        }
    }

    /// HID Consumer page (0x0C) media keys: volume up/down/mute live
    /// here on keyboards and headsets that expose them as a Consumer
    /// collection instead of keyboard-collection extended keys. Those
    /// never traverse the low-level keyboard hook — the OS turns them
    /// into WM_APPCOMMAND for the foreground app — so without the sink
    /// below, pressing volume while driving only ever adjusts the LOCAL
    /// volume and nothing crosses the link.
    const CONSUMER_USAGE_PAGE: u16 = 0x0C;
    const CONSUMER_COLLECTION: u16 = 0x01;
    /// Consumer-page usages we forward (HID Usage Tables §15): mute,
    /// volume increment, volume decrement.
    const CONSUMER_MUTE: u16 = 0xE2;
    const CONSUMER_VOLUME_UP: u16 = 0xE9;
    const CONSUMER_VOLUME_DOWN: u16 = 0xEA;
    /// Consumer usages currently held (usage -> last press stamp): HID
    /// consumer reports carry the HELD set, not transitions, so press
    /// vs repeat vs release is derived by diffing consecutive reports
    /// from any consumer device.
    static CONSUMER_HELD: std::sync::OnceLock<
        Mutex<std::collections::HashMap<u16, std::time::Instant>>,
    > = std::sync::OnceLock::new();
    /// HID top-level collection page cache (raw handle -> (page,
    /// usage)): keeps the per-event page peek below to one map lookup
    /// after the first report from each device, instead of a preparsed
    /// query on every high-rate digitizer packet.
    type HidPageCache = std::sync::OnceLock<Mutex<Vec<(isize, (u16, u16))>>>;
    static HID_PAGE_CACHE: HidPageCache = std::sync::OnceLock::new();

    fn consumer_held() -> &'static Mutex<std::collections::HashMap<u16, std::time::Instant>> {
        CONSUMER_HELD.get_or_init(|| Mutex::new(std::collections::HashMap::new()))
    }

    fn hid_page_cache() -> &'static Mutex<Vec<(isize, (u16, u16))>> {
        HID_PAGE_CACHE.get_or_init(|| Mutex::new(Vec::new()))
    }

    /// Consumer usage -> wire HID keyboard usage (see the volume tables
    /// on both ends: the hook, evdev, and both injectors agree on
    /// 0x7f/0x80/0x81). Pure for tests.
    fn consumer_to_hid(usage: u16) -> Option<u16> {
        match usage {
            CONSUMER_MUTE => Some(0x7f),
            CONSUMER_VOLUME_UP => Some(0x80),
            CONSUMER_VOLUME_DOWN => Some(0x81),
            _ => None,
        }
    }

    fn create_raw_input_window(module: HINSTANCE) -> Result<HWND, String> {
        // A message-only window has no visible UI and can receive RIDEV_INPUTSINK
        // messages even while another application owns the foreground window.
        const CLASS_NAME: &[u16] = &[
            'T' as u16, 'h' as u16, 'e' as u16, 'K' as u16, 'v' as u16, 'm' as u16, 'R' as u16,
            'a' as u16, 'w' as u16, 'I' as u16, 'n' as u16, 'p' as u16, 'u' as u16, 't' as u16, 0,
        ];
        const WINDOW_NAME: &[u16] = &[0];

        let class = WNDCLASSW {
            lpfnWndProc: Some(raw_input_window_proc),
            hInstance: module,
            lpszClassName: PCWSTR(CLASS_NAME.as_ptr()),
            ..Default::default()
        };
        unsafe {
            // RegisterClassW returns zero if the class is already registered;
            // CreateWindowExW below is the authoritative success check. This
            // also permits capture to be recreated in the same process.
            let _ = RegisterClassW(&class);
            let window = CreateWindowExW(
                WINDOW_EX_STYLE(0),
                PCWSTR(CLASS_NAME.as_ptr()),
                PCWSTR(WINDOW_NAME.as_ptr()),
                WINDOW_STYLE(0),
                0,
                0,
                0,
                0,
                HWND_MESSAGE,
                HMENU::default(),
                module,
                None,
            )
            .map_err(|error| format!("CreateWindowExW for Raw Input failed: {error}"))?;
            let device = RAWINPUTDEVICE {
                usUsagePage: 0x01,
                usUsage: 0x02,
                dwFlags: RIDEV_INPUTSINK,
                hwndTarget: window,
            };
            if let Err(error) = RegisterRawInputDevices(
                std::slice::from_ref(&device),
                std::mem::size_of::<RAWINPUTDEVICE>() as u32,
            ) {
                let _ = DestroyWindow(window);
                return Err(format!("RegisterRawInputDevices failed: {error}"));
            }
            // Consumer-page media-key sink (see CONSUMER_USAGE_PAGE):
            // volume/mute keys that never reach the keyboard hook arrive
            // here as WM_INPUT even while another app owns the
            // foreground (INPUTSINK). Best-effort: absence just means
            // consumer keys stay local (today's behavior), never a
            // startup failure.
            let consumer = RAWINPUTDEVICE {
                usUsagePage: CONSUMER_USAGE_PAGE,
                usUsage: CONSUMER_COLLECTION,
                dwFlags: RIDEV_INPUTSINK,
                hwndTarget: window,
            };
            if let Err(error) = RegisterRawInputDevices(
                std::slice::from_ref(&consumer),
                std::mem::size_of::<RAWINPUTDEVICE>() as u32,
            ) {
                tracing::warn!(
                    %error,
                    "consumer media-key sink unavailable; volume keys stay local"
                );
            }
            // Precision-touchpad digitizer tap (best-effort, logged): the
            // third wheel source for gestures the mouse channel never sees.
            // A missing touchpad is normal (desktops); failure here must
            // never fail capture startup.
            ptp_subscribe(window);
            Ok(window)
        }
    }

    unsafe extern "system" fn raw_input_window_proc(
        hwnd: HWND,
        message: u32,
        wparam: WPARAM,
        lparam: LPARAM,
    ) -> LRESULT {
        if message == WM_INPUT {
            handle_raw_input(lparam);
        }
        DefWindowProcW(hwnd, message, wparam, lparam)
    }

    /// Top-level collection (usage page, usage) for one raw HID device
    /// handle, via RIDI_PREPARSEDDATA + HidP_GetCaps (see
    /// ptp_preparsed_via_ridi): cached per handle, so the dispatch in
    /// handle_raw_input costs one map lookup after the first report
    /// from each device instead of a descriptor query on every
    /// high-rate digitizer packet.
    fn hid_collection_page(handle: windows::Win32::Foundation::HANDLE) -> Option<(u16, u16)> {
        use windows::Win32::Devices::HumanInterfaceDevice as hid;
        let key = handle.0 as isize;
        if let Ok(cache) = hid_page_cache().lock() {
            if let Some(entry) = cache.iter().find(|(known, _)| *known == key) {
                return Some(entry.1);
            }
        }
        // The blob must outlive the preparsed pointer AND the caps call
        // below (see ptp_preparsed_via_ridi): keep it bound here.
        let (preparsed, _blob) = ptp_preparsed_via_ridi(key)?;
        let mut caps = hid::HIDP_CAPS::default();
        if unsafe { hid::HidP_GetCaps(preparsed, &mut caps) }.is_err() {
            return None;
        }
        let page = (caps.UsagePage, caps.Usage);
        if let Ok(mut cache) = hid_page_cache().lock() {
            if cache.len() >= 16 {
                cache.clear();
            }
            cache.push((key, page));
        }
        Some(page)
    }

    /// Fastest repeat a held consumer key re-emits while the device
    /// keeps reporting it held: hold-to-ramp volume without flooding
    /// the bounded priority queue (the daemon throttles repeats to
    /// 33ms anyway; this stays coarser).
    const CONSUMER_REPEAT_MS: u64 = 100;

    /// One consumer-collection HID report: diff the reported usage set
    /// against the held set and emit Key press/release events (see
    /// consumer_to_hid). Reports carry the HELD set, so a usage present
    /// in consecutive reports re-presses at CONSUMER_REPEAT_MS (hold
    /// ramps, like a held keyboard key), and a usage that vanishes
    /// releases. Momentary taps naturally produce press then release.
    fn handle_consumer_input(buffer: &[u8]) {
        use windows::Win32::Devices::HumanInterfaceDevice as hid;
        let header_size = std::mem::size_of::<RAWINPUTHEADER>();
        if buffer.len() < header_size + 8 {
            return;
        }
        let size_hid = u32::from_le_bytes([
            buffer[header_size],
            buffer[header_size + 1],
            buffer[header_size + 2],
            buffer[header_size + 3],
        ]) as usize;
        let count = u32::from_le_bytes([
            buffer[header_size + 4],
            buffer[header_size + 5],
            buffer[header_size + 6],
            buffer[header_size + 7],
        ]) as usize;
        if !(1..=1024).contains(&size_hid) || !(1..=64).contains(&count) {
            return;
        }
        let header = unsafe { std::ptr::read_unaligned(buffer.as_ptr() as *const RAWINPUTHEADER) };
        let (preparsed, _blob) = match ptp_preparsed_via_ridi(header.hDevice.0 as isize) {
            Some(pair) => pair,
            None => return,
        };
        let data_at = header_size + 8;
        // Union of all usages pressed across every report in this
        // packet (multi-report packets are one timestamp).
        let mut pressed_now = std::collections::BTreeSet::new();
        for index in 0..count {
            let at = data_at + index * size_hid;
            if at + size_hid > buffer.len() {
                continue;
            }
            let mut report = buffer[at..at + size_hid].to_vec();
            let mut usages = [0u16; 16];
            let mut usage_len = usages.len() as u32;
            if unsafe {
                hid::HidP_GetUsages(
                    hid::HidP_Input,
                    CONSUMER_USAGE_PAGE,
                    0,
                    usages.as_mut_ptr(),
                    &mut usage_len,
                    preparsed,
                    &mut report,
                )
            }
            .is_err()
            {
                continue;
            }
            pressed_now.extend(usages.iter().take(usage_len as usize).copied());
        }
        let now = std::time::Instant::now();
        let mut held = consumer_held()
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        // Releases first (usages gone from every report), then presses
        // (new or due a repeat): a tap that fits inside one packet
        // still emits press before release because it is present here.
        held.retain(|usage, _| {
            if pressed_now.contains(usage) {
                return true;
            }
            if let Some(wire) = consumer_to_hid(*usage) {
                HOOK_KEY.fetch_add(1, Ordering::Relaxed);
                send(InputEvent::Key(KeyEvent {
                    usage: wire,
                    pressed: false,
                    repeat: false,
                }));
            }
            false
        });
        for usage in pressed_now {
            let Some(wire) = consumer_to_hid(usage) else {
                continue;
            };
            match held.get(&usage) {
                Some(last)
                    if now.duration_since(*last).as_millis() < u128::from(CONSUMER_REPEAT_MS) =>
                {
                    continue;
                }
                _ => {}
            }
            held.insert(usage, now);
            HOOK_KEY.fetch_add(1, Ordering::Relaxed);
            send(InputEvent::Key(KeyEvent {
                usage: wire,
                pressed: true,
                // The daemon tags presses-while-held as repeats (see
                // record): held volume ramps remotely like locally.
                repeat: false,
            }));
        }
    }

    unsafe fn handle_raw_input(lparam: LPARAM) {
        let raw_input = HRAWINPUT(lparam.0 as *mut std::ffi::c_void);
        let header_size = std::mem::size_of::<RAWINPUTHEADER>() as u32;
        let mut size = 0u32;
        let result = GetRawInputData(raw_input, RID_INPUT, None, &mut size, header_size);
        const MAX_RAW_INPUT_BYTES: usize = 64 * 1024;
        if result == u32::MAX || size == 0 || size as usize > MAX_RAW_INPUT_BYTES {
            return;
        }

        let mut stack_buf = [0u8; 256];
        let mut heap_buf: Vec<u8>;
        let buffer: &mut [u8] = if (size as usize) <= stack_buf.len() {
            &mut stack_buf[..size as usize]
        } else {
            heap_buf = vec![0u8; size as usize];
            &mut heap_buf
        };
        let result = GetRawInputData(
            raw_input,
            RID_INPUT,
            Some(buffer.as_mut_ptr() as *mut std::ffi::c_void),
            &mut size,
            header_size,
        );
        if result == u32::MAX || result as usize > buffer.len() {
            return;
        }
        // HID reports (not mouse): precision-touchpad digitizer reports
        // route to the PTP scroll channel, consumer-page media reports
        // to the volume/mute channel, before the mouse decoders (which
        // reject non-mouse types anyway).
        if buffer.len() >= std::mem::size_of::<RAWINPUTHEADER>() {
            let header = std::ptr::read_unaligned(buffer.as_ptr() as *const RAWINPUTHEADER);
            if header.dwType == RIM_TYPEHID.0 {
                if hid_collection_page(header.hDevice).is_some_and(|(page, usage)| {
                    page == CONSUMER_USAGE_PAGE && usage == CONSUMER_COLLECTION
                }) {
                    handle_consumer_input(&buffer[..result as usize]);
                    return;
                }
                handle_ptp_input(&buffer[..result as usize]);
                return;
            }
        }
        if let Some((dx, dy)) = decode_raw_mouse_motion(&buffer[..result as usize]) {
            if BLOCK_LOCAL.load(Ordering::Acquire) && PARK_VALID.load(Ordering::Acquire) {
                // Driving: forward the OS-accelerated offset from the park
                // (see sample_parked_motion), exactly like the hook arm.
                // The raw device delta is pre-acceleration and in device
                // units - forwarding it is what made the peer cursor move at
                // the wrong speed. Under the shared sample lock this arm and
                // the hook arm forward each displacement exactly once.
                if let Some((dx, dy)) = sample_parked_motion("raw") {
                    RAW_MOVE.fetch_add(1, Ordering::Relaxed);
                    send(InputEvent::MouseMove { dx, dy });
                }
            } else {
                // Own-echo filter (see MotionEcho): injected deltas arrive
                // here untagged and must die, or every drive re-drives its
                // peer within a second. Genuine take-back motion passes.
                let now = std::time::Instant::now();
                let (dx, dy) = motion_echo().filter_raw(dx, dy, now);
                if dx != 0 || dy != 0 {
                    RAW_MOVE.fetch_add(1, Ordering::Relaxed);
                    send(InputEvent::MouseMove { dx, dy });
                }
            }
        }
        // HID wheel channel (the trackpad fix): precision touchpads report
        // two-finger scroll in the raw HID report (RI_MOUSE_WHEEL), and some
        // drivers never synthesize a hook-visible WM_MOUSEWHEEL for it — the
        // hook then records zero scroll while Windows apps scroll, exactly
        // the reported symptom. Read the raw wheel bits too; the dedup
        // below keeps dual-delivery hardware to a single event.
        let (wheel_x, wheel_y) = decode_raw_mouse_wheel(&buffer[..result as usize]);
        if wheel_x != 0 || wheel_y != 0 {
            let now = std::time::Instant::now();
            let (x, y) = wheel_dedup().filter_raw(wheel_x, wheel_y, now);
            if x != 0 || y != 0 {
                RAW_WHEEL.fetch_add(1, Ordering::Relaxed);
                send(InputEvent::SmoothWheel { x, y });
                // The hook never saw this scroll, so no hook tick reparked
                // the guard pixel: keep it under the live cursor or the OS
                // delivers the same gesture locally too (dual scroll).
                repark_guard_pixel_at_cursor();
            }
        }
    }

    fn decode_raw_mouse_motion(data: &[u8]) -> Option<(i32, i32)> {
        let header_size = std::mem::size_of::<RAWINPUTHEADER>();
        let mouse_size = std::mem::size_of::<RAWMOUSE>();
        if data.len() < header_size + mouse_size {
            return None;
        }
        // GetRawInputData writes a native RAWINPUT layout. The Vec<u8> used as
        // its buffer is only byte-aligned, so read_unaligned avoids imposing a
        // stronger alignment requirement on the OS-provided bytes.
        let header = unsafe { std::ptr::read_unaligned(data.as_ptr() as *const RAWINPUTHEADER) };
        if header.dwType != RIM_TYPEMOUSE.0 {
            return None;
        }
        // NOTE (0.8.1): a NULL device handle does NOT mean synthesized
        // input. Live-traced on real hardware: every raw motion packet from
        // a built-in precision trackpad arrives handle-less, so skipping
        // them drops 100% of motion and kills all crossing. Accept all raw
        // motion exactly like 0.7 did. Echo protection for our own SendInput
        // stays on the hook path (magic echo tag) and on Mint's X11 backend
        // (injector device-name filter); raw motion has no tag channel, and
        // the simultaneous-both-drive loop it could feed is far rarer than
        // a trackpad that must work.
        static ACCEPTED: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
        let accepted = ACCEPTED.fetch_add(1, std::sync::atomic::Ordering::Relaxed) + 1;
        if accepted % 500 == 1 {
            tracing::debug!(accepted, "raw motion accepted from physical devices");
        }
        let mouse =
            unsafe { std::ptr::read_unaligned(data.as_ptr().add(header_size) as *const RAWMOUSE) };
        if mouse.usFlags.0 & MOUSE_MOVE_ABSOLUTE.0 != 0 {
            return None;
        }
        (mouse.lLastX != 0 || mouse.lLastY != 0).then_some((mouse.lLastX, mouse.lLastY))
    }

    /// Wheel bits of one raw mouse report, in WHEEL_DELTA 120ths
    /// `(x, y)`. Zero when the report carries no wheel data. Absolute
    /// motion mode does not affect the wheel channel.
    fn decode_raw_mouse_wheel(data: &[u8]) -> (i32, i32) {
        use windows::Win32::UI::WindowsAndMessaging::{RI_MOUSE_HWHEEL, RI_MOUSE_WHEEL};

        let header_size = std::mem::size_of::<RAWINPUTHEADER>();
        let mouse_size = std::mem::size_of::<RAWMOUSE>();
        if data.len() < header_size + mouse_size {
            return (0, 0);
        }
        let header = unsafe { std::ptr::read_unaligned(data.as_ptr() as *const RAWINPUTHEADER) };
        if header.dwType != RIM_TYPEMOUSE.0 {
            return (0, 0);
        }
        let mouse =
            unsafe { std::ptr::read_unaligned(data.as_ptr().add(header_size) as *const RAWMOUSE) };
        // Same unaligned discipline as the motion decoder above.
        let (button_flags, button_data) = unsafe {
            (
                mouse.Anonymous.Anonymous.usButtonFlags,
                mouse.Anonymous.Anonymous.usButtonData,
            )
        };
        let delta = button_data as i16 as i32;
        let flags = u32::from(button_flags);
        // One delta word serves both flags; a driver setting both would
        // otherwise phantom-scroll diagonally. Vertical wins the anomaly.
        let mut x = 0;
        let mut y = 0;
        if flags & RI_MOUSE_WHEEL != 0 {
            y = delta;
        } else if flags & RI_MOUSE_HWHEEL != 0 {
            x = delta;
        }
        (x, y)
    }

    /// One hook thread owns every wheel receipt, so a plain mutex is
    /// plenty: it serializes the hook proc and the raw window proc.
    fn wheel_dedup() -> std::sync::MutexGuard<'static, WheelDedup> {
        use std::sync::Mutex;

        static DEDUP: Mutex<WheelDedup> = Mutex::new(WheelDedup::new());
        DEDUP
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    /// Same single-thread ownership for the motion echo oracle below.
    fn motion_echo() -> std::sync::MutexGuard<'static, MotionEcho> {
        use std::sync::Mutex;

        static ECHO: Mutex<MotionEcho> = Mutex::new(MotionEcho::new());
        ECHO.lock().unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    /// Own-echo window for motion (see MotionEcho): the raw channel
    /// trails the tagged hook receipt by milliseconds, never more.
    const MOTION_ECHO_WINDOW_MS: u128 = 40;

    /// Cross-channel motion echo oracle. The raw mouse channel carries
    /// no tag, so every SendInput-injected delta we drive into this
    /// machine while being driven ALSO arrives as a raw report — and
    /// forwarding it re-drives the peer, which yields to the phantom
    /// takeover ~1s into every drive (the Mint-cannot-cross loop:
    /// diverted/growth seconds after each handoff, both sides flapping
    /// until a grab collides). The hook always observes our own echo
    /// tagged first: notes here name it, and the raw arm drops what
    /// they explain. Per-axis sign + magnitude matching (not bare
    /// time): a deliberate local take-back swipe is larger than the
    /// injected dribble it interrupts, so it always passes while the
    /// echo dies. Pure apart from the clock the caller passes in, so
    /// the windows are unit-tested like WheelDedup.
    #[derive(Debug, Default)]
    struct MotionEcho {
        /// Recent own-echo notes (observed-at, dx, dy), oldest first.
        /// Bounded and expiring: notes older than the window never
        /// match, so a stale note can never eat later genuine motion.
        notes: std::collections::VecDeque<(std::time::Instant, i32, i32)>,
    }

    impl MotionEcho {
        const fn new() -> Self {
            Self {
                notes: std::collections::VecDeque::new(),
            }
        }

        /// Record one tagged hook motion receipt: our own injector's
        /// echo, observed pre-forwarding with its post-ballistics
        /// displacement. Never forwards anything itself.
        fn note_own(&mut self, dx: i32, dy: i32, now: std::time::Instant) {
            self.notes.push_back((now, dx, dy));
            while self.notes.len() > 32 {
                self.notes.pop_front();
            }
        }

        /// Filter one raw motion report: zero per axis the component
        /// explained by a recent own echo — same sign, and no larger
        /// than twice the noted displacement plus a 4px slack (the
        /// hook observes post-ballistics cursor displacement while the
        /// raw report carries the exact injected delta, so exact
        /// equality can never be required). Genuine take-back motion
        /// (uncorrelated in time, or deliberately larger than the
        /// dribble) passes through untouched.
        fn filter_raw(&mut self, dx: i32, dy: i32, now: std::time::Instant) -> (i32, i32) {
            while let Some((at, _, _)) = self.notes.front() {
                if now.duration_since(*at).as_millis() > MOTION_ECHO_WINDOW_MS {
                    self.notes.pop_front();
                } else {
                    break;
                }
            }
            let mut dx = dx;
            let mut dy = dy;
            for (_, note_dx, note_dy) in self.notes.iter() {
                if dx != 0
                    && *note_dx != 0
                    && dx.signum() == note_dx.signum()
                    && dx.unsigned_abs()
                        <= note_dx.unsigned_abs().saturating_mul(2).saturating_add(4)
                {
                    dx = 0;
                }
                if dy != 0
                    && *note_dy != 0
                    && dy.signum() == note_dy.signum()
                    && dy.unsigned_abs()
                        <= note_dy.unsigned_abs().saturating_mul(2).saturating_add(4)
                {
                    dy = 0;
                }
                if dx == 0 && dy == 0 {
                    break;
                }
            }
            (dx, dy)
        }
    }

    /// Our own SendInput echo stays suppressible for this long after the
    /// tagged hook receipt (the raw channel carries no tag of its own).
    const WHEEL_ECHO_WINDOW_MS: u128 = 30;
    /// Same physical tick seen on both channels lands inside this window.
    const WHEEL_DEDUP_WINDOW_MS: u128 = 20;

    /// Cross-source wheel dedup + own-echo oracle. Pure apart from the
    /// clock the caller passes in, so the windows are unit-tested.
    ///
    /// SUBTRACTIVE and magnitude-aware: the old signum-only version
    /// dropped ANY same-sign tick inside the 20ms window, and at
    /// trackpad report rates (~8-10ms) every other genuine tick landed
    /// in its predecessor's window and died — speed-dependent dead
    /// spots. Now each channel records its unmatched MAGNITUDE (travel
    /// it forwarded that no counterpart has matched yet); a counterpart
    /// tick consumes up to that magnitude and forwards only the
    /// residual. One physical tick reported twice counts once; two
    /// real ticks 8ms apart both count in full. Own SendInput echoes
    /// are magnitude buckets on the raw channel, consumed the same way.
    #[derive(Debug, Default)]
    struct WheelDedup {
        hook_unmatched: Option<(std::time::Instant, i32, i32)>,
        raw_unmatched: Option<(std::time::Instant, i32, i32)>,
        own_echoes: std::collections::VecDeque<(std::time::Instant, i32, i32)>,
    }

    impl WheelDedup {
        const fn new() -> Self {
            Self {
                hook_unmatched: None,
                raw_unmatched: None,
                own_echoes: std::collections::VecDeque::new(),
            }
        }

        fn subtract(delta: i32, matched: i32) -> (i32, i32) {
            if delta == 0 || matched == 0 || delta.signum() != matched.signum() {
                return (delta, matched);
            }
            let consumed = delta.abs().min(matched.abs());
            (
                delta - delta.signum() * consumed,
                matched - matched.signum() * consumed,
            )
        }

        fn fresh(slot: &Option<(std::time::Instant, i32, i32)>, now: std::time::Instant) -> bool {
            slot.is_some_and(|(at, _, _)| {
                now.duration_since(at).as_millis() <= WHEEL_DEDUP_WINDOW_MS
            })
        }

        /// Record a hook wheel receipt; tagged ones are our own echo and
        /// only arm the echo buckets, never the dedup window.
        fn note_hook(&mut self, x: i32, y: i32, own: bool, now: std::time::Instant) {
            if own {
                self.own_echoes.retain(|(at, _, _)| {
                    now.duration_since(*at).as_millis() <= WHEEL_ECHO_WINDOW_MS
                });
                self.own_echoes.push_back((now, x, y));
                while self.own_echoes.len() > 64 {
                    self.own_echoes.pop_front();
                }
                return;
            }
            self.hook_unmatched = Some((now, x, y));
        }

        /// Filter a hook tick against unmatched raw travel (same gesture,
        /// raw arrived first). Returns the surviving residual axes.
        fn filter_hook(&mut self, x: i32, y: i32, now: std::time::Instant) -> (i32, i32) {
            let (mut rx, mut ry) = (x, y);
            if Self::fresh(&self.raw_unmatched, now) {
                let (at, mx, my) = self.raw_unmatched.expect("fresh implies present");
                let (nx, lx) = Self::subtract(rx, mx);
                let (ny, ly) = Self::subtract(ry, my);
                rx = nx;
                ry = ny;
                self.raw_unmatched = if lx != 0 || ly != 0 {
                    Some((at, lx, ly))
                } else {
                    None
                };
            }
            self.hook_unmatched = if rx != 0 || ry != 0 {
                Some((now, rx, ry))
            } else {
                None
            };
            (rx, ry)
        }

        /// Filter a raw/PTP tick: consume own-echo buckets, then the
        /// hook's unmatched travel. Returns the surviving residual.
        fn filter_raw(&mut self, x: i32, y: i32, now: std::time::Instant) -> (i32, i32) {
            let (mut rx, mut ry) = (x, y);
            self.own_echoes
                .retain(|(at, _, _)| now.duration_since(*at).as_millis() <= WHEEL_ECHO_WINDOW_MS);
            let mut i = 0;
            while i < self.own_echoes.len() {
                let (at, mx, my) = self.own_echoes[i];
                let (nx, lx) = Self::subtract(rx, mx);
                let (ny, ly) = Self::subtract(ry, my);
                rx = nx;
                ry = ny;
                if lx == 0 && ly == 0 {
                    self.own_echoes.remove(i);
                } else {
                    self.own_echoes[i] = (at, lx, ly);
                    i += 1;
                }
                if rx == 0 && ry == 0 {
                    break;
                }
            }
            if Self::fresh(&self.hook_unmatched, now) {
                let (at, mx, my) = self.hook_unmatched.expect("fresh implies present");
                let (nx, lx) = Self::subtract(rx, mx);
                let (ny, ly) = Self::subtract(ry, my);
                rx = nx;
                ry = ny;
                self.hook_unmatched = if lx != 0 || ly != 0 {
                    Some((at, lx, ly))
                } else {
                    None
                };
            }
            self.raw_unmatched = if rx != 0 || ry != 0 {
                Some((now, rx, ry))
            } else {
                None
            };
            (rx, ry)
        }
    }

    /// Precision-touchpad (PTP) scroll channel. Microsoft precision
    /// touchpads report two-finger scroll ONLY through the HID digitizer
    /// collection (usage page 0x0D, usage 0x05): the low-level mouse hook
    /// never fires and the mouse-usage RawInput channel carries no wheel
    /// bits, so both legacy taps read zero while local apps scroll (the
    /// OS synthesizes scroll straight into the target window). This
    /// channel subscribes to the digitizer collection and derives
    /// two-finger pan into SmoothWheel on the shared dedup path, so a
    /// gesture the driver ALSO reports as mouse wheel is still sent once.
    /// Everything here runs on the hook thread (raw window proc) and is
    /// best-effort: any failure degrades to the two legacy channels,
    /// never fatal to capture startup.
    const PTP_USAGE_PAGE: u16 = 0x0D;
    const PTP_USAGE_TOUCHPAD: u16 = 0x05;
    /// Digitizer-page contact usages (HID usage tables).
    const PTP_USAGE_TIP: u16 = 0x42;
    /// Digitizer-page finger-collection usage (MS PTP spec: every
    /// contact lives in a child collection with this usage).
    const PTP_USAGE_FINGER: u16 = 0x22;
    /// Generic-desktop axis usages.
    const PTP_USAGE_X: u16 = 0x30;
    const PTP_USAGE_Y: u16 = 0x31;
    const PTP_GENERIC_PAGE: u16 = 0x01;
    /// Full-span swipe earns this many detents: smooth enough to feel
    /// analog through the 120ths accumulator, coarse enough that sensor
    /// noise never emits. Pinch shares this scale (see ptp_subscribe): 16
    /// full-span detents (~3x calmer than the old 48) so a slight
    /// two-finger slide is a slight zoom, not a full-page leap.
    const PTP_DETENTS_PER_SPAN: i64 = 16;

    struct PtpDevice {
        /// Raw device handle as isize (HWND-style rendezvous precedent:
        /// handles cross threads here only as integers).
        handle: isize,
        /// HidD preparsed data: hook-thread-only, freed on unsubscribe.
        preparsed: windows::Win32::Devices::HumanInterfaceDevice::PHIDP_PREPARSED_DATA,
        /// RIDI-sourced preparsed blob: owns the bytes `preparsed` points
        /// into. Some exactly when the descriptor came from
        /// RIDI_PREPARSEDDATA (no device open): that memory must NOT go
        /// through HidD_FreePreparsedData, which only releases
        /// HidD_GetPreparsedData allocations.
        preparsed_blob: Option<Vec<u8>>,
        report_len: usize,
        /// Link-collection ids of the per-finger digitizer collections.
        fingers: Vec<u16>,
        units_per_detent_x: i64,
        units_per_detent_y: i64,
        /// Negate both scroll axes to match the user's local touchpad
        /// feel (see ptp_scroll_direction): the HID reports carry raw
        /// contact motion, while the felt direction depends on the
        /// Windows ScrollDirection setting.
        scroll_invert: bool,
    }

    fn ptp_device_slot() -> std::sync::MutexGuard<'static, Option<PtpDevice>> {
        static PTP_DEVICE: Mutex<Option<PtpDevice>> = Mutex::new(None);
        PTP_DEVICE
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    fn ptp_pan_slot() -> std::sync::MutexGuard<'static, PtpPan> {
        static PAN: Mutex<PtpPan> = Mutex::new(PtpPan::new());
        PAN.lock().unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    fn ptp_pan_bank_slot() -> std::sync::MutexGuard<'static, (i32, i32)> {
        static BANK: Mutex<(i32, i32)> = Mutex::new((0, 0));
        BANK.lock().unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    fn ptp_pinch_slot() -> std::sync::MutexGuard<'static, PtpPinch> {
        static PINCH: Mutex<PtpPinch> = Mutex::new(PtpPinch::new());
        PINCH
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    /// Tip-switch state for one finger collection. The MS PTP spec
    /// exposes Tip (0x42) as a digitizer-page BUTTON, so HidP_GetUsages
    /// is the correct probe: HidP_GetUsageValue only answers value
    /// caps and fails on buttons, which parsed as "no contacts" on
    /// every report and silently held ptp_scroll at zero while the
    /// channel was armed and buffers arrived. A value-style fallback
    /// covers descriptors that expose tip as a value instead.
    fn ptp_tip_down(
        preparsed: windows::Win32::Devices::HumanInterfaceDevice::PHIDP_PREPARSED_DATA,
        collection: u16,
        report: &mut [u8],
    ) -> bool {
        use windows::Win32::Devices::HumanInterfaceDevice as hid;
        let mut usages = [0u16; 16];
        let mut usage_len = usages.len() as u32;
        if unsafe {
            hid::HidP_GetUsages(
                hid::HidP_Input,
                PTP_USAGE_PAGE,
                collection,
                usages.as_mut_ptr(),
                &mut usage_len,
                preparsed,
                report,
            )
        }
        .is_ok()
            && usages
                .iter()
                .take(usage_len as usize)
                .any(|usage| *usage == PTP_USAGE_TIP)
        {
            return true;
        }
        let mut tip = 0u32;
        unsafe {
            hid::HidP_GetUsageValue(
                hid::HidP_Input,
                PTP_USAGE_PAGE,
                collection,
                PTP_USAGE_TIP,
                &mut tip,
                preparsed,
                report,
            )
        }
        .is_ok()
            && tip != 0
    }

    /// Two-finger pan → scroll accumulator. Pure apart from construction
    /// and the wall clock (used ONLY to segment gestures on idle: unit
    /// tests never idle, so they stay deterministic).
    #[derive(Debug)]
    struct PtpPan {
        prev: Option<(i64, i64)>,
        acc_x: i64,
        acc_y: i64,
        units_per_detent_x: i64,
        units_per_detent_y: i64,
        /// Dominant-axis lock (see feed): once a gesture proves
        /// horizontal, vertical cross-talk emits nothing until the
        /// gesture ends (lift) or pauses (idle) — and vice versa.
        lock: Option<PanAxis>,
        /// |Sensor| motion banked since the gesture (or lock) started:
        /// the lock verdict reads these, never a single frame.
        gest_x: i64,
        gest_y: i64,
        last_feed: Option<std::time::Instant>,
    }

    /// Scroll axis owned by a locked pan gesture.
    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    enum PanAxis {
        X,
        Y,
    }

    impl PtpPan {
        const fn new() -> Self {
            Self {
                prev: None,
                acc_x: 0,
                acc_y: 0,
                units_per_detent_x: 64,
                units_per_detent_y: 64,
                lock: None,
                gest_x: 0,
                gest_y: 0,
                last_feed: None,
            }
        }

        /// Feed one report's down-contact positions (logical sensor
        /// units). Returns scroll in WHEEL_DELTA 120ths. Only a steady
        /// two-contact pan scrolls; contact-count changes reset the
        /// anchor and the remainder so lifts never jump.
        ///
        /// Axis lock (the native feel): real two-finger gestures wobble
        /// — a horizontal pan carries vertical jitter that, forwarded
        /// raw, scrolls the peer diagonally (horizontal "leads to"
        /// vertical). Once one axis proves dominance (LOCK_MIN units at
        /// a 2:1 ratio) the gesture locks to it and the other axis emits
        /// nothing (its remainder is dropped, never banked: no backlog
        /// jump on unlock). Genuine diagonals (no dominance) pass both
        /// axes through untouched. The lock holds to gesture end; a
        /// 300ms pause starts a fresh verdict so a later direction
        /// change re-locks instead of staying stuck.
        fn feed(&mut self, contacts: &[(i32, i32)]) -> (i32, i32) {
            if contacts.len() != 2 {
                self.prev = None;
                self.acc_x = 0;
                self.acc_y = 0;
                self.lock = None;
                self.gest_x = 0;
                self.gest_y = 0;
                self.last_feed = None;
                return (0, 0);
            }
            let avg = (
                (i64::from(contacts[0].0) + i64::from(contacts[1].0)) / 2,
                (i64::from(contacts[0].1) + i64::from(contacts[1].1)) / 2,
            );
            let Some(prev) = self.prev else {
                self.prev = Some(avg);
                return (0, 0);
            };
            self.prev = Some(avg);
            // Gesture segmentation on idle: a pause ends the phase, so a
            // resumed scroll re-proves its axis instead of inheriting a
            // stale lock. Position carries over (silence is no motion),
            // only the verdict resets.
            let now = std::time::Instant::now();
            if self
                .last_feed
                .is_some_and(|last| now.duration_since(last).as_millis() > 300)
            {
                self.lock = None;
                self.gest_x = 0;
                self.gest_y = 0;
            }
            self.last_feed = Some(now);
            // Fingers up (sensor y falls) scrolls up (+120ths);
            // fingers right scrolls right (+120ths).
            let dx = avg.0 - prev.0;
            let dy = prev.1 - avg.1;
            self.acc_x += dx;
            self.acc_y += dy;
            self.gest_x = self.gest_x.saturating_add(dx.abs());
            self.gest_y = self.gest_y.saturating_add(dy.abs());
            // Lock verdict: enough intent at a clear ratio owns the
            // gesture from here on. Horizontal locks FIRST (half the
            // vertical floor): trackpad pans are short and wobbly, so a
            // symmetric verdict lets vertical wobble starve the pan.
            // A pure vertical gesture can never trip the X arm, and true
            // diagonals still never lock.
            const LOCK_MIN_X_UNITS: i64 = 60;
            const LOCK_MIN_Y_UNITS: i64 = 120;
            const LOCK_RATIO: i64 = 2;
            if self.lock.is_none() {
                if self.gest_x >= LOCK_MIN_X_UNITS
                    && self.gest_x >= self.gest_y.saturating_mul(LOCK_RATIO)
                {
                    self.lock = Some(PanAxis::X);
                } else if self.gest_y >= LOCK_MIN_Y_UNITS
                    && self.gest_y >= self.gest_x.saturating_mul(LOCK_RATIO)
                {
                    self.lock = Some(PanAxis::Y);
                }
            }
            // Smooth 120ths, not detent-quantized: one sensor unit earns
            // 120/units 120ths, so slow sub-detent motion still emits small
            // smooth steps instead of waiting for a whole detent (the steppy
            // shape). Truncation toward zero keeps both directions symmetric;
            // the sensor remainder is preserved for the next report.
            // A locked-out axis emits nothing and banks nothing: finger
            // wobble is discarded, so it can never surface later as a
            // jump in the "wrong" direction.
            let units_x = self.units_per_detent_x.max(1);
            let units_y = self.units_per_detent_y.max(1);
            // Both axes are ALWAYS forwarded. A dominant-axis verdict may
            // still mark the gesture "owned" for pinch arbitration, but it
            // must never zero the other axis: a horizontal pan with normal
            // vertical finger wobble lost its entire x component here,
            // which is why Windows->Mint horizontal scroll died while
            // Mint->Windows worked. The Linux evdev path already does this.
            let out_x = (self.acc_x.saturating_mul(120) / units_x).clamp(-120_000, 120_000);
            let out_y = (self.acc_y.saturating_mul(120) / units_y).clamp(-120_000, 120_000);
            self.acc_x -= out_x.saturating_mul(units_x) / 120;
            self.acc_y -= out_y.saturating_mul(units_y) / 120;
            (out_x as i32, out_y as i32)
        }

        /// Whether this gesture has proven a pan axis. A proven scroll
        /// owns the gesture: pinch must not steal it mid-gesture.
        fn locked(&self) -> bool {
            // Axis lock is the ray verdict; mid-travel ownership is the
            // catch-all. A pinch barely translates its midpoint while a
            // scroll translates it continuously, so once the fingers have
            // collectively moved 200 sensor units (on either axis) this
            // is a scroll by construction: pinch holds it, pan wins.
            // This is what makes a wobbly horizontal pan (ratio never
            // proving either axis, spread drifting) still own the
            // gesture. A one-finger-anchored pinch travels ~96 midpoint
            // over the 192 engage gate, so it is never vetoed.
            self.lock.is_some() || self.gest_x.saturating_add(self.gest_y) >= 200
        }
    }

    /// Spread changes past this many sensor units own the gesture: below
    /// it two fingers are scrolling (pan keeps them), above it they are
    /// pinching (zoom takes over, pan stays silent for the gesture).
    /// Raised 48 -> 96 -> 128 -> 192: finger wobble during a real scroll
    /// (horizontal pans wobble most) moves the spread more than the old
    /// gates assumed, so a steady scroll owned a pinch, muted pan, and
    /// zoomed the peer instead of scrolling it — the "horizontal works a
    /// few times then stops" shape. The rate-based dominance check in
    /// PtpPinch::feed is the real scroll/pinch discriminator; this gate
    /// is only the second net.
    const PINCH_ENGAGE_UNITS: i64 = 192;
    /// Sustained scroll-dominated frames while engaged hand the gesture
    /// back to pan (the fingers went back to scrolling mid-pinch).
    /// Five, not eight: a mis-engaged pinch must release a wobbly
    /// horizontal scroll mid-gesture instead of holding pan hostage
    /// until the fingers lift.
    const TAKEOVER_FRAMES: u32 = 2;

    /// Two-finger pinch → zoom accumulator. Pure apart from construction,
    /// so the gesture math is unit-tested without HID hardware. Fed the
    /// same per-report contacts as PtpPan: spread (manhattan finger
    /// distance — translation/rotation invariant, only spreading moves
    /// it) past the engage gate emits zoom in WHEEL_DELTA 120ths with
    /// the pan accumulator's remainder discipline. Positive = fingers
    /// spreading = zoom in (matches SmoothWheel's away-positive, so the
    /// daemon renders it as Ctrl+wheel-up).
    ///
    /// Scroll/pinch arbitration is RATE-based (EMA of per-frame spread
    /// and midpoint motion), never a per-frame noise floor: slow
    /// two-finger scrolling keeps the midpoint moving by only 1–3
    /// sensor units per report, below any absolute floor, while the
    /// fingers slowly drift apart. That drift used to accumulate to the
    /// engage gate and turn ordinary scrolling into zoom (live: bursts
    /// of 30–300ms pinch engages during a drive, pan muted, the peer
    /// zooming instead of scrolling). Dominance over the recent window
    /// holds at every speed: scrolling is common-mode (midpoint rate ≥
    /// spread rate), pinching is spread-dominant (midpoint near-still).
    /// An established pan axis lock also owns the gesture: a scroll
    /// that already proved itself can never be stolen mid-gesture.
    #[derive(Debug)]
    struct PtpPinch {
        anchor: Option<i64>,
        prev: Option<i64>,
        prev_mid: Option<(i64, i64)>,
        acc: i64,
        units_per_detent: i64,
        engaged: bool,
        scroll_streak: u32,
        /// Consecutive spread-dominant reports. The engage gate needs
        /// both the excursion and a sustained verdict: wobble flips
        /// dominance per-frame, a real pinch holds it.
        dominant_streak: u32,
        /// Recent-window motion rates (sensor units per report).
        spread_ema: f64,
        mid_ema: f64,
    }

    impl PtpPinch {
        const fn new() -> Self {
            Self {
                anchor: None,
                prev: None,
                prev_mid: None,
                acc: 0,
                // Matches the live axis scale (LogicalMax/16), then calmed
                // further: zoom must move deliberately, never jump. Small
                // spreads step small; only a real spreading gesture earns
                // large zoom.
                units_per_detent: 400,
                engaged: false,
                scroll_streak: 0,
                dominant_streak: 0,
                spread_ema: 0.0,
                mid_ema: 0.0,
            }
        }

        /// Feed one report's down-contact positions. Returns zoom in
        /// 120ths plus whether a gesture just ended (fingers lifted,
        /// count changed, or scrolling took over mid-gesture after
        /// engaging — the daemon's Ctrl-release signal). Only an engaged
        /// pinch scrolls; contact-count changes reset anchor and
        /// remainder so lifts never jump. `pan_owned` is the pan
        /// accumulator's axis-lock verdict for this gesture: a proven
        /// scroll keeps the gesture, so late spread drift cannot zoom.
        fn feed(&mut self, contacts: &[(i32, i32)], pan_owned: bool) -> (i32, bool) {
            if contacts.len() != 2 {
                let ended = self.engaged;
                self.anchor = None;
                self.prev = None;
                self.prev_mid = None;
                self.acc = 0;
                self.engaged = false;
                self.scroll_streak = 0;
                self.dominant_streak = 0;
                self.spread_ema = 0.0;
                self.mid_ema = 0.0;
                return (0, ended);
            }
            let spread = (i64::from(contacts[0].0) - i64::from(contacts[1].0)).abs()
                + (i64::from(contacts[0].1) - i64::from(contacts[1].1)).abs();
            let mid = (
                (i64::from(contacts[0].0) + i64::from(contacts[1].0)) / 2,
                (i64::from(contacts[0].1) + i64::from(contacts[1].1)) / 2,
            );
            let Some(anchor) = self.anchor else {
                self.anchor = Some(spread);
                self.prev = Some(spread);
                self.prev_mid = Some(mid);
                self.spread_ema = 0.0;
                self.mid_ema = 0.0;
                return (0, false);
            };
            let prev = self.prev.unwrap_or(spread);
            let (prev_x, prev_y) = self.prev_mid.unwrap_or(mid);
            let spread_rate = (spread - prev).unsigned_abs() as f64;
            let mid_rate = ((mid.0 - prev_x).abs() + (mid.1 - prev_y).abs()) as f64;
            self.prev = Some(spread);
            self.prev_mid = Some(mid);
            // ~3-report window: fast enough that a real pinch engages
            // within a gesture, long enough that one noisy frame cannot
            // flip the verdict.
            self.spread_ema = self.spread_ema * 0.65 + spread_rate * 0.35;
            self.mid_ema = self.mid_ema * 0.65 + mid_rate * 0.35;
            // A pinch changes the spread around a near-still midpoint at
            // a sustained rate; scrolling moves both contacts together.
            // 1.5 (not 2.0): a one-finger-anchored pinch moves its
            // midpoint at exactly half the spread rate, so a 2.0 gate
            // sits at equality (float-fragile) and rejects real pinches.
            // Scrolling still fails the ratio by a wide margin.
            let spread_dominant = self.spread_ema >= 1.0 && self.spread_ema >= self.mid_ema * 1.5;
            // Takeover uses the RATIO only (1-unit floor): a careful
            // slow scroll moves the midpoint 2–3 units a report, below
            // any higher floor, and must still hand the gesture back.
            let scroll_dominant = self.mid_ema >= 1.0 && self.mid_ema >= self.spread_ema * 1.25;
            // Strong per-frame common-mode motion is a scroll verdict
            // immediately: the EMAs alone lag ~3 reports, which is
            // invisible unengaged but would hold zoom hostage for the
            // first frames of a resumed scroll.
            let frame_scroll = mid_rate >= 8.0 && mid_rate >= spread_rate * 2.0;
            if !self.engaged {
                // Only spread-dominant motion may bank toward the gate:
                // anything else (including slow common-mode scrolling
                // with finger drift) slides the anchor, so drift can
                // never accumulate into a false pinch.
                if pan_owned || !spread_dominant {
                    self.anchor = Some(spread);
                    self.dominant_streak = 0;
                    return (0, false);
                }
                // Sustained verdict: the excursion must accrue across
                // consecutive dominant reports. A wobbly horizontal pan
                // flips dominance per frame (spread wobble vs small
                // midpoint steps), so it can never hold a streak long
                // enough to own a pinch; a real pinch holds spread
                // dominance for its whole travel.
                self.dominant_streak += 1;
                if self.dominant_streak < 6 {
                    return (0, false);
                }
                if (spread - anchor).abs() < PINCH_ENGAGE_UNITS {
                    return (0, false);
                }
                self.engaged = true;
            }
            if scroll_dominant || frame_scroll {
                // Scroll takeover: sustained common-mode motion hands
                // the gesture back to pan (which kept feeding
                // underneath). Rate-based, so slow scrolling escapes
                // too, not just brisk scrolling.
                self.scroll_streak += 1;
                if self.scroll_streak >= TAKEOVER_FRAMES {
                    self.engaged = false;
                    self.scroll_streak = 0;
                    self.dominant_streak = 0;
                    self.acc = 0;
                    return (0, true);
                }
                return (0, false);
            }
            self.scroll_streak = 0;
            self.acc += spread - prev;
            let units = self.units_per_detent.max(1);
            let out = (self.acc.saturating_mul(120) / units).clamp(-120_000, 120_000);
            self.acc -= out.saturating_mul(units) / 120;
            (out as i32, false)
        }

        /// Whether the fingers currently own a pinch (pan stays silent).
        /// Hysteresis by construction: a contact-count change or a
        /// sustained scroll-takeover disengages, so borderline spread
        /// never flaps pan/zoom.
        fn engaged(&self) -> bool {
            self.engaged
        }
    }

    /// Whether two-finger scroll must be negated to match the user's
    /// local touchpad feel. The HID digitizer reports raw contact
    /// motion, but Windows renders the felt direction through the
    /// PrecisionTouchPad ScrollDirection setting: at the default (0),
    /// upwards contact motion scrolls content downward (and leftwards
    /// motion scrolls content rightwards), which is the opposite of the
    /// raw sensor mapping — forwarding it raw made cross-device scroll
    /// run backwards against the local feel. Missing/unreadable (e.g.
    /// the service profile hive) falls back to the default feel.
    /// Pure apart from the one registry read, read once per subscribe.
    fn ptp_scroll_invert() -> bool {
        use windows::core::PCWSTR;
        use windows::Win32::Foundation::ERROR_SUCCESS;
        use windows::Win32::System::Registry::{RegGetValueW, HKEY_CURRENT_USER, RRF_RT_REG_DWORD};
        let subkey: Vec<u16> = "SOFTWARE\\Microsoft\\Windows\\CurrentVersion\\PrecisionTouchPad\0"
            .encode_utf16()
            .collect();
        let value: Vec<u16> = "ScrollDirection\0".encode_utf16().collect();
        let mut data: u32 = 0;
        let mut len = std::mem::size_of::<u32>() as u32;
        let status = unsafe {
            RegGetValueW(
                HKEY_CURRENT_USER,
                PCWSTR(subkey.as_ptr()),
                PCWSTR(value.as_ptr()),
                RRF_RT_REG_DWORD,
                None,
                Some((&mut data as *mut u32).cast()),
                Some(&mut len),
            )
        };
        if status != ERROR_SUCCESS {
            return true;
        }
        data == 0
    }

    /// Subscribe the raw window to the precision-touchpad digitizer
    /// collection. Best-effort with a log line per outcome: desktops
    /// without a touchpad simply keep the two legacy channels.
    /// Fetch HID preparsed data straight from the raw-input device
    /// handle (RIDI_PREPARSEDDATA): no CreateFileW open involved, so
    /// drivers that deny opens (live-proven on precision touchpads:
    /// subscribe died at stage=device-open) still yield their
    /// descriptor. Returns the owned blob plus a preparsed pointer into
    /// it — the caller must keep the blob alive (PtpDevice owns it) and
    /// must never free the pointer with HidD_FreePreparsedData.
    fn ptp_preparsed_via_ridi(
        handle_value: isize,
    ) -> Option<(
        windows::Win32::Devices::HumanInterfaceDevice::PHIDP_PREPARSED_DATA,
        Vec<u8>,
    )> {
        use windows::Win32::Foundation::HANDLE;
        use windows::Win32::UI::Input as raw;
        let handle = HANDLE(handle_value as *mut std::ffi::c_void);
        let mut len = 0u32;
        let _ =
            unsafe { raw::GetRawInputDeviceInfoW(handle, raw::RIDI_PREPARSEDDATA, None, &mut len) };
        if len == 0 || len > 1024 * 1024 {
            return None;
        }
        let mut blob = vec![0u8; len as usize];
        let mut fetch = len;
        let got = unsafe {
            raw::GetRawInputDeviceInfoW(
                handle,
                raw::RIDI_PREPARSEDDATA,
                Some(blob.as_mut_ptr() as *mut std::ffi::c_void),
                &mut fetch,
            )
        };
        if got == 0 || fetch == 0 {
            return None;
        }
        blob.truncate(fetch as usize);
        let preparsed = windows::Win32::Devices::HumanInterfaceDevice::PHIDP_PREPARSED_DATA(
            blob.as_mut_ptr() as isize,
        );
        Some((preparsed, blob))
    }

    fn ptp_subscribe(window: HWND) {
        use windows::Win32::Devices::HumanInterfaceDevice as hid;
        use windows::Win32::Foundation::{GENERIC_READ, GENERIC_WRITE};
        use windows::Win32::Storage::FileSystem as fs;
        use windows::Win32::UI::Input as raw;

        let mut fail_stage = "ok";
        let mut preparsed_source = "ridi";
        let device = (|| -> Option<PtpDevice> {
            // 1. Find the digitizer touchpad collection among raw devices.
            let mut count = 0u32;
            let size = std::mem::size_of::<raw::RAWINPUTDEVICELIST>() as u32;
            if unsafe { raw::GetRawInputDeviceList(None, &mut count, size) } == u32::MAX
                || count == 0
            {
                fail_stage = "device-list";
                return None;
            }
            let mut list = vec![raw::RAWINPUTDEVICELIST::default(); count as usize];
            if unsafe { raw::GetRawInputDeviceList(Some(list.as_mut_ptr()), &mut count, size) }
                == u32::MAX
            {
                fail_stage = "device-list-read";
                return None;
            }
            let mut touchpad: Option<isize> = None;
            for entry in list.iter().take(count as usize) {
                if entry.dwType != raw::RIM_TYPEHID {
                    continue;
                }
                let mut info_size = std::mem::size_of::<raw::RID_DEVICE_INFO>() as u32;
                let mut info = raw::RID_DEVICE_INFO {
                    cbSize: info_size,
                    ..Default::default()
                };
                if unsafe {
                    raw::GetRawInputDeviceInfoW(
                        entry.hDevice,
                        raw::RIDI_DEVICEINFO,
                        Some(&mut info as *mut _ as *mut std::ffi::c_void),
                        &mut info_size,
                    )
                } == 0
                {
                    continue;
                }
                let hid_info = unsafe { info.Anonymous.hid };
                if hid_info.usUsagePage == PTP_USAGE_PAGE && hid_info.usUsage == PTP_USAGE_TOUCHPAD
                {
                    touchpad = Some(entry.hDevice.0 as isize);
                    break;
                }
            }
            let handle_value = touchpad.or_else(|| {
                fail_stage = "no-digitizer-collection";
                None
            })?;
            // 2. Preparsed data: RIDI first (no device open — drivers
            // routinely deny CreateFileW while RIDI answers freely),
            // falling back to the open path below. The open file handle
            // below exists ONLY to feed HidD_GetPreparsedData; it is
            // closed on every exit including success (reports arrive via
            // WM_INPUT, never via this handle).
            let mut preparsed_blob: Option<Vec<u8>> = None;
            let mut open_file: Option<windows::Win32::Foundation::HANDLE> = None;
            let preparsed = match ptp_preparsed_via_ridi(handle_value) {
                Some((parsed, blob)) => {
                    preparsed_blob = Some(blob);
                    parsed
                }
                None => {
                    preparsed_source = "open";
                    // 2b. Open the device path for preparsed-data queries. One
                    // fixed buffer: device paths are always well under this.
                    let mut name = vec![0u16; 512];
                    let mut name_len = name.len() as u32;
                    if unsafe {
                        raw::GetRawInputDeviceInfoW(
                            windows::Win32::Foundation::HANDLE(
                                handle_value as *mut std::ffi::c_void,
                            ),
                            raw::RIDI_DEVICENAME,
                            Some(name.as_mut_ptr() as *mut std::ffi::c_void),
                            &mut name_len,
                        )
                    } == 0
                        || name_len == 0
                    {
                        fail_stage = "device-name";
                        return None;
                    }
                    let handle = unsafe {
                        fs::CreateFileW(
                            windows::core::PCWSTR(name.as_ptr()),
                            (GENERIC_READ | GENERIC_WRITE).0,
                            fs::FILE_SHARE_READ | fs::FILE_SHARE_WRITE,
                            None,
                            fs::OPEN_EXISTING,
                            fs::FILE_FLAGS_AND_ATTRIBUTES(0),
                            None,
                        )
                    }
                    .ok()
                    .or_else(|| {
                        fail_stage = "device-open";
                        None
                    })?;
                    let mut parsed = hid::PHIDP_PREPARSED_DATA::default();
                    if !unsafe { hid::HidD_GetPreparsedData(handle, &mut parsed) }.as_bool() {
                        let _ = unsafe { windows::Win32::Foundation::CloseHandle(handle) };
                        fail_stage = "preparsed-data";
                        return None;
                    }
                    open_file = Some(handle);
                    parsed
                }
            };
            // RIDI blobs are borrowed bytes, not HidD allocations: only
            // the open path's pointer may go through HidD_FreePreparsedData.
            // (The open file handle closes alongside on every exit below.)
            let free_preparsed = preparsed_blob.is_none();
            let mut close_open_file = || {
                if let Some(handle) = open_file.take() {
                    let _ = unsafe { windows::Win32::Foundation::CloseHandle(handle) };
                }
            };
            // 3. Preparsed data + caps: report length, finger collections,
            // per-axis scale from the sensor logical maximum.
            let mut caps = hid::HIDP_CAPS::default();
            if unsafe { hid::HidP_GetCaps(preparsed, &mut caps) }.is_err()
                || caps.InputReportByteLength == 0
            {
                unsafe {
                    if free_preparsed {
                        hid::HidD_FreePreparsedData(preparsed);
                    }
                }
                close_open_file();
                fail_stage = "caps";
                return None;
            }
            let node_len = caps.NumberLinkCollectionNodes as usize;
            // Finger collections, spec-first: the MS PTP spec puts every
            // contact in a digitizer-page collection with the Finger
            // usage (0x22). The old Parent==0 heuristic matched
            // whatever sat at the root (often the touchpad collection
            // itself), so TIP/X/Y lookups failed on every report and
            // two-finger scroll silently never derived — armed, zero
            // scroll, no log naming the miss. Prefer Finger-usage
            // collections; keep the root heuristic ONLY as a fallback
            // for descriptors that hide the usage, and LOG what was
            // picked either way so the next miss is one grep away.
            let mut fingers = Vec::new();
            let mut finger_usages: Vec<u16> = Vec::new();
            if node_len > 1 {
                let mut nodes = vec![hid::HIDP_LINK_COLLECTION_NODE::default(); node_len];
                let mut nodes_len = node_len as u32;
                if unsafe {
                    hid::HidP_GetLinkCollectionNodes(nodes.as_mut_ptr(), &mut nodes_len, preparsed)
                }
                .is_ok()
                {
                    let mut spec_fingers = Vec::new();
                    let mut heuristic_fingers = Vec::new();
                    for (index, node) in nodes.iter().take(nodes_len as usize).enumerate().skip(1) {
                        if node.LinkUsagePage != PTP_USAGE_PAGE {
                            continue;
                        }
                        // CollectionNumber is the node index for
                        // HidP_GetUsageValue's LinkCollection.
                        if node.LinkUsage == PTP_USAGE_FINGER {
                            spec_fingers.push((index as u16, node.LinkUsage));
                        } else if node.Parent == 0 {
                            heuristic_fingers.push((index as u16, node.LinkUsage));
                        }
                    }
                    let picked = if spec_fingers.is_empty() {
                        heuristic_fingers
                    } else {
                        spec_fingers
                    };
                    for (collection, usage) in picked.into_iter().take(10) {
                        fingers.push(collection);
                        finger_usages.push(usage);
                    }
                }
            }
            if fingers.is_empty() {
                unsafe {
                    if free_preparsed {
                        hid::HidD_FreePreparsedData(preparsed);
                    }
                }
                close_open_file();
                fail_stage = "finger-collections";
                return None;
            }
            // Value caps once (bounded by the descriptor's own count):
            // per-axis scroll scale derives from the sensor logical
            // maximum below.
            let mut value_len = caps.NumberInputValueCaps;
            let mut value_caps = vec![hid::HIDP_VALUE_CAPS::default(); value_len.min(512) as usize];
            value_len = value_caps.len() as u16;
            if unsafe {
                hid::HidP_GetValueCaps(
                    hid::HidP_Input,
                    value_caps.as_mut_ptr(),
                    &mut value_len,
                    preparsed,
                )
            }
            .is_err()
            {
                value_len = 0;
            }
            let (units_x, units_y) = ptp_axis_scale(&fingers, &value_caps[..value_len as usize]);
            // 4. Register the digitizer usage on our sink window. Observe
            // only (no NOLEGACY): touchpad delivery to local apps is
            // untouched; we only listen.
            let device_reg = RAWINPUTDEVICE {
                usUsagePage: PTP_USAGE_PAGE,
                usUsage: PTP_USAGE_TOUCHPAD,
                dwFlags: RIDEV_INPUTSINK,
                hwndTarget: window,
            };
            if unsafe {
                RegisterRawInputDevices(
                    std::slice::from_ref(&device_reg),
                    std::mem::size_of::<RAWINPUTDEVICE>() as u32,
                )
            }
            .is_err()
            {
                unsafe {
                    if free_preparsed {
                        hid::HidD_FreePreparsedData(preparsed);
                    }
                }
                close_open_file();
                fail_stage = "register-sink";
                return None;
            }
            // The open path's file handle has served its only purpose
            // (feeding HidD_GetPreparsedData); reports arrive via WM_INPUT.
            close_open_file();
            tracing::info!(
                contacts = fingers.len(),
                usages = ?finger_usages,
                preparsed_source,
                "precision-touchpad finger collections resolved"
            );
            Some(PtpDevice {
                handle: handle_value,
                preparsed,
                preparsed_blob,
                report_len: caps.InputReportByteLength as usize,
                fingers,
                units_per_detent_x: units_x,
                units_per_detent_y: units_y,
                scroll_invert: ptp_scroll_invert(),
            })
        })();
        match device {
            Some(found) => {
                let contacts = found.fingers.len();
                let scroll_invert = found.scroll_invert;
                {
                    let mut pan = ptp_pan_slot();
                    pan.units_per_detent_x = found.units_per_detent_x;
                    pan.units_per_detent_y = found.units_per_detent_y;
                    // Pinch spread moves in the same sensor units: share
                    // the axis scale (mean of both axes), calmed by half —
                    // the constructor default only covers taps without a
                    // live digitizer; real hardware lands here.
                    ptp_pinch_slot().units_per_detent =
                        ((found.units_per_detent_x + found.units_per_detent_y + 1) / 2)
                            .saturating_mul(3)
                            / 2;
                }
                *ptp_device_slot() = Some(found);
                tracing::info!(
                    contacts,
                    preparsed_source,
                    scroll_invert,
                    "precision-touchpad scroll channel armed (HID digitizer tap)"
                );
            }
            None => tracing::warn!(stage = fail_stage, "precision-touchpad scroll channel unavailable; trackpad scroll falls back to legacy wheel channels"),
        }
    }

    /// Logical-maximum-derived scroll scale per finger collection axis:
    /// full sensor span earns PTP_DETENTS_PER_SPAN detents. Pure over the
    /// fetched value caps (no HID calls), so scale math stays testable.
    fn ptp_axis_scale(
        fingers: &[u16],
        value_caps: &[windows::Win32::Devices::HumanInterfaceDevice::HIDP_VALUE_CAPS],
    ) -> (i64, i64) {
        let first = fingers.first().copied().unwrap_or(0);
        let scale = |usage: u16| -> i64 {
            for caps in value_caps {
                if caps.UsagePage != PTP_GENERIC_PAGE || caps.LinkCollection != first {
                    continue;
                }
                let covers = if caps.IsRange.as_bool() {
                    let range = unsafe { caps.Anonymous.Range };
                    usage >= range.UsageMin && usage <= range.UsageMax
                } else {
                    unsafe { caps.Anonymous.NotRange }.Usage == usage
                };
                if covers && caps.LogicalMax > 0 {
                    return (i64::from(caps.LogicalMax) / PTP_DETENTS_PER_SPAN).max(1);
                }
            }
            64
        };
        (scale(PTP_USAGE_X), scale(PTP_USAGE_Y))
    }

    /// Stop listening to the digitizer collection (capture teardown).
    fn ptp_unsubscribe() {
        use windows::Win32::Devices::HumanInterfaceDevice as hid;
        let removal = RAWINPUTDEVICE {
            usUsagePage: PTP_USAGE_PAGE,
            usUsage: PTP_USAGE_TOUCHPAD,
            dwFlags: RIDEV_REMOVE,
            hwndTarget: HWND::default(),
        };
        let _ = unsafe {
            RegisterRawInputDevices(
                std::slice::from_ref(&removal),
                std::mem::size_of::<RAWINPUTDEVICE>() as u32,
            )
        };
        if let Some(previous) = ptp_device_slot().take() {
            if previous.preparsed_blob.is_none() {
                unsafe {
                    hid::HidD_FreePreparsedData(previous.preparsed);
                }
            }
        }
    }

    /// One WM_INPUT buffer already known (by header peek) to carry a HID
    /// report from our touchpad device: parse contacts, feed the pan
    /// accumulator, forward surviving scroll on the shared dedup path.
    fn handle_ptp_input(buffer: &[u8]) {
        use windows::Win32::Devices::HumanInterfaceDevice as hid;
        // Delivery-without-contacts watchdog state (see the empty-contacts
        // branch below): buffers arriving while parsing never succeeded.
        static PTP_EVER_PARSED: AtomicBool = AtomicBool::new(false);
        static PTP_EMPTY_BEFORE_PARSE: AtomicU64 = AtomicU64::new(0);
        let header_size = std::mem::size_of::<RAWINPUTHEADER>();
        if buffer.len() < header_size + 8 {
            return;
        }
        let size_hid = u32::from_le_bytes([
            buffer[header_size],
            buffer[header_size + 1],
            buffer[header_size + 2],
            buffer[header_size + 3],
        ]) as usize;
        let count = u32::from_le_bytes([
            buffer[header_size + 4],
            buffer[header_size + 5],
            buffer[header_size + 6],
            buffer[header_size + 7],
        ]) as usize;
        if !(8..=1024).contains(&size_hid) || !(1..=64).contains(&count) {
            return;
        }
        let Some(device) = ptp_device_slot().as_ref().map(|slot| {
            (
                slot.preparsed,
                slot.report_len,
                slot.fingers.clone(),
                slot.handle,
                slot.scroll_invert,
            )
        }) else {
            return;
        };
        // NOTE: the slot lock drops before parsing (HidP calls below take
        // no locks; the gesture accumulator has its own slot).
        let (preparsed, report_len, fingers, _handle, scroll_invert) = device;
        let data_at = header_size + 8;
        for index in 0..count {
            let at = data_at + index * size_hid;
            if at + size_hid > buffer.len() || size_hid < report_len {
                continue;
            }
            // Delivery proof (once per process): armed + silent meant
            // nobody could tell missing reports from failed parsing.
            // Contacts proof lands beside the parse loop below.
            static FIRST_BUFFER_SEEN: std::sync::Once = std::sync::Once::new();
            FIRST_BUFFER_SEEN.call_once(|| {
                tracing::info!("precision-touchpad first HID buffer delivered");
            });
            let report = &buffer[at..at + size_hid];
            // HidP_GetUsages (the tip-button probe below) requires a
            // mutable report buffer: one copy serves every finger
            // collection in this report.
            let mut mutable_report = report.to_vec();
            let mut contacts = Vec::with_capacity(fingers.len().min(10));
            for collection in fingers.iter().take(10) {
                if !ptp_tip_down(preparsed, *collection, &mut mutable_report) {
                    continue;
                }
                let mut x = 0u32;
                let mut y = 0u32;
                let x_ok = unsafe {
                    hid::HidP_GetUsageValue(
                        hid::HidP_Input,
                        PTP_GENERIC_PAGE,
                        *collection,
                        PTP_USAGE_X,
                        &mut x,
                        preparsed,
                        report,
                    )
                }
                .is_ok();
                let y_ok = unsafe {
                    hid::HidP_GetUsageValue(
                        hid::HidP_Input,
                        PTP_GENERIC_PAGE,
                        *collection,
                        PTP_USAGE_Y,
                        &mut y,
                        preparsed,
                        report,
                    )
                }
                .is_ok();
                if x_ok && y_ok {
                    contacts.push((x as i32, y as i32));
                }
            }
            if contacts.is_empty() {
                // All fingers lifted: reset the anchors, no scroll. The
                // pinch tap reports here too — its End releases the
                // daemon's synthetic zoom Ctrl.
                ptp_pan_slot().feed(&[]);
                let (_, pinch_ended) = ptp_pinch_slot().feed(&[], false);
                if pinch_ended {
                    send(InputEvent::PinchEnd);
                }
                // Delivery-without-contacts watchdog: buffers arrive but
                // no contact ever parses (wrong collections or tip
                // probe). Fires once, only while parsing never
                // succeeded, so the next miss is one grep away instead
                // of another silent zero-scroll session.
                if !PTP_EVER_PARSED.load(Ordering::Relaxed)
                    && PTP_EMPTY_BEFORE_PARSE.fetch_add(1, Ordering::Relaxed) == 600
                {
                    tracing::warn!(
                        "precision-touchpad HID reports arrive but no contacts parse; tip/collection probe may mismatch this descriptor"
                    );
                }
                continue;
            }
            // Parse proof (once per process): buffers arrive but TIP/X/Y
            // lookups fail = wrong finger collections (the silent miss
            // that held ptp_scroll at zero while "armed").
            static FIRST_CONTACTS_SEEN: std::sync::Once = std::sync::Once::new();
            FIRST_CONTACTS_SEEN.call_once(|| {
                PTP_EVER_PARSED.store(true, Ordering::Relaxed);
                tracing::info!(
                    contacts = contacts.len(),
                    "precision-touchpad first parsed contacts"
                );
            });
            let now = std::time::Instant::now();
            // Pinch owns engaged fingers: zoom instead of scroll (the
            // pan anchor still feeds so a post-pinch scroll never jumps).
            // A proven pan axis owns the gesture instead — late spread
            // drift during a scroll must never zoom the peer.
            let pan_owned = ptp_pan_slot().locked();
            let was_pinching = ptp_pinch_slot().engaged();
            let (zoom, pinch_ended) = ptp_pinch_slot().feed(&contacts, pan_owned);
            let pinching = ptp_pinch_slot().engaged();
            // Per-gesture verdicts (not warn-once): a pinch that never
            // engages reads as "nothing happens", and only a journal line
            // per engage/end can tell capture-arbitration from a dead
            // receiver. Gesture volume, not report volume.
            if pinching && !was_pinching {
                tracing::info!("precision-touchpad pinch engaged");
            }
            if zoom != 0 {
                send(InputEvent::Pinch { delta: zoom });
            }
            if pinch_ended {
                tracing::info!("precision-touchpad pinch ended");
                send(InputEvent::PinchEnd);
            }
            let (pan_x, pan_y) = ptp_pan_slot().feed(&contacts);
            // A pinched gesture that just released must forward its pan
            // delta immediately; dropping this frame is what made a wobbly
            // horizontal pan feel like it "worked a few times then stopped".
            // While a pinch is ENGAGED its pan travel is banked (not
            // consumed-and-lost) and emitted merged on the release frame:
            // a true pinch barely moves its midpoint, a wobbly mis-engage
            // keeps the travel the user actually made.
            if pinching && !pinch_ended {
                let mut bank = ptp_pan_bank_slot();
                bank.0 = bank.0.saturating_add(pan_x);
                bank.1 = bank.1.saturating_add(pan_y);
                continue;
            }
            let (bank_x, bank_y) = {
                let mut bank = ptp_pan_bank_slot();
                let drained = (bank.0, bank.1);
                *bank = (0, 0);
                drained
            };
            let (x, y) = (pan_x.saturating_add(bank_x), pan_y.saturating_add(bank_y));
            // BOTH axes follow the local touchpad feel (the user's
            // ScrollDirection setting): under the default natural
            // direction fingers-right scrolls left exactly as
            // fingers-down scrolls up. Inverting only Y made horizontal
            // pans run opposite to local feel while vertical matched.
            let (x, y) = if scroll_invert {
                (x.saturating_neg(), y.saturating_neg())
            } else {
                (x, y)
            };
            if x != 0 || y != 0 {
                // First live report proves the digitizer tap delivers on
                // THIS hardware (once per process; the census counts on).
                static FIRST_REPORT: std::sync::Once = std::sync::Once::new();
                FIRST_REPORT.call_once(|| {
                    tracing::info!(
                        contacts = contacts.len(),
                        x,
                        y,
                        "precision-touchpad first scroll report"
                    );
                });
                let (fx, fy) = wheel_dedup().filter_raw(x, y, now);
                if fx != 0 || fy != 0 {
                    PTP_SCROLL.fetch_add(1, Ordering::Relaxed);
                    send(InputEvent::SmoothWheel { x: fx, y: fy });
                    // Same guard-pixel upkeep as the raw wheel path above:
                    // PTP scroll bypasses the hook, so without this the
                    // pixel goes stale for pure-trackpad scrollers.
                    repark_guard_pixel_at_cursor();
                }
            }
        }
    }

    #[cfg(test)]
    mod raw_input_tests {
        use super::decode_raw_mouse_motion;
        use super::{decode_raw_mouse_wheel, MotionEcho, PtpPan, PtpPinch, WheelDedup};
        use windows::Win32::Foundation::HANDLE;
        use windows::Win32::UI::Input::{
            MOUSE_MOVE_ABSOLUTE, MOUSE_STATE, RAWINPUT, RAWINPUTHEADER, RAWINPUT_0, RAWMOUSE,
            RAWMOUSE_0, RIM_TYPEMOUSE,
        };
        use windows::Win32::UI::WindowsAndMessaging::{RI_MOUSE_HWHEEL, RI_MOUSE_WHEEL};

        fn raw_mouse(flags: MOUSE_STATE, x: i32, y: i32) -> RAWINPUT {
            RAWINPUT {
                header: RAWINPUTHEADER {
                    dwType: RIM_TYPEMOUSE.0,
                    // A real physical device always presents a handle;
                    // software-synthesized input arrives handle-less.
                    hDevice: HANDLE(0x1_234 as *mut _),
                    ..Default::default()
                },
                data: RAWINPUT_0 {
                    mouse: RAWMOUSE {
                        usFlags: flags,
                        Anonymous: RAWMOUSE_0 { ulButtons: 0 },
                        lLastX: x,
                        lLastY: y,
                        ..Default::default()
                    },
                },
            }
        }

        #[test]
        fn ptp_two_fingers_up_scrolls_up() {
            let mut pan = PtpPan::new();
            pan.units_per_detent_x = 10;
            pan.units_per_detent_y = 10;
            assert_eq!(pan.feed(&[(0, 100), (0, 100)]), (0, 0));
            // Sensor y falls as fingers rise: scroll up is +120ths.
            assert_eq!(pan.feed(&[(0, 90), (0, 90)]), (0, 120));
        }

        #[test]
        fn ptp_two_fingers_right_scrolls_right() {
            let mut pan = PtpPan::new();
            pan.units_per_detent_x = 10;
            pan.units_per_detent_y = 10;
            assert_eq!(pan.feed(&[(100, 0), (100, 0)]), (0, 0));
            assert_eq!(pan.feed(&[(110, 0), (110, 0)]), (120, 0));
        }

        #[test]
        fn ptp_count_changes_reset_without_jumps() {
            let mut pan = PtpPan::new();
            assert_eq!(pan.feed(&[(0, 100), (0, 100)]), (0, 0));
            assert_eq!(pan.feed(&[(0, 0)]), (0, 0));
            // Re-touch anchors anew: no scroll from the gap.
            assert_eq!(pan.feed(&[(0, 0), (0, 0)]), (0, 0));
            assert_eq!(pan.feed(&[]), (0, 0));
        }

        #[test]
        fn ptp_sub_detent_motion_accumulates() {
            let mut pan = PtpPan::new();
            pan.units_per_detent_x = 10;
            pan.units_per_detent_y = 10;
            assert_eq!(pan.feed(&[(0, 100), (0, 100)]), (0, 0));
            // Smooth 120ths: 4 sensor units earn 48 120ths immediately
            // instead of waiting for a whole detent (the steppy shape).
            assert_eq!(pan.feed(&[(0, 96), (0, 96)]), (0, 48));
            assert_eq!(pan.feed(&[(0, 92), (0, 92)]), (0, 48));
            assert_eq!(pan.feed(&[(0, 88), (0, 88)]), (0, 48));
        }

        #[test]
        fn ptp_horizontal_pan_keeps_both_axes_through_vertical_wobble() {
            // Regression: the dominant-axis lock used to zero y (and, in a
            // vertical-locked gesture, x) for the rest of the stroke. That
            // killed horizontal scroll whenever a pan had any wobble.
            // Both axes must flow for the whole gesture.
            let mut pan = PtpPan::new();
            pan.units_per_detent_x = 10;
            pan.units_per_detent_y = 10;
            assert_eq!(pan.feed(&[(100, 100), (100, 100)]), (0, 0));
            for step in 1..16 {
                let p = 100 + 10 * step;
                let q = 100 + 2 * step;
                assert_eq!(pan.feed(&[(p, q), (p, q)]), (120, -24));
            }
            // Lift and a fresh vertical pan with x wobble: x must still
            // survive alongside the dominant y axis.
            assert_eq!(pan.feed(&[]), (0, 0));
            assert_eq!(pan.feed(&[(0, 100), (0, 100)]), (0, 0));
            for step in 1..15 {
                let q = 100 - 10 * step;
                assert_eq!(pan.feed(&[(step, q), (step, q)]), (12, 120));
            }
        }

        #[test]
        fn ptp_true_diagonal_never_locks() {
            // 1:1 motion proves no dominance: both axes keep flowing.
            let mut pan = PtpPan::new();
            pan.units_per_detent_x = 10;
            pan.units_per_detent_y = 10;
            assert_eq!(pan.feed(&[(0, 0), (0, 0)]), (0, 0));
            for step in 1..16 {
                let p = 10 * step;
                assert_eq!(pan.feed(&[(p, -p), (p, -p)]), (120, 120));
            }
        }

        #[test]
        fn ptp_spread_emits_zoom_in_and_close_emits_zoom_out() {
            let mut pinch = PtpPinch::new();
            pinch.units_per_detent = 10;
            // Anchor: spread 100.
            assert_eq!(pinch.feed(&[(0, 0), (100, 0)], false), (0, false));
            assert!(!pinch.engaged());
            // Below the sustain streak and the engage gate: still
            // scrolling fingers. Each step spreads 50/frame.
            for spread in [150, 200, 250, 300, 350] {
                assert_eq!(pinch.feed(&[(0, 0), (spread, 0)], false), (0, false));
                assert!(!pinch.engaged());
            }
            // Sixth sustained dominant frame past the gate: engaged,
            // spread change emits zoom-in (+). The engage frame banks
            // its 50 step: 5 detents.
            assert_eq!(pinch.feed(&[(0, 0), (400, 0)], false), (600, false));
            assert!(pinch.engaged());
            // Fingers close: zoom-out (−).
            assert_eq!(pinch.feed(&[(0, 0), (310, 0)], false), (-1080, false));
        }

        #[test]
        fn ptp_steady_two_finger_scroll_never_pinches() {
            let mut pinch = PtpPinch::new();
            pinch.units_per_detent = 10;
            assert_eq!(pinch.feed(&[(0, 100), (0, 100)], false), (0, false));
            // Pure translation, stable spread: pan's fingers, not a pinch.
            assert_eq!(pinch.feed(&[(0, 90), (0, 90)], false), (0, false));
            assert_eq!(pinch.feed(&[(0, 80), (0, 80)], false), (0, false));
            assert!(!pinch.engaged());
            // Lift without engaging: no End (nothing held downstream).
            assert_eq!(pinch.feed(&[], false), (0, false));
        }

        #[test]
        fn ptp_scroll_with_spread_wobble_never_pinches() {
            // Real brisk scroll: both fingers travel 25 units/frame
            // while the spread jitters ±4 and drifts +2/frame (fingers
            // never stay perfectly parallel). Common-mode dominates
            // every frame, so the anchor slides and the gate never
            // trips — without arbitration the drift alone would pass
            // 192 units, own a pinch, mute pan, and zoom
            // the peer instead of scrolling it.
            let mut pinch = PtpPinch::new();
            pinch.units_per_detent = 10;
            assert_eq!(pinch.feed(&[(0, 200), (100, 205)], false), (0, false));
            for step in 1..70 {
                let y = 200 - step * 25;
                let jitter = if step % 2 == 0 { 4 } else { -4 };
                let x1 = 100 + step * 2 + jitter;
                let (zoom, ended) = pinch.feed(&[(0, y), (x1, y + 5)], false);
                assert_eq!((zoom, ended), (0, false));
                assert!(!pinch.engaged());
            }
            assert_eq!(pinch.feed(&[], false), (0, false));
        }

        #[test]
        fn ptp_slow_wandering_scroll_never_pinches() {
            // The live failure shape: a slow two-finger scroll (2
            // units/report common-mode, below any per-frame noise
            // floor) while the fingers wander apart along the way.
            // Midpoint motion dominates or matches spread drift, so
            // the anchor keeps sliding and drift can never bank into
            // a false pinch that mutes scrolling.
            let mut pinch = PtpPinch::new();
            pinch.units_per_detent = 10;
            assert_eq!(pinch.feed(&[(0, 400), (100, 400)], false), (0, false));
            for step in 1..=150 {
                let y = 400 - step * 2;
                // Spread wanders apart and back on top of the scroll.
                let wobble = step % 40;
                let x1 = 100 + wobble.min(20);
                let (zoom, ended) = pinch.feed(&[(0, y), (x1, y)], false);
                assert_eq!((zoom, ended), (0, false));
                assert!(!pinch.engaged());
            }
            assert_eq!(pinch.feed(&[], false), (0, false));
        }

        #[test]
        fn ptp_horizontal_pan_wobble_never_owns_a_pinch() {
            // THE horizontal killer: a horizontal two-finger glide
            // where the spread wobbles around a drifting finger line.
            // Dominance flips per frame (spread jitter vs a small
            // midpoint step), so the sustained streak never holds and
            // the anchor keeps sliding: no pinch, no mute, the pan
            // forwards underneath. Without the streak, excursion past
            // 192 during this glide owned a pinch mid-pan and muted
            // the horizontal scroll for the rest of the gesture.
            let mut pinch = PtpPinch::new();
            pinch.units_per_detent = 10;
            assert_eq!(pinch.feed(&[(0, 400), (100, 400)], false), (0, false));
            for step in 1..=200 {
                let x = step * 10;
                // Spread wanders ±6 around 100 while the midpoint
                // advances 10/frame — common-mode dominates frames.
                let wobble = if step % 3 == 0 { 6 } else { -3 };
                let (zoom, ended) = pinch.feed(&[(x, 400), (x + 100 + wobble, 400)], false);
                assert_eq!((zoom, ended), (0, false));
                assert!(!pinch.engaged());
            }
            assert_eq!(pinch.feed(&[], false), (0, false));
        }

        #[test]
        fn ptp_pan_lock_vetoes_pinch() {
            // A proven pan axis owns the gesture: even sustained spread
            // drift far past the engage gate must not steal it into
            // zoom. Without the veto this drift (4/report) owns a
            // pinch after ~48 reports and the peer zooms mid-scroll.
            let mut pinch = PtpPinch::new();
            pinch.units_per_detent = 10;
            assert_eq!(pinch.feed(&[(0, 400), (100, 400)], false), (0, false));
            for step in 1..=80 {
                let y = 400 - step * 2;
                let x1 = 100 + step * 4;
                let (zoom, ended) = pinch.feed(&[(0, y), (x1, y)], true);
                assert_eq!((zoom, ended), (0, false));
                assert!(!pinch.engaged());
            }
            // Lift clears the gesture (and the pan lock lives in PtpPan,
            // not here): a fresh genuine pinch still engages.
            assert_eq!(pinch.feed(&[], false), (0, false));
            assert_eq!(pinch.feed(&[(0, 0), (100, 0)], false), (0, false));
            for spread in [150, 200, 250, 300, 350] {
                assert_eq!(pinch.feed(&[(0, 0), (spread, 0)], false), (0, false));
                assert!(!pinch.engaged());
            }
            let (zoom, ended) = pinch.feed(&[(0, 0), (400, 0)], false);
            assert!(!ended);
            assert!(pinch.engaged());
            assert!(zoom > 0);
            let (zoom, ended) = pinch.feed(&[(0, 0), (100, 0)], false);
            assert!(!ended);
            assert!(pinch.engaged());
            assert!(zoom < 0);
        }

        #[test]
        fn ptp_slow_scroll_releases_an_engaged_pinch() {
            // Once engaged, a slow common-mode scroll (2/report, below
            // the old noise floor) must still hand the gesture back:
            // the EMAs converge and the takeover streak ends the
            // pinch within a fraction of a second instead of holding
            // zoom hostage for the rest of the scroll.
            let mut pinch = PtpPinch::new();
            pinch.units_per_detent = 10;
            assert_eq!(pinch.feed(&[(0, 0), (100, 0)], false), (0, false));
            for spread in [150, 200, 250, 300, 350] {
                assert_eq!(pinch.feed(&[(0, 0), (spread, 0)], false), (0, false));
                assert!(!pinch.engaged());
            }
            assert_eq!(pinch.feed(&[(0, 0), (400, 0)], false), (600, false));
            assert!(pinch.engaged());
            let mut ended_at = None;
            for step in 1..=40 {
                let y = -step * 2;
                let (zoom, ended) = pinch.feed(&[(0, y), (400, y)], false);
                assert_eq!(zoom, 0);
                if ended {
                    ended_at = Some(step);
                    break;
                }
            }
            let ended_at = ended_at.expect("slow scroll must release the pinch");
            assert!(ended_at <= 20, "takeover took {ended_at} reports");
            assert!(!pinch.engaged());
            // Later motion is silent: nothing held downstream anymore.
            assert_eq!(pinch.feed(&[(0, -100), (400, -100)], false), (0, false));
            assert_eq!(pinch.feed(&[], false), (0, false));
        }

        #[test]
        fn ptp_drifty_close_still_engages_zoom_out() {
            // Pinch-out with midpoint wander: per-frame steps look like
            // scroll (mid_step 4 vs spread_step 10), but the spread
            // outruns the midpoint rate consistently, so the anchor
            // holds and the excursion gate trips. Sliding the anchor on
            // every mixed frame would lose the excursion and strand
            // zoom-in with no way back.
            let mut pinch = PtpPinch::new();
            pinch.units_per_detent = 10;
            assert_eq!(pinch.feed(&[(0, 0), (300, 0)], false), (0, false));
            for step in 1..=19 {
                // Spread shrinks 10/frame; midpoint wanders 4/frame.
                let (zoom, ended) = pinch.feed(&[(step, 0), (300 - 9 * step, 0)], false);
                assert_eq!((zoom, ended), (0, false));
                assert!(!pinch.engaged());
            }
            // Spread 300 -> 100: excursion 200 past the 192 gate.
            let (zoom, ended) = pinch.feed(&[(20, 0), (300 - 9 * 20, 0)], false);
            assert!(!ended);
            assert!(pinch.engaged());
            assert!(zoom < 0);
            // Further closing keeps emitting zoom-out.
            let (zoom, ended) = pinch.feed(&[(21, 0), (300 - 9 * 21, 0)], false);
            assert!(!ended);
            assert!(pinch.engaged());
            assert!(zoom < 0);
            // And further still.
            let (zoom, ended) = pinch.feed(&[(22, 0), (300 - 9 * 22, 0)], false);
            assert!(!ended);
            assert!(zoom < 0);
            // Lift ends exactly once.
            assert_eq!(pinch.feed(&[], false), (0, true));
        }

        #[test]
        fn ptp_anchored_finger_close_engages() {
            // One finger stays planted while the other closes in: the
            // midpoint moves at half the spread rate, a genuine pinch
            // the excursion veto must not misread as scroll.
            let mut pinch = PtpPinch::new();
            pinch.units_per_detent = 10;
            assert_eq!(pinch.feed(&[(0, 0), (300, 0)], false), (0, false));
            for step in 1..=19 {
                let (zoom, ended) = pinch.feed(&[(0, 0), (300 - 10 * step, 0)], false);
                assert_eq!((zoom, ended), (0, false));
                assert!(!pinch.engaged());
            }
            let (zoom, ended) = pinch.feed(&[(0, 0), (300 - 10 * 20, 0)], false);
            assert!(!ended);
            assert!(pinch.engaged());
            assert!(zoom < 0);
            assert_eq!(pinch.feed(&[], false), (0, true));
        }

        #[test]
        fn ptp_scroll_takeover_ends_an_engaged_pinch() {
            // Genuine spread first: engage with a near-still midpoint.
            let mut pinch = PtpPinch::new();
            pinch.units_per_detent = 10;
            assert_eq!(pinch.feed(&[(0, 0), (100, 0)], false), (0, false));
            for spread in [150, 200, 250, 300, 350] {
                assert_eq!(pinch.feed(&[(0, 0), (spread, 0)], false), (0, false));
                assert!(!pinch.engaged());
            }
            assert_eq!(pinch.feed(&[(0, 0), (400, 0)], false), (600, false));
            assert!(pinch.engaged());
            // Then the fingers go back to scrolling together: after 2
            // sustained scroll-dominated frames the pinch ends (pan kept
            // feeding underneath, so it resumes without a jump).
            for step in 1..2 {
                let y = -step * 20;
                assert_eq!(pinch.feed(&[(0, y), (400, y)], false), (0, false));
                assert!(pinch.engaged());
            }
            assert_eq!(pinch.feed(&[(0, -100), (400, -100)], false), (0, true));
            assert!(!pinch.engaged());
            // A later lift is silent: nothing held downstream anymore.
            assert_eq!(pinch.feed(&[], false), (0, false));
        }

        #[test]
        fn ptp_lift_after_pinch_ends_the_gesture_once() {
            let mut pinch = PtpPinch::new();
            pinch.units_per_detent = 10;
            assert_eq!(pinch.feed(&[(0, 0), (100, 0)], false), (0, false));
            for spread in [150, 200, 250, 300, 350] {
                assert_eq!(pinch.feed(&[(0, 0), (spread, 0)], false), (0, false));
                assert!(!pinch.engaged());
            }
            // Spread 100 -> 400: sustained dominance past the 192 gate,
            // so 5 detents of zoom-in on the engage frame.
            assert_eq!(pinch.feed(&[(0, 0), (400, 0)], false), (600, false));
            // Lift: End exactly once, then silence.
            assert_eq!(pinch.feed(&[], false), (0, true));
            assert_eq!(pinch.feed(&[], false), (0, false));
            // Re-touch anchors anew: no zoom from the gap.
            assert_eq!(pinch.feed(&[(0, 0), (100, 0)], false), (0, false));
            assert!(!pinch.engaged());
        }

        #[test]
        fn decodes_relative_mouse_motion() {
            let raw = raw_mouse(MOUSE_STATE(0), 12, -4);
            let bytes = unsafe {
                std::slice::from_raw_parts(
                    (&raw as *const RAWINPUT).cast::<u8>(),
                    std::mem::size_of::<RAWINPUT>(),
                )
            };
            assert_eq!(decode_raw_mouse_motion(bytes), Some((12, -4)));
        }

        #[test]
        fn ignores_absolute_mouse_packets() {
            let raw = raw_mouse(MOUSE_MOVE_ABSOLUTE, 12, -4);
            let bytes = unsafe {
                std::slice::from_raw_parts(
                    (&raw as *const RAWINPUT).cast::<u8>(),
                    std::mem::size_of::<RAWINPUT>(),
                )
            };
            assert_eq!(decode_raw_mouse_motion(bytes), None);
        }

        #[test]
        fn rejects_truncated_packets() {
            assert_eq!(decode_raw_mouse_motion(&[]), None);
        }

        #[test]
        fn accepts_handle_less_motion_like_builtin_trackpads() {
            // Regression guard for 0.8.0: built-in precision trackpads
            // deliver raw motion with a NULL device handle, so handle-less
            // packets must be accepted, never dropped.
            let mut raw = raw_mouse(MOUSE_STATE(0), 12, -4);
            raw.header.hDevice = HANDLE(std::ptr::null_mut());
            let bytes = unsafe {
                std::slice::from_raw_parts(
                    (&raw as *const RAWINPUT).cast::<u8>(),
                    std::mem::size_of::<RAWINPUT>(),
                )
            };
            assert_eq!(decode_raw_mouse_motion(bytes), Some((12, -4)));
        }

        fn raw_wheel(flags: u32, data: i16) -> RAWINPUT {
            let mut raw = raw_mouse(MOUSE_STATE(0), 0, 0);
            raw.data.mouse.Anonymous.Anonymous.usButtonFlags = flags as u16;
            raw.data.mouse.Anonymous.Anonymous.usButtonData = data as u16;
            raw
        }

        fn raw_bytes(raw: &RAWINPUT) -> &[u8] {
            unsafe {
                std::slice::from_raw_parts(
                    (raw as *const RAWINPUT).cast::<u8>(),
                    std::mem::size_of::<RAWINPUT>(),
                )
            }
        }

        #[test]
        fn decodes_raw_wheel_reports_in_detent_units() {
            // The HID wheel channel precision touchpads scroll through when
            // no hook-visible WM_MOUSEWHEEL exists.
            let raw = raw_wheel(RI_MOUSE_WHEEL, 120);
            assert_eq!(decode_raw_mouse_wheel(raw_bytes(&raw)), (0, 120));
            let raw = raw_wheel(RI_MOUSE_HWHEEL, -30);
            assert_eq!(decode_raw_mouse_wheel(raw_bytes(&raw)), (-30, 0));
            // Signed data survives the u16 wire field.
            let raw = raw_wheel(RI_MOUSE_WHEEL, -120);
            assert_eq!(decode_raw_mouse_wheel(raw_bytes(&raw)), (0, -120));
            // No wheel bits, no wheel — even with motion present.
            let raw = raw_mouse(MOUSE_STATE(0), 12, -4);
            assert_eq!(decode_raw_mouse_wheel(raw_bytes(&raw)), (0, 0));
            assert_eq!(decode_raw_mouse_wheel(&[]), (0, 0));
        }

        #[test]
        fn wheel_dedup_passes_single_source_traffic() {
            // One channel alone is never suppressed: only the SECOND
            // channel's copy of the same tick dies.
            let now = std::time::Instant::now();
            let mut dedup = WheelDedup::new();
            assert_eq!(dedup.filter_hook(0, 120, now), (0, 120));
            assert_eq!(
                dedup.filter_hook(0, 120, now + std::time::Duration::from_millis(5)),
                (0, 120)
            );
            let mut dedup = WheelDedup::new();
            assert_eq!(dedup.filter_raw(0, 120, now), (0, 120));
            assert_eq!(
                dedup.filter_raw(0, 120, now + std::time::Duration::from_millis(5)),
                (0, 120)
            );
        }

        #[test]
        fn wheel_dedup_drops_the_second_copy_of_one_tick() {
            // Dual-delivery hardware (hook + raw for one tick): whichever
            // arrives second with the same sign inside the window dies.
            let now = std::time::Instant::now();
            let mut dedup = WheelDedup::new();
            dedup.note_hook(0, 120, false, now);
            assert_eq!(dedup.filter_raw(0, 120, now), (0, 0));
            let mut dedup = WheelDedup::new();
            assert_eq!(dedup.filter_raw(0, 120, now), (0, 120));
            assert_eq!(dedup.filter_hook(0, 120, now), (0, 0));
            // Opposite directions are different gestures, never copies.
            let mut dedup = WheelDedup::new();
            dedup.note_hook(0, 120, false, now);
            assert_eq!(dedup.filter_raw(0, -120, now), (0, -120));
            // Outside the window the same tick is new information.
            let mut dedup = WheelDedup::new();
            dedup.note_hook(0, 120, false, now);
            let later = now + std::time::Duration::from_millis(50);
            assert_eq!(dedup.filter_raw(0, 120, later), (0, 120));
        }

        #[test]
        fn wheel_echo_oracle_drops_own_sendinput() {
            // Our injected wheel has no raw tag channel, but it always
            // crosses the hook tagged: raw wheel right after it is echo.
            let now = std::time::Instant::now();
            let mut dedup = WheelDedup::new();
            dedup.note_hook(0, 120, true, now);
            assert_eq!(dedup.filter_raw(0, 120, now), (0, 0));
            // Genuine user scroll after the echo window passes through.
            let later = now + std::time::Duration::from_millis(100);
            assert_eq!(dedup.filter_raw(0, -45, later), (0, -45));
        }

        #[test]
        fn wheel_dedup_rapid_genuine_ticks_survive() {
            // The old signum-only dedup ate every second tick at
            // trackpad report rates. Subtractive matching must forward
            // each new tick in full once the prior one is matched.
            let now = std::time::Instant::now();
            let mut dedup = WheelDedup::new();
            dedup.note_hook(0, 120, false, now);
            assert_eq!(dedup.filter_raw(0, 120, now), (0, 0));
            // Next genuine tick 8ms later (inside the old window): the
            // hook copy already consumed its twin, so this is new.
            let t1 = now + std::time::Duration::from_millis(8);
            dedup.note_hook(0, 120, false, t1);
            assert_eq!(dedup.filter_raw(0, 120, t1), (0, 0));
            let t2 = now + std::time::Duration::from_millis(16);
            assert_eq!(dedup.filter_raw(0, 120, t2), (0, 120));
        }

        #[test]
        fn wheel_dedup_forwards_only_the_residual() {
            // Hook reported 120, raw reports the same physical tick as
            // 240: only the unmatched 120 is new travel.
            let now = std::time::Instant::now();
            let mut dedup = WheelDedup::new();
            dedup.note_hook(0, 120, false, now);
            assert_eq!(dedup.filter_raw(0, 240, now), (0, 120));
        }

        #[test]
        fn motion_echo_oracle_drops_injected_raw_but_keeps_takeback() {
            // Injected motion crosses the hook tagged and the raw channel
            // untagged a few ms later: the raw copy dies per axis.
            let now = std::time::Instant::now();
            let mut echo = MotionEcho::new();
            echo.note_own(6, -3, now);
            assert_eq!(echo.filter_raw(6, -3, now), (0, 0));
            // Partial match: the unexplained axis survives.
            let mut echo = MotionEcho::new();
            echo.note_own(6, 0, now);
            assert_eq!(echo.filter_raw(6, 40, now), (0, 40));
            // Opposite direction is a different gesture, never echo.
            let mut echo = MotionEcho::new();
            echo.note_own(6, 0, now);
            assert_eq!(echo.filter_raw(-6, 0, now), (-6, 0));
            // A deliberate take-back swipe dwarfs the injected dribble
            // and always passes, even inside the window.
            let mut echo = MotionEcho::new();
            echo.note_own(3, 0, now);
            assert_eq!(echo.filter_raw(60, 0, now), (60, 0));
            // Outside the window the same delta is new information.
            let mut echo = MotionEcho::new();
            echo.note_own(6, -3, now);
            let later = now + std::time::Duration::from_millis(100);
            assert_eq!(echo.filter_raw(6, -3, later), (6, -3));
            // No notes at all: everything passes.
            let mut echo = MotionEcho::new();
            assert_eq!(echo.filter_raw(6, -3, now), (6, -3));
        }
    }

    fn hid_from_scan_code(scan_code: u16, extended: bool) -> Option<u16> {
        if extended {
            return Some(match scan_code {
                0x1c => 0x58,
                0x1d => 0xe4,
                0x35 => 0x54,
                0x37 => 0x46,
                0x38 => 0xe6,
                0x47 => 0x4a,
                0x48 => 0x52,
                0x49 => 0x4b,
                0x4b => 0x50,
                0x4d => 0x4f,
                0x4f => 0x4d,
                0x50 => 0x51,
                0x51 => 0x4e,
                0x52 => 0x49,
                0x53 => 0x4c,
                0x5b => 0xe3,
                0x5c => 0xe7,
                0x5d => 0x65,
                _ => return None,
            });
        }
        Some(match scan_code {
            0x02 => 0x1e,
            0x03 => 0x1f,
            0x04 => 0x20,
            0x05 => 0x21,
            0x06 => 0x22,
            0x07 => 0x23,
            0x08 => 0x24,
            0x09 => 0x25,
            0x0a => 0x26,
            0x0b => 0x27,
            0x0c => 0x2d,
            0x0d => 0x2e,
            0x0e => 0x2a,
            0x0f => 0x2b,
            0x10 => 0x14,
            0x11 => 0x1a,
            0x12 => 0x08,
            0x13 => 0x15,
            0x14 => 0x17,
            0x15 => 0x1c,
            0x16 => 0x18,
            0x17 => 0x0c,
            0x18 => 0x12,
            0x19 => 0x13,
            0x1a => 0x2f,
            0x1b => 0x30,
            0x1c => 0x28,
            0x1d => 0xe0,
            0x1e => 0x04,
            0x1f => 0x16,
            0x20 => 0x07,
            0x21 => 0x09,
            0x22 => 0x0a,
            0x23 => 0x0b,
            0x24 => 0x0d,
            0x25 => 0x0e,
            0x26 => 0x0f,
            0x27 => 0x33,
            0x28 => 0x34,
            0x29 => 0x35,
            0x2a => 0xe1,
            0x2b => 0x31,
            0x2c => 0x1d,
            0x2d => 0x1b,
            0x2e => 0x06,
            0x2f => 0x19,
            0x30 => 0x05,
            0x31 => 0x11,
            0x32 => 0x10,
            0x33 => 0x36,
            0x34 => 0x37,
            0x35 => 0x38,
            0x36 => 0xe5,
            0x37 => 0x55, // keypad * (PrintScreen is extended 0x37)
            0x38 => 0xe2,
            0x39 => 0x2c,
            0x3a => 0x39,
            0x3b..=0x44 => 0x3a + (scan_code - 0x3b),
            0x45 => 0x53,
            0x46 => 0x47,
            0x56 => 0x64, // ISO "<>|" extra key (VK_OEM_102), HID Non-US backslash
            0x57 => 0x44,
            0x58 => 0x45,
            _ => return None,
        })
    }

    /// Pick the USB HID usage for a low-level keyboard-hook transition.
    /// Pause and the F-row media VKs must win before the scan-code table:
    /// vendor media keys reuse colliding scan codes (e.g. volume-down with
    /// scan 0x2E, which is the letter C), and Pause reaches the hook with
    /// NumLock's 0x45 scan code. The mapping is deterministic for press and
    /// release, so a hold can never strand under one usage or release under
    /// another.
    fn hook_key_usage(vk: u16, scan_code: u16, extended: bool) -> Option<u16> {
        match vk {
            0x13 | 0xAD | 0xAE | 0xAF => {
                hid_from_vk(vk).or_else(|| hid_from_scan_code(scan_code, extended))
            }
            _ => hid_from_scan_code(scan_code, extended).or_else(|| hid_from_vk(vk)),
        }
    }

    fn hid_from_vk(vk: u16) -> Option<u16> {
        Some(match vk {
            0x41..=0x5a => 0x04 + (vk - 0x41),
            0x31..=0x39 => 0x1e + (vk - 0x31),
            0x30 => 0x27,
            0x0d => 0x28,
            0x1b => 0x29,
            0x08 => 0x2a,
            0x09 => 0x2b,
            0x20 => 0x2c,
            0xba => 0x33,
            0xde => 0x34,
            0xc0 => 0x35,
            0xdc => 0x31,
            0xbb => 0x2e,
            0xbd => 0x2d,
            0xbc => 0x36,
            0xbe => 0x37,
            0xbf => 0x38,
            0x14 => 0x39,
            0x13 => 0x48,
            0x90 => 0x53,
            0x2c => 0x46,
            0x60 => 0x62,
            0x61..=0x69 => 0x59 + (vk - 0x61),
            0x6a => 0x55,
            0x6b => 0x57,
            0x6d => 0x56,
            0x6e => 0x63,
            0x6f => 0x54,
            0x70..=0x7b => 0x3a + (vk - 0x70),
            0x7c..=0x87 => 0x68 + (vk - 0x7c),
            0x25 => 0x50,
            0x26 => 0x52,
            0x27 => 0x4f,
            0x28 => 0x51,
            0xa0 => 0xe1,
            0xa1 => 0xe5,
            0xa2 => 0xe0,
            0xa3 => 0xe4,
            0xa4 => 0xe2,
            0xa5 => 0xe6,
            0x5b => 0xe3,
            0x5c => 0xe7,
            0x5d => 0x65,
            0xe2 => 0x64, // VK_OEM_102: ISO "<>|" key, HID Non-US backslash
            // F-row media keys: captured as virtual keys (they carry no
            // useful scan code) and injected back as VK on the peer — the
            // VK -> HID -> VK round trip mirrors key_virtual_key.
            0xAD => 0x7f, // VK_VOLUME_MUTE
            0xAE => 0x81, // VK_VOLUME_DOWN
            0xAF => 0x80, // VK_VOLUME_UP
            _ => return None,
        })
    }

    #[cfg(test)]
    mod tests {
        use super::{hid_from_scan_code, hid_from_vk, hook_key_usage};
        use crate::capture::win32_hooks::consumer_to_hid;

        #[test]
        fn scroll_shield_covers_the_screen_and_lifts() {
            use super::{
                scroll_guard_pixel, GetCursorPos, WindowFromPoint, GUARD_PIXEL, GUARD_SHIELD, POINT,
            };
            use std::sync::atomic::Ordering;
            // Parking centers the cursor for exact motion sampling; save
            // and restore it so running tests never strands the user's
            // pointer in the middle of the screen.
            let mut saved = POINT::default();
            // SAFETY: plain Win32 queries on the test's own desktop.
            unsafe {
                GetCursorPos(&mut saved).unwrap();
                // A live TheKVM drive in another process owns a full-screen
                // shield too, and its topmost window would shadow ours. Skip
                // instead of reporting a false failure while the KVM is in
                // use.
                let under = WindowFromPoint(saved);
                if !under.0.is_null() {
                    let mut name = [0u16; 64];
                    let len =
                        windows::Win32::UI::WindowsAndMessaging::GetClassNameW(under, &mut name);
                    let class = String::from_utf16_lossy(&name[..len.max(0) as usize]);
                    if class == "TheKvmGuard" {
                        return;
                    }
                }
            }
            // No interactive desktop (headless CI): nothing to verify.
            if !scroll_guard_pixel(true) {
                return;
            }
            let raw = GUARD_PIXEL.load(Ordering::Acquire);
            assert_ne!(raw, 0, "shield hwnd must be published");
            assert!(
                GUARD_SHIELD.load(Ordering::Acquire),
                "full-screen shield expected"
            );
            let mut point = POINT::default();
            // SAFETY: plain Win32 queries on the test's own desktop.
            unsafe {
                GetCursorPos(&mut point).unwrap();
                let under = WindowFromPoint(point);
                assert_eq!(
                    under.0 as isize, raw,
                    "the shield must be the topmost window under the cursor"
                );
            }
            // Force the lift: a parallel test may have armed the shield
            // hold (600ms deferral), which would defer this destroy.
            super::SHIELD_HOLD_UNTIL_MS.store(0, Ordering::Release);
            super::SHIELD_FORCE_DESTROY.store(true, Ordering::Release);
            assert!(scroll_guard_pixel(false));
            assert_eq!(GUARD_PIXEL.load(Ordering::Acquire), 0);
            assert!(!GUARD_SHIELD.load(Ordering::Acquire));
            // SAFETY: restore the pointer the parking moved.
            unsafe {
                let _ = super::SetCursorPos(saved.x, saved.y);
            }
        }

        #[test]
        fn parked_sampling_arithmetic_and_bogus_zone() {
            use super::{is_bogus_delta, parked_delta};
            // At home: nothing to forward.
            assert_eq!(parked_delta((100, 200), (100, 200)), None);
            // Any direction, including the negative half-space of a
            // multi-monitor desktop: exact displacement, never clamped.
            assert_eq!(parked_delta((105, 197), (100, 200)), Some((5, -3)));
            assert_eq!(parked_delta((-40, 10), (100, 200)), Some((-140, -190)));
            // Extreme values saturate instead of panicking.
            assert_eq!(
                parked_delta((i32::MAX, i32::MIN), (i32::MIN, i32::MAX)),
                Some((i32::MAX, i32::MIN))
            );
            // A real fling on a 1536x960 desktop stays.
            assert!(!is_bogus_delta(400, -220, 1536, 960));
            // Half-desktop jumps are warp races, not motion.
            assert!(is_bogus_delta(760, 0, 1536, 960));
            assert!(is_bogus_delta(0, -480, 1536, 960));
            // Degenerate dims never reject every delta.
            assert!(!is_bogus_delta(1, 1, 0, 0));
        }

        #[test]
        fn banked_delta_preserves_slow_motion_at_125_percent() {
            use super::banked_physical_delta;
            // 125% DPI: each report creeps 1 physical px from the
            // re-parked home. Independent conversion truncates every
            // one to 0 (the cursor never moves); banking must emit
            // exactly 4 logical px over 5 reports (5*96/120) and keep
            // the remainder bounded.
            let mut bank = (0i64, 0i64);
            let mut total = 0;
            for _ in 0..5 {
                let (dx, _) = banked_physical_delta(1, 0, 120, &mut bank);
                total += dx;
            }
            assert_eq!(total, 4);
            assert!(bank.0.abs() < 120);
            // Reversal spends the bank symmetrically, no phantom jump.
            let mut bank = (0i64, 0i64);
            let mut total = 0;
            for _ in 0..5 {
                let (dx, _) = banked_physical_delta(-1, 0, 120, &mut bank);
                total += dx;
            }
            assert_eq!(total, -4);
            // 100% is the identity and clears the bank.
            let mut bank = (7i64, -3i64);
            assert_eq!(banked_physical_delta(3, -2, 96, &mut bank), (3, -2));
            assert_eq!(bank, (0, 0));
        }

        #[test]
        fn physical_hook_points_scale_into_daemon_logical_space() {
            use super::{physical_to_logical, scale_point_to_logical};
            // The live bug: a 1920-physical / 1536-logical primary (125%)
            // delivered hook points in physical px, so a park at logical
            // (768,480) read a phantom (+96,+120) from a physical (864,600)
            // point (here 864->691, 600->480: exactly the park again).
            assert_eq!(scale_point_to_logical((864, 600), 120), (691, 480));
            assert_eq!(scale_point_to_logical((768, 480), 120), (614, 384));
            // 100% is the identity on every platform.
            assert_eq!(scale_point_to_logical((864, 600), 96), (864, 600));
            assert_eq!(scale_point_to_logical((-40, -90), 96), (-40, -90));
            // 150% scales and never panics on the extremes.
            assert_eq!(scale_point_to_logical((600, 300), 144), (400, 200));
            assert_eq!(
                physical_to_logical((0, 0)),
                (0, 0),
                "origin is fixed at any scale"
            );
        }

        #[test]
        fn relayed_helper_truth_reads_back_through_the_router_queries() {
            use super::{note_external_census, note_external_echo, note_park_hint};
            // Echo relay: the count is cumulative, so it only ever grows
            // the reported signal (auto-yield baselines snapshot it).
            note_external_echo(41);
            assert_eq!(super::inbound_echo_count(), 41);
            note_external_echo(7);
            assert_eq!(
                super::inbound_echo_count(),
                41,
                "a stale relay must never rewind the signal"
            );
            // Park hint relay lands in the same one-shot slot the
            // guard-pixel teardown publishes in-process.
            note_park_hint((768, 480));
            assert_eq!(super::take_park_hint(), Some((768, 480)));
            assert_eq!(super::take_park_hint(), None, "the hint is consumed once");
            // Census relay replaces the (zero, in helper mode) local counters.
            note_external_census((1, 2, 3, 4, 5, 6, 7));
            assert_eq!(super::census(), (1, 2, 3, 4, 5, 6, 7));
        }

        #[test]
        fn driving_cursor_is_created_once_and_cached() {
            use super::driving_cursor;
            let first = driving_cursor();
            if first.0.is_null() {
                // No window station (headless CI): nothing to prove here.
                return;
            }
            // Same handle on every call: the transparent cursor is
            // created once per process and reused for every drive.
            assert_eq!(driving_cursor().0, first.0);
        }

        #[test]
        #[ignore = "live: parks and moves the real cursor"]
        fn live_slow_tick_forwards_motion_before_gluing() {
            use super::{
                park_point, sample_parked_motion, scroll_guard_pixel, set_exclusive, slow_glue_tick,
            };
            use windows::Win32::Foundation::POINT;
            use windows::Win32::UI::WindowsAndMessaging::{GetCursorPos, SetCursorPos};
            let mut saved = POINT::default();
            let have_saved = unsafe { GetCursorPos(&mut saved) }.is_ok();
            set_exclusive(true);
            assert!(
                scroll_guard_pixel(true),
                "guard pixel/shield must be created"
            );
            let park = park_point().expect("park point set by the guard");
            // An escape the hook missed must become forwarded motion. The
            // old slow tick warped it away unseen: a live drive captured
            // zero motion for 92 seconds while it ran at capture-loop rate.
            unsafe {
                let _ = SetCursorPos(park.x + 6, park.y + 3);
            }
            assert_eq!(
                sample_parked_motion("slow"),
                Some((6, 3)),
                "the accelerated offset must be sampled, not erased"
            );
            // Subsequent ticks see a home cursor and forward nothing.
            slow_glue_tick();
            let mut after = POINT::default();
            unsafe {
                let _ = GetCursorPos(&mut after);
            }
            assert_eq!((after.x, after.y), (park.x, park.y));
            assert_eq!(sample_parked_motion("slow"), None);
            set_exclusive(false);
            let _ = scroll_guard_pixel(false);
            if have_saved {
                unsafe {
                    let _ = SetCursorPos(saved.x, saved.y);
                }
            }
        }

        #[test]
        fn fresh_arm_wins_over_the_release_latch() {
            use super::{
                force_release_local_input, set_exclusive, BLOCK_LOCAL, SUPPRESSION_FORCE_RELEASE,
            };
            use std::sync::atomic::Ordering;
            // A release latches: the emergency release must keep local
            // input free even though the capture loop's shared exclusive
            // flag may still say true for a beat.
            set_exclusive(true);
            assert!(BLOCK_LOCAL.load(Ordering::Acquire));
            assert!(!SUPPRESSION_FORCE_RELEASE.load(Ordering::Acquire));
            force_release_local_input();
            assert!(!BLOCK_LOCAL.load(Ordering::Acquire));
            assert!(SUPPRESSION_FORCE_RELEASE.load(Ordering::Acquire));
            // A fresh drive clears the latch and re-arms both layers.
            set_exclusive(true);
            assert!(BLOCK_LOCAL.load(Ordering::Acquire));
            assert!(!SUPPRESSION_FORCE_RELEASE.load(Ordering::Acquire));
            set_exclusive(false);
            assert!(!BLOCK_LOCAL.load(Ordering::Acquire));
            assert!(SUPPRESSION_FORCE_RELEASE.load(Ordering::Acquire));
        }

        #[test]
        fn distinguishes_keypad_enter_and_numeric_keypad_vk_codes() {
            assert_eq!(hid_from_scan_code(0x1c, true), Some(0x58));
            assert_eq!(hid_from_scan_code(0x35, true), Some(0x54));
            assert_eq!(hid_from_scan_code(0x37, false), Some(0x55)); // keypad multiply
            assert_eq!(hid_from_scan_code(0x37, true), Some(0x46)); // print screen
            assert_eq!(hid_from_vk(0x61), Some(0x59)); // keypad 1
            assert_eq!(hid_from_vk(0x60), Some(0x62)); // keypad 0
            assert_eq!(hid_from_vk(0x6a), Some(0x55)); // keypad multiply
            assert_eq!(hid_from_vk(0x87), Some(0x73)); // F24
            assert_eq!(hid_from_vk(0x5d), Some(0x65)); // application
        }

        #[test]
        fn full_letter_rows_and_win_keys_decode_exactly() {
            // (Set 1 scan code, USB HID usage, key) — extended flag matters
            // for the Win keys.
            let pairs: &[(u16, u16, &str)] = &[
                (0x1e, 0x04, "A"),
                (0x30, 0x05, "B"),
                (0x2e, 0x06, "C"),
                (0x20, 0x07, "D"),
                (0x12, 0x08, "E"),
                (0x21, 0x09, "F"),
                (0x22, 0x0a, "G"),
                (0x23, 0x0b, "H"),
                (0x17, 0x0c, "I"),
                (0x24, 0x0d, "J"),
                (0x25, 0x0e, "K"),
                (0x26, 0x0f, "L"),
                (0x32, 0x10, "M"),
                (0x31, 0x11, "N"),
                (0x18, 0x12, "O"),
                (0x19, 0x13, "P"),
                (0x10, 0x14, "Q"),
                (0x13, 0x15, "R"),
                (0x1f, 0x16, "S"),
                (0x14, 0x17, "T"),
                (0x16, 0x18, "U"),
                (0x2f, 0x19, "V"),
                (0x11, 0x1a, "W"),
                (0x2d, 0x1b, "X"),
                (0x15, 0x1c, "Y"),
                (0x2c, 0x1d, "Z"),
                (0x02, 0x1e, "1"),
                (0x0b, 0x27, "0"),
                (0x39, 0x2c, "Space"),
                (0x46, 0x47, "ScrollLock"),
                (0x1d, 0xe0, "LCtrl"),
                (0x2a, 0xe1, "LShift"),
                (0x38, 0xe2, "LAlt"),
            ];
            for (scan, usage, name) in pairs {
                assert_eq!(hid_from_scan_code(*scan, false), Some(*usage), "key {name}");
            }
            assert_eq!(hid_from_scan_code(0x5b, true), Some(0xe3)); // LWin
            assert_eq!(hid_from_scan_code(0x5c, true), Some(0xe7)); // RWin
            assert_eq!(hid_from_scan_code(0x1d, true), Some(0xe4)); // RCtrl
            assert_eq!(hid_from_scan_code(0x38, true), Some(0xe6)); // RAlt
            assert_eq!(hid_from_vk(0x5b), Some(0xe3)); // LWin fallback
            assert_eq!(hid_from_vk(0x5c), Some(0xe7)); // RWin fallback
                                                       // ISO 102nd key "<>|": scan 0x56 / VK_OEM_102 -> HID 0x64, so
                                                       // it crosses Windows->Linux like every other key (the Linux
                                                       // injector already maps HID 0x64 back to evdev 86).
            assert_eq!(hid_from_scan_code(0x56, false), Some(0x64));
            assert_eq!(hid_from_vk(0xe2), Some(0x64));
            // F-row media keys (round trip with key_virtual_key).
            assert_eq!(hid_from_vk(0xAD), Some(0x7f)); // mute
            assert_eq!(hid_from_vk(0xAF), Some(0x80)); // volume up
            assert_eq!(hid_from_vk(0xAE), Some(0x81)); // volume down
        }

        #[test]
        fn hook_usage_prioritizes_pause_and_media_vks_over_colliding_scans() {
            // Pause shares NumLock's scan 0x45; the VK must win.
            assert_eq!(hook_key_usage(0x13, 0x45, false), Some(0x48));
            assert_eq!(hook_key_usage(0x90, 0x45, false), Some(0x53));
            // Media volume-down carries scan 0x2E (the letter C) on many
            // Fn rows; VK priority keeps it a media key on press AND release.
            assert_eq!(hook_key_usage(0xAE, 0x2E, false), Some(0x81));
            assert_eq!(hook_key_usage(0xAF, 0x30, false), Some(0x80));
            assert_eq!(hook_key_usage(0xAD, 0x20, false), Some(0x7f));
            // Ordinary letters still decode by scan/VK, preserved.
            assert_eq!(hook_key_usage(0x43, 0x2E, false), Some(0x06));
            // PrintScreen is extended 0x37; keypad * is non-extended 0x37.
            assert_eq!(hook_key_usage(0x2C, 0x37, true), Some(0x46));
            assert_eq!(hook_key_usage(0x6A, 0x37, false), Some(0x55));
        }

        #[test]
        fn consumer_media_maps_to_the_same_wire_usages() {
            // Consumer-collection volume keys (headsets, laptop Fn
            // media rows that bypass the LL hook) must land on the
            // identical wire usages as the keyboard-collection path
            // above, or the two hardware kinds drive different keys.
            assert_eq!(consumer_to_hid(0xE2), Some(0x7f)); // mute
            assert_eq!(consumer_to_hid(0xE9), Some(0x80)); // volume up
            assert_eq!(consumer_to_hid(0xEA), Some(0x81)); // volume down
            assert_eq!(consumer_to_hid(0xCD), None); // play/pause: not forwarded
            assert_eq!(consumer_to_hid(0x00), None);
        }
    }
}

#[cfg(not(any(target_os = "linux", target_os = "freebsd", target_os = "windows")))]
pub use null_backend::NullCapture as DefaultCapture;

#[cfg(not(any(target_os = "linux", target_os = "freebsd", target_os = "windows")))]
mod null_backend {
    use super::{CaptureBackend, InputEvent, PlatformError};

    pub struct NullCapture;

    impl NullCapture {
        pub fn create() -> Result<Self, PlatformError> {
            Ok(Self)
        }
    }

    impl CaptureBackend for NullCapture {
        fn next_event(
            &mut self,
            stop: &AtomicBool,
            _exclusive: &AtomicBool,
            _release: &AtomicBool,
        ) -> Result<InputEvent, PlatformError> {
            while !stop.load(std::sync::atomic::Ordering::Acquire) {
                std::thread::sleep(std::time::Duration::from_millis(100));
            }
            Err(PlatformError::Capture(
                "no capture backend for this OS".into(),
            ))
        }
    }
}

#[cfg(test)]
mod session_tests {
    use super::{capture_override, classify_wayland_session, parse_capture_override};

    #[test]
    fn wayland_compositors_classify_wayland_x11_sessions_do_not() {
        // Cinnamon on Wayland.
        assert!(classify_wayland_session(Some("wayland-0"), Some("wayland")));
        // Hyprland (wayland-1 socket, wayland session type).
        assert!(classify_wayland_session(Some("wayland-1"), Some("wayland")));
        // Sway / GNOME-variants that only set the socket.
        assert!(classify_wayland_session(Some("wayland-0"), None));
        // Session type alone suffices when the socket var is missing.
        assert!(classify_wayland_session(None, Some("wayland")));
        assert!(classify_wayland_session(None, Some("Wayland")));
        assert!(classify_wayland_session(Some(""), Some("wayland")));
        // XFCE4 / bare Xorg: neither signal present.
        assert!(!classify_wayland_session(None, Some("x11")));
        assert!(!classify_wayland_session(None, None));
        assert!(!classify_wayland_session(Some(""), None));
        assert!(!classify_wayland_session(Some(""), Some("x11")));
    }

    #[test]
    fn capture_override_parses_known_backends_and_ignores_the_rest() {
        use super::CaptureOverride;
        assert_eq!(
            parse_capture_override("evdev"),
            Some(CaptureOverride::Evdev)
        );
        assert_eq!(parse_capture_override("X11"), Some(CaptureOverride::X11));
        assert_eq!(
            parse_capture_override(" wayland "),
            Some(CaptureOverride::Wayland)
        );
        assert_eq!(parse_capture_override("auto"), None);
        assert_eq!(parse_capture_override(""), None);
        assert_eq!(parse_capture_override("hyprland"), None);
        // Unset in the test harness environment; a set-but-unknown value
        // must also read as automatic, never as an error.
        let _ = capture_override;
    }

    #[test]
    fn own_injector_census_splits_grabbed_divert_from_ungrabbed_echo() {
        use super::{own_event_census, OwnEventCensus};
        // Grabbed own-injector arrivals feed the outbound auto-yield
        // divert counter (unchanged round-16 semantics).
        assert_eq!(own_event_census(true), OwnEventCensus::Diverted);
        // Ungrabbed own-injector arrivals are peer echo for native
        // reclaim: they must never enter the divert counter.
        assert_eq!(own_event_census(false), OwnEventCensus::Echo);
        assert_ne!(
            own_event_census(false),
            own_event_census(true),
            "native-reclaim echo and auto-yield divert must stay separate buckets"
        );
    }
}
