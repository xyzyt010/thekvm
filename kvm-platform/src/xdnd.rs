//! Linux XDND drag-source impersonation for the drag bridge
//! receiver end (phase 2d).
//!
//! A bridge drag arrives with files already staged on disk (the
//! data plane in `kvm-daemon::drag`). To land them as a REAL desktop
//! drag, this module plays the XDND source itself: a hidden
//! `XdndAware` window owns the `XDND_SELECTION`, ENTER/POSITION
//! messages track the (injected) pointer across targets, the
//! physical button release observed via `QueryPointer` becomes
//! XDND_DROP, and SelectionRequests for `text/uri-list` are answered
//! with the staged files. Targets (Thunar/Nautilus/…) then perform
//! the copy exactly as for a local drag.
//!
//! Everything is fail-closed and self-terminating: cancel flag,
//! 120s hard cap, no button seen → idle exit, window destroyed on
//! exit (releasing the selection). The driver side keeps the
//! half-open state machine honest via the phase-1 timeouts.

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicI32, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

/// XDND protocol version announced in XdndAware / ENTER.
const XDND_VERSION: u32 = 5;
/// X11 Button1Mask bit in QueryPointer state masks.
const BUTTON1_MASK: u16 = 0x100;
/// Hard cap on one impersonated drag (the bridge session timeout
/// cancels long before this; the cap only bounds a wedged thread).
const MAX_DRAG: Duration = Duration::from_secs(120);
/// After DROP, serve SelectionRequests until FINISHED or this long.
const DROP_SERVE: Duration = Duration::from_secs(3);
/// No button-down seen within this window: the release already
/// raced ahead of staging — end inertly instead of dangling.
/// Generous because staging a large payload can take seconds while
/// the user holds the button still (button-down is visible on the
/// first poll in that case, so this only bounds the release race).
const ARM_WINDOW: Duration = Duration::from_secs(20);

/// Handle to a running XDND impersonation thread (mirrors the OLE
/// `DragLoop` surface the Windows receiver uses).
pub struct XdndDrag {
    cancel: Arc<AtomicBool>,
    effect: Arc<AtomicI32>,
    handle: Option<std::thread::JoinHandle<i32>>,
}

impl XdndDrag {
    pub fn is_finished(&self) -> bool {
        self.handle.as_ref().is_some_and(|h| h.is_finished())
    }

    pub fn request_cancel(&self) {
        self.cancel.store(true, Ordering::Relaxed);
    }

    /// Final effect once finished (1 = target reported the drop
    /// performed via XDND_FINISHED, 0 otherwise). Live value 0.
    pub fn effect(&self) -> i32 {
        self.effect.load(Ordering::Relaxed)
    }

    pub fn join(mut self) -> i32 {
        match self.handle.take() {
            Some(h) => h.join().unwrap_or(0),
            None => self.effect.load(Ordering::Relaxed),
        }
    }
}

/// Atoms the impersonation needs, interned once at spawn.
#[derive(Clone, Copy)]
struct Atoms {
    xdnd_aware: u32,
    xdnd_enter: u32,
    xdnd_leave: u32,
    xdnd_position: u32,
    xdnd_drop: u32,
    xdnd_finished: u32,
    xdnd_status: u32,
    xdnd_selection: u32,
    xdnd_type_list: u32,
    xdnd_action_list: u32,
    xdnd_action_copy: u32,
    xdnd_action_move: u32,
    xdnd_action_link: u32,
    uri_list: u32,
    gnome_copied: u32,
    targets: u32,
    timestamp_atom: u32,
    utf8_string: u32,
    string_atom: u32,
}

/// Build the `text/uri-list` payload for staged paths (one
/// percent-encoded `file://` URI per line, CRLF terminated — the
/// shape `clipboard.rs` already serves file managers).
pub fn uri_list_payload(paths: &[PathBuf]) -> Vec<u8> {
    let mut out = Vec::new();
    for path in paths {
        out.extend_from_slice(b"file://");
        out.extend_from_slice(crate::clipboard::file_uri_encode(path).as_bytes());
        out.extend_from_slice(b"\r\n");
    }
    out
}

/// ENTER message words: version in the top byte of l[1], more-types
/// flag clear (our single type rides in l[2]).
fn enter_words(source: u32, uri_list_atom: u32) -> [u32; 5] {
    [
        source,
        XDND_VERSION << 24,
        uri_list_atom,
        0,
        0,
    ]
}

/// POSITION message words — layout verified against a real GTK
/// (Thunar) source by the sniff probe in this module's tests:
/// `[source, 0, (x_root<<16)|y_root, timestamp, action]`.
fn position_words(source: u32, timestamp: u32, x: i32, y: i32, action_copy: u32) -> [u32; 5] {
    let packed = ((x as u32 & 0xFFFF) << 16) | (y as u32 & 0xFFFF);
    [source, 0, packed, timestamp, action_copy]
}

/// DROP message words — same ground truth: `[source, 0, timestamp, 0, 0]`.
fn drop_words(source: u32, timestamp: u32) -> [u32; 5] {
    [source, 0, timestamp, 0, 0]
}

/// CLOCK_MONOTONIC milliseconds (since boot). X server timestamps
/// share that epoch family (server start shortly after boot), so a
/// measured offset aligns the two clocks — see `server_time_offset`.
fn monotonic_ms() -> u32 {
    let mut ts = libc::timespec {
        tv_sec: 0,
        tv_nsec: 0,
    };
    let rc = unsafe { libc::clock_gettime(libc::CLOCK_MONOTONIC, &mut ts) };
    if rc != 0 {
        return 0;
    }
    ((ts.tv_sec as u64).wrapping_mul(1000) + (ts.tv_nsec as u64) / 1_000_000) as u32
}

/// XDND timestamp: server-domain milliseconds. Targets compare our
/// POSITION/DROP timestamps against their own last-event server
/// time and reject anything that looks stale — epoch-ms stamps
/// wrap arbitrarily against the server counter and got live drops
/// refused (STATUS accept=0), so the offset is measured live from
/// a PropertyNotify event's server timestamp at spawn.
fn server_timestamp(offset: u32) -> u32 {
    monotonic_ms().wrapping_add(offset)
}

/// Driver-side drag payload (live-probe verified): while a local
/// XDND drag is in progress its source owns `XdndSelection`, and a
/// third-party client may convert `text/uri-list` from it mid-drag —
/// GTK (and Qt) serve the payload to any requestor. Returns the
/// dragged paths, or `None` when no drag is active, the source
/// refuses, or anything times out. Bounded end-to-end (~1s worst
/// case, milliseconds when a drag is live) so the driving loop can
/// call it at the crossing moment without stalling input.
pub fn drag_selection_uris() -> Option<Vec<PathBuf>> {
    use x11rb::connection::Connection;
    use x11rb::protocol::xproto::{ConnectionExt as _, CreateWindowAux, EventMask, PropMode};
    use x11rb::wrapper::ConnectionExt as _;

    let display_owned: String = std::env::var("DISPLAY")
        .ok()
        .filter(|v| !v.is_empty())
        .unwrap_or_else(|| ":0".to_string());
    let (connection, screen) = x11rb::connect(Some(&display_owned)).ok()?;
    let root = connection.setup().roots.get(screen)?.root;
    let intern = |name: &[u8]| -> Option<u32> {
        Some(connection.intern_atom(false, name).ok()?.reply().ok()?.atom)
    };
    let xdnd_selection = intern(b"XdndSelection")?;
    let uri_list = intern(b"text/uri-list")?;
    let gnome_copied = intern(b"x-special/gnome-copied-files")?;
    let prop = intern(b"THEKVM_XDND_DRIVER")?;
    let clock_prop = intern(b"THEKVM_XDND_CLOCK")?;
    let string_atom = intern(b"STRING")?;

    // No live drag → no owner → bail after one round-trip.
    let owner = connection
        .get_selection_owner(xdnd_selection)
        .ok()?
        .reply()
        .ok()?
        .owner;
    if owner == 0 {
        return None;
    }

    let window = connection.generate_id().ok()?;
    connection
        .create_window(
            x11rb::COPY_DEPTH_FROM_PARENT,
            window,
            root,
            10,
            10,
            16,
            16,
            0,
            x11rb::protocol::xproto::WindowClass::INPUT_OUTPUT,
            x11rb::COPY_FROM_PARENT,
            &CreateWindowAux::new().event_mask(EventMask::PROPERTY_CHANGE),
        )
        .ok()?
        .check()
        .ok()?;

    // Server-clock offset for the conversion timestamp (GTK checks
    // it against the drag's event time): same PropertyNotify trick
    // the impersonation thread uses, short budget.
    let mut offset = 0u32;
    let _ = connection.change_property8(PropMode::REPLACE, window, clock_prop, string_atom, &[0]);
    let _ = connection.flush();
    let deadline = Instant::now() + Duration::from_millis(100);
    while Instant::now() < deadline {
        match connection.poll_for_event() {
            Ok(Some(x11rb::protocol::Event::PropertyNotify(event)))
                if event.window == window && event.atom == clock_prop =>
            {
                offset = event.time.wrapping_sub(monotonic_ms());
                break;
            }
            Ok(Some(_)) => {}
            Ok(None) => std::thread::sleep(Duration::from_millis(2)),
            Err(_) => break,
        }
    }

    let result = (|| -> Option<Vec<PathBuf>> {
        // text/uri-list first; fall back to the GNOME copied-files target
        // for sources (Thunar/Nautilus family) that expose only that one.
        for target in selection_target_atoms(uri_list, gnome_copied) {
            let Ok(cookie) = connection.convert_selection(
                window,
                xdnd_selection,
                target,
                prop,
                server_timestamp(offset),
            ) else {
                continue;
            };
            if cookie.check().is_err() {
                continue;
            }
            if connection.flush().is_err() {
                return None;
            }
            let deadline = Instant::now() + Duration::from_millis(500);
            let mut notified = false;
            while Instant::now() < deadline {
                match connection.poll_for_event() {
                    Ok(Some(x11rb::protocol::Event::SelectionNotify(event)))
                        if event.requestor == window
                            && event.selection == xdnd_selection
                            && event.target == target =>
                    {
                        // property == 0 means the owner refused this target;
                        // try the fallback target immediately.
                        notified = event.property != 0;
                        break;
                    }
                    Ok(Some(_)) => {}
                    Ok(None) => std::thread::sleep(Duration::from_millis(5)),
                    Err(_) => return None,
                }
            }
            if !notified {
                continue;
            }
            let Some(reply) = connection
                .get_property(true, window, prop, 0u32, 0, 65536)
                .ok()
                .and_then(|cookie| cookie.reply().ok())
            else {
                continue;
            };
            if reply.format != 8 || reply.value.is_empty() {
                continue;
            }
            let text = String::from_utf8_lossy(&reply.value).into_owned();
            let paths = crate::clipboard::uri_list_paths(&text);
            if !paths.is_empty() {
                return Some(paths);
            }
        }
        None
    })();
    let _ = connection.destroy_window(window);
    result
}

/// Conversion targets to try, in order, when reading a live drag source's
/// `XdndSelection` (text/uri-list, then the GNOME copied-files fallback).
/// Pure for tests.
fn selection_target_atoms(uri_list: u32, gnome_copied: u32) -> [u32; 2] {
    [uri_list, gnome_copied]
}

/// Start an XDND impersonation for `paths` on `display` (None →
/// $DISPLAY, then ":0"). Setup (connect, atoms, window, selection
/// ownership) runs synchronously; `None` means no drag will happen
/// and the caller must not claim acceptance.
pub fn spawn_xdnd_drag(display: Option<&str>, paths: Vec<PathBuf>) -> Option<XdndDrag> {
    use x11rb::connection::Connection;
    use x11rb::protocol::xproto::{ConnectionExt as _, CreateWindowAux, EventMask, PropMode};
    use x11rb::wrapper::ConnectionExt as _;

    let display_owned: String = display.map(str::to_owned).or_else(|| {
        std::env::var("DISPLAY").ok().filter(|v| !v.is_empty())
    }).unwrap_or_else(|| ":0".to_string());
    let (connection, screen) = x11rb::connect(Some(&display_owned)).ok()?;
    let root = connection.setup().roots.get(screen)?.root;

    let intern = |name: &[u8]| -> Option<u32> {
        let cookie = connection.intern_atom(false, name).ok()?;
        let reply = cookie.reply().ok()?;
        Some(reply.atom)
    };
    let atoms = Atoms {
        xdnd_aware: intern(b"XdndAware")?,
        xdnd_enter: intern(b"XdndEnter")?,
        xdnd_leave: intern(b"XdndLeave")?,
        xdnd_position: intern(b"XdndPosition")?,
        xdnd_drop: intern(b"XdndDrop")?,
        xdnd_finished: intern(b"XdndFinished")?,
        xdnd_status: intern(b"XdndStatus")?,
        xdnd_selection: intern(b"XdndSelection")?,
        xdnd_type_list: intern(b"XdndTypeList")?,
        xdnd_action_list: intern(b"XdndActionList")?,
        xdnd_action_copy: intern(b"XdndActionCopy")?,
        xdnd_action_move: intern(b"XdndActionMove")?,
        xdnd_action_link: intern(b"XdndActionLink")?,
        uri_list: intern(b"text/uri-list")?,
        gnome_copied: intern(b"x-special/gnome-copied-files")?,
        targets: intern(b"TARGETS")?,
        timestamp_atom: intern(b"TIMESTAMP")?,
        utf8_string: intern(b"UTF8_STRING")?,
        string_atom: intern(b"STRING")?,
    };

    let window = connection.generate_id().ok()?;
    connection
        .create_window(
            x11rb::COPY_DEPTH_FROM_PARENT,
            window,
            root,
            200,
            200,
            64,
            64,
            0,
            x11rb::protocol::xproto::WindowClass::INPUT_OUTPUT,
            x11rb::COPY_FROM_PARENT,
            &CreateWindowAux::new().event_mask(
                EventMask::STRUCTURE_NOTIFY | EventMask::PROPERTY_CHANGE,
            ),
        )
        .ok()?
        .check()
        .ok()?;
    // Toplevel-normal dressing copied from a real GTK drag-source
    // window (bisecting a Thunar STATUS accept=0 refusal): window
    // type NORMAL, WM_CLASS/WM_NAME, WM_PROTOCOLS, _NET_WM_PID.
    {
        let set32 = |prop: u32, values: &[u32]| {
            let _ = connection
                .change_property32(PropMode::REPLACE, window, prop, 4u32, values)
                .ok()
                .and_then(|c| c.check().ok());
        };
        let set8 = |prop: u32, ty: u32, data: &[u8]| {
            let _ = connection
                .change_property8(PropMode::REPLACE, window, prop, ty, data)
                .ok()
                .and_then(|c| c.check().ok());
        };
        if let Some(a) = intern(b"_NET_WM_WINDOW_TYPE") {
            if let Some(normal) = intern(b"_NET_WM_WINDOW_TYPE_NORMAL") {
                set32(a, &[normal]);
            }
        }
        if let Some(a) = intern(b"WM_PROTOCOLS") {
            let mut values = Vec::new();
            for name in [
                &b"WM_DELETE_WINDOW"[..],
                &b"WM_TAKE_FOCUS"[..],
                &b"_NET_WM_PING"[..],
                &b"_NET_WM_SYNC_REQUEST"[..],
            ] {
                if let Some(atom) = intern(name) {
                    values.push(atom);
                }
            }
            set32(a, &values);
        }
        if let Some(a) = intern(b"_NET_WM_PID") {
            set32(a, &[std::process::id()]);
        }
        if let Some(a) = intern(b"WM_CLASS") {
            set8(a, atoms.string_atom, b"thekvm\0thekvm\0");
        }
        if let Some(a) = intern(b"WM_NAME") {
            set8(a, atoms.string_atom, b"thekvm");
        }
        if let Some(a) = intern(b"_NET_WM_NAME") {
            set8(a, atoms.utf8_string, b"thekvm");
        }
    }
    // XdndAware (XA_ATOM type = 4) so targets recognise us as a
    // drag source window; XdndTypeList advertises the one type.
    connection
        .change_property32(
            PropMode::REPLACE,
            window,
            atoms.xdnd_aware,
            4u32,
            &[XDND_VERSION],
        )
        .ok()?
        .check()
        .ok()?;
    connection
        .change_property32(
            PropMode::REPLACE,
            window,
            atoms.xdnd_type_list,
            4u32,
            &[atoms.uri_list],
        )
        .ok()?
        .check()
        .ok()?;
    // XdndActionList: targets refuse drags whose source advertises
    // no actions (verified: Thunar STATUS accept=0 without it).
    // Offer the full GTK set; POSITION still proposes Copy.
    connection
        .change_property32(
            PropMode::REPLACE,
            window,
            atoms.xdnd_action_list,
            4u32,
            &[
                atoms.xdnd_action_copy,
                atoms.xdnd_action_move,
                atoms.xdnd_action_link,
            ],
        )
        .ok()?
        .check()
        .ok()?;
    // Map the source window: real drag windows are mapped, and some
    // targets ignore ENTER from a never-mapped source.
    connection.map_window(window).ok()?;
    let _ = connection.flush();

    // Measure the X server clock offset (see server_timestamp): a
    // dummy property change echoes back as PropertyNotify carrying
    // the server's current timestamp.
    let clock_offset = {
        let mut offset = 0u32;
        if let Some(prop) = intern(b"THEKVM_XDND_CLOCK") {
            let _ = connection.change_property8(
                PropMode::REPLACE,
                window,
                prop,
                atoms.string_atom,
                &[0],
            );
            let _ = connection.flush();
            let deadline = Instant::now() + Duration::from_millis(250);
            while Instant::now() < deadline {
                match connection.poll_for_event() {
                    Ok(Some(x11rb::protocol::Event::PropertyNotify(event)))
                        if event.window == window && event.atom == prop =>
                    {
                        offset = event
                            .time
                            .wrapping_sub(monotonic_ms());
                        break;
                    }
                    Ok(Some(_)) => {}
                    Ok(None) => std::thread::sleep(Duration::from_millis(5)),
                    Err(_) => break,
                }
            }
        }
        offset
    };
    tracing::debug!(window, clock_offset, "xdnd: source window ready");
    // Own XDND_SELECTION for the drag's lifetime (GTK source shape).
    connection
        .set_selection_owner(window, atoms.xdnd_selection, x11rb::CURRENT_TIME)
        .ok()?
        .check()
        .ok()?;
    let owner = connection
        .get_selection_owner(atoms.xdnd_selection)
        .ok()?
        .reply()
        .ok()?
        .owner;
    if owner != window {
        tracing::warn!(owner, window, "xdnd: selection ownership not acquired; drag not started");
        let _ = connection.destroy_window(window);
        return None;
    }

    let uri_payload = uri_list_payload(&paths);
    let mut gnome_payload = Vec::with_capacity(uri_payload.len() + 5);
    gnome_payload.extend_from_slice(b"copy\n");
    gnome_payload.extend_from_slice(&uri_payload);

    let cancel = Arc::new(AtomicBool::new(false));
    let effect = Arc::new(AtomicI32::new(0));
    let thread_cancel = cancel.clone();
    let thread_effect = effect.clone();
    let handle = std::thread::spawn(move || {
        let result = run_impersonation(
            &connection,
            window,
            root,
            &atoms,
            &uri_payload,
            &gnome_payload,
            &thread_cancel,
            clock_offset,
        );
        thread_effect.store(result, Ordering::Relaxed);
        result
    });
    Some(XdndDrag {
        cancel,
        effect,
        handle: Some(handle),
    })
}

fn send_client_message(
    connection: &x11rb::rust_connection::RustConnection,
    target: u32,
    type_atom: u32,
    words: [u32; 5],
) {
    use x11rb::connection::Connection;
    use x11rb::protocol::xproto::{
        ClientMessageData, ClientMessageEvent, ConnectionExt as _, EventMask,
        CLIENT_MESSAGE_EVENT,
    };
    let event = ClientMessageEvent {
        response_type: CLIENT_MESSAGE_EVENT,
        format: 32,
        sequence: 0,
        window: target,
        type_: type_atom,
        data: ClientMessageData::from(words),
    };
    let raw: [u8; 32] = event.into();
    let _ = connection.send_event(false, target, EventMask::NO_EVENT, raw);
    let _ = connection.flush();
}

fn run_impersonation(
    connection: &x11rb::rust_connection::RustConnection,
    window: u32,
    root: u32,
    atoms: &Atoms,
    uri_payload: &[u8],
    gnome_payload: &[u8],
    cancel: &AtomicBool,
    clock_offset: u32,
) -> i32 {
    use x11rb::connection::Connection;
    use x11rb::protocol::xproto::{ConnectionExt as _, EventMask, PropMode, SelectionNotifyEvent, SELECTION_NOTIFY_EVENT};

    let started = Instant::now();
    let mut aware_cache: HashMap<u32, bool> = HashMap::new();
    let mut current_target: Option<u32> = None;
    let mut last_position_sent: Option<(i32, i32)> = None;
    let mut armed = false;
    let mut was_down = false;
    let mut dropped_at: Option<Instant> = None;
    let mut finished_drop: Option<bool> = None;

    let send_notify = |requestor: u32,
                       selection: u32,
                       target: u32,
                       property: u32,
                       time: u32| {
        let notify = SelectionNotifyEvent {
            response_type: SELECTION_NOTIFY_EVENT,
            sequence: 0,
            time,
            requestor,
            selection,
            target,
            property,
        };
        let raw: [u8; 32] = notify.into();
        let _ = connection.send_event(false, requestor, EventMask::NO_EVENT, raw);
        let _ = connection.flush();
    };

    let serve_selection_request = |event: &x11rb::protocol::xproto::SelectionRequestEvent| {
        // Property fallback: ancient requestors pass property=None;
        // the spec then wants the target atom as the property.
        let property = if event.property == 0 {
            event.target
        } else {
            event.property
        };
        let mut refused = false;
        if event.target == atoms.targets {
            let list = [
                atoms.targets,
                atoms.timestamp_atom,
                atoms.uri_list,
                atoms.gnome_copied,
                atoms.utf8_string,
                atoms.string_atom,
            ];
            let bytes: Vec<u8> = list.iter().flat_map(|a| a.to_le_bytes()).collect();
            let _ = connection.change_property(
                PropMode::REPLACE,
                event.requestor,
                property,
                4u32,
                32,
                list.len() as u32,
                &bytes,
            );
        } else if event.target == atoms.timestamp_atom {
            let bytes = event.time.to_le_bytes();
            let _ = connection.change_property(
                PropMode::REPLACE,
                event.requestor,
                property,
                4u32,
                32,
                1,
                &bytes,
            );
        } else if event.target == atoms.uri_list
            || event.target == atoms.utf8_string
            || event.target == atoms.string_atom
        {
            let _ = connection.change_property(
                PropMode::REPLACE,
                event.requestor,
                property,
                event.target,
                8,
                uri_payload.len() as u32,
                uri_payload,
            );
        } else if event.target == atoms.gnome_copied {
            let _ = connection.change_property(
                PropMode::REPLACE,
                event.requestor,
                property,
                event.target,
                8,
                gnome_payload.len() as u32,
                gnome_payload,
            );
        } else {
            refused = true;
        }
        send_notify(
            event.requestor,
            event.selection,
            event.target,
            if refused { 0 } else { property },
            event.time,
        );
        let _ = connection.flush();
    };

    let mut has_xdnd_aware = |target: u32| -> bool {
        if let Some(cached) = aware_cache.get(&target) {
            return *cached;
        }
        let aware = connection
            .get_property(false, target, atoms.xdnd_aware, 0u32, 0u32, 1u32)
            .ok()
            .and_then(|cookie| cookie.reply().ok())
            .map(|reply| reply.type_ != 0)
            .unwrap_or(false);
        aware_cache.insert(target, aware);
        aware
    };

    // Descend to the deepest window under the pointer (QueryPointer
    // on root only reports the WM frame or an intermediate widget).
    let descend = |mut window: u32| -> u32 {
        for _ in 0..32 {
            if window == 0 {
                return 0;
            }
            match connection
                .query_pointer(window)
                .ok()
                .and_then(|c| c.reply().ok())
            {
                Some(reply) if reply.child != 0 && reply.child != window => {
                    window = reply.child;
                }
                _ => return window,
            }
        }
        window
    };

    // Climb to the HIGHEST XdndAware ancestor (the toplevel client
    // window, just below the WM frame). GTK marks many widget
    // windows aware, but drag-dest dispatch happens at the toplevel:
    // ENTER addressed to an intermediate widget draws a STATUS
    // reject (verified live against Thunar).
    let mut aware_ancestor = |child: u32| -> Option<u32> {
        let mut current = child;
        let mut best: Option<u32> = None;
        for _ in 0..24 {
            if has_xdnd_aware(current) {
                best = Some(current);
            }
            let parent = connection
                .query_tree(current)
                .ok()
                .and_then(|cookie| cookie.reply().ok())
                .map(|reply| reply.parent)
                .unwrap_or(0);
            if parent == 0 || parent == current || parent == root {
                break;
            }
            current = parent;
        }
        best
    };

    let mut outcome = 0i32;
    'drag: loop {
        if cancel.load(Ordering::Relaxed) {
            tracing::info!(window, "xdnd: cancelled by bridge");
            break 'drag;
        }
        if started.elapsed() > MAX_DRAG {
            tracing::warn!(window, "xdnd: hard cap reached; ending impersonation");
            break 'drag;
        }
        if !armed && dropped_at.is_none() && started.elapsed() > ARM_WINDOW {
            tracing::info!(window, "xdnd: no held button seen; ending inertly");
            break 'drag;
        }
        if let Some(at) = dropped_at {
            if finished_drop.is_some() || at.elapsed() > DROP_SERVE {
                break 'drag;
            }
        }

        // Drain events (SelectionRequests must be served promptly —
        // targets block on conversion after DROP).
        loop {
            match connection.poll_for_event() {
                Ok(Some(event)) => match event {
                    x11rb::protocol::Event::SelectionRequest(event) => {
                        if event.selection == atoms.xdnd_selection
                            || event.selection == atoms.uri_list
                            || event.selection == atoms.gnome_copied
                        {
                            serve_selection_request(&event);
                        }
                    }
                    x11rb::protocol::Event::ClientMessage(event) => {
                        if event.type_ == atoms.xdnd_finished {
                            // FINISHED words: [target, flags, action, …]
                            // with bit 0 = drop performed (verified
                            // against Thunar: accepts carry flags=1).
                            let words = event.data.as_data32();
                            finished_drop = Some(words[1] & 1 != 0);
                        }
                        // XDND_STATUS is advisory here (loop-running
                        // is our acceptance claim); ignore content.
                    }
                    _ => {}
                },
                Ok(None) => break,
                Err(_) => break 'drag,
            }
        }

        // Pointer/button truth drives the protocol.
        let pointer = match connection.query_pointer(root) {
            Ok(cookie) => match cookie.reply() {
                Ok(reply) => reply,
                Err(_) => break 'drag,
            },
            Err(_) => break 'drag,
        };
        let down = u16::from(pointer.mask) & BUTTON1_MASK != 0;
        if down {
            armed = true;
        }
        let child = pointer.child;
        let target = if armed && child != 0 && child != window {
            let deep = descend(child);
            if deep == 0 || deep == window {
                None
            } else {
                aware_ancestor(deep)
            }
        } else {
            None
        };
        if target != current_target {
            if let Some(old) = current_target {
                send_client_message(
                    connection,
                    old,
                    atoms.xdnd_leave,
                    [window, 0, 0, 0, 0],
                );
            }
            current_target = target;
            last_position_sent = None;
            if let Some(new) = current_target {
                send_client_message(
                    connection,
                    new,
                    atoms.xdnd_enter,
                    enter_words(window, atoms.uri_list),
                );
            }
        }
        if let Some(current) = current_target {
            let here = (i32::from(pointer.root_x), i32::from(pointer.root_y));
            if dropped_at.is_none() && last_position_sent != Some(here) {
                send_client_message(
                    connection,
                    current,
                    atoms.xdnd_position,
                    position_words(
                        window,
                        server_timestamp(clock_offset),
                        i32::from(pointer.root_x),
                        i32::from(pointer.root_y),
                        atoms.xdnd_action_copy,
                    ),
                );
                last_position_sent = Some(here);
            }
        }
        if armed && was_down && !down && dropped_at.is_none() {
            // Physical release: DROP on the current target (if any),
            // then keep serving selection requests to FINISHED.
            if let Some(current) = current_target {
                send_client_message(
                    connection,
                    current,
                    atoms.xdnd_drop,
                    drop_words(window, server_timestamp(clock_offset)),
                );
            }
            dropped_at = Some(Instant::now());
        }
        was_down = down;
        std::thread::sleep(Duration::from_millis(10));
    }

    if let Some(old) = current_target {
        if dropped_at.is_none() {
            send_client_message(connection, old, atoms.xdnd_leave, [window, 0, 0, 0, 0]);
        }
    }
    if finished_drop == Some(true) {
        outcome = 1;
    }
    // Destroying our window releases the XDND_SELECTION ownership.
    let _ = connection.destroy_window(window);
    let _ = connection.flush();
    outcome
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn uri_payload_lists_each_file_encoded() {
        let payload = uri_list_payload(&[
            PathBuf::from("/tmp/stage/a.txt"),
            PathBuf::from("/tmp/stage/with space.txt"),
        ]);
        assert_eq!(
            payload,
            b"file:///tmp/stage/a.txt\r\nfile:///tmp/stage/with%20space.txt\r\n"
        );
        assert!(uri_list_payload(&[]).is_empty());
    }

    #[test]
    fn enter_and_position_words_follow_the_spec_layout() {
        let enter = enter_words(0x1234, 0xBEEF);
        assert_eq!(enter[0], 0x1234);
        assert_eq!(enter[1], XDND_VERSION << 24);
        assert_eq!(enter[2], 0xBEEF);
        let pos = position_words(0x1234, 777, 640, 480, 0xABCD);
        assert_eq!(pos, [0x1234, 0, (640 << 16) | 480, 777, 0xABCD]);
        let drop = drop_words(0x1234, 888);
        assert_eq!(drop, [0x1234, 0, 888, 0, 0]);
    }

    #[test]
    fn drag_selection_targets_prefer_uri_list_then_gnome_fallback() {
        assert_eq!(selection_target_atoms(11, 22), [11, 22]);
    }

    #[test]
    fn gnome_copied_files_payload_parses_as_uri_list_paths() {
        // GNOME's x-special/gnome-copied-files starts with a copy/cut verb
        // line followed by the same file:// URI list.
        let payload = "copy\nfile:///tmp/stage/a.txt\r\nfile:///tmp/stage/with%20space.txt\r\n";
        let paths = crate::clipboard::uri_list_paths(payload);
        assert_eq!(
            paths,
            vec![
                PathBuf::from("/tmp/stage/a.txt"),
                PathBuf::from("/tmp/stage/with space.txt"),
            ]
        );
    }

    /// Live spec-sniff (manual): act as an XDND *target* window and
    /// log the exact ENTER/POSITION/DROP words a real GTK source
    /// (Thunar) sends. Drive the drag with xdotool during the test's
    /// listen window. Ground truth for the impersonation layouts.
    #[test]
    #[ignore = "live XDND sniff; run explicitly with an xdotool drag"]
    fn live_xdnd_sniff_gtk_source() {
        use x11rb::connection::Connection;
        use x11rb::protocol::xproto::{ConnectionExt as _, CreateWindowAux, EventMask, PropMode};
        use x11rb::wrapper::ConnectionExt as _;
        if std::env::var_os("DISPLAY").is_none() {
            return;
        }
        let (connection, screen) = x11rb::connect(None).expect("sniff X connection");
        let root = connection.setup().roots.get(screen).unwrap().root;
        let intern = |name: &[u8]| -> u32 {
            connection
                .intern_atom(false, name)
                .unwrap()
                .reply()
                .unwrap()
                .atom
        };
        let atoms = Atoms {
            xdnd_aware: intern(b"XdndAware"),
            xdnd_enter: intern(b"XdndEnter"),
            xdnd_leave: intern(b"XdndLeave"),
            xdnd_position: intern(b"XdndPosition"),
            xdnd_drop: intern(b"XdndDrop"),
            xdnd_finished: intern(b"XdndFinished"),
            xdnd_status: intern(b"XdndStatus"),
            xdnd_selection: intern(b"XdndSelection"),
            xdnd_type_list: intern(b"XdndTypeList"),
            xdnd_action_list: intern(b"XdndActionList"),
            xdnd_action_copy: intern(b"XdndActionCopy"),
            xdnd_action_move: intern(b"XdndActionMove"),
            xdnd_action_link: intern(b"XdndActionLink"),
            uri_list: intern(b"text/uri-list"),
            gnome_copied: intern(b"x-special/gnome-copied-files"),
            targets: intern(b"TARGETS"),
            timestamp_atom: intern(b"TIMESTAMP"),
            utf8_string: intern(b"UTF8_STRING"),
            string_atom: intern(b"STRING"),
        };
        let window = connection.generate_id().unwrap();
        connection
            .create_window(
                x11rb::COPY_DEPTH_FROM_PARENT,
                window,
                root,
                1150,
                250,
                240,
                240,
                0,
                x11rb::protocol::xproto::WindowClass::INPUT_OUTPUT,
                x11rb::COPY_FROM_PARENT,
                &CreateWindowAux::new().event_mask(EventMask::STRUCTURE_NOTIFY),
            )
            .unwrap()
            .check()
            .unwrap();
        connection
            .change_property32(PropMode::REPLACE, window, atoms.xdnd_aware, 4u32, &[XDND_VERSION])
            .unwrap()
            .check()
            .unwrap();
        connection.map_window(window).unwrap().check().unwrap();
        connection.flush().unwrap();
        // Raise above the full-screen Brave window: _NET_ACTIVE_WINDOW.
        let active_atom = intern(b"_NET_ACTIVE_WINDOW");
        use x11rb::protocol::xproto::{
            ClientMessageData, ClientMessageEvent, CLIENT_MESSAGE_EVENT,
        };
        let ev = ClientMessageEvent {
            response_type: CLIENT_MESSAGE_EVENT,
            format: 32,
            sequence: 0,
            window: root,
            type_: active_atom,
            data: ClientMessageData::from([1u32, 0, window, 0, 0]),
        };
        let raw: [u8; 32] = ev.into();
        let _ = connection.send_event(false, root, EventMask::SUBSTRUCTURE_REDIRECT, raw);
        let _ = connection.flush();
        eprintln!("SNIFF_READY window={window:#x} at (1150,250) 240x240");
        let deadline = Instant::now() + Duration::from_secs(35);
        let mut saw_drop = false;
        while Instant::now() < deadline {
            match connection.poll_for_event() {
                Ok(Some(x11rb::protocol::Event::ClientMessage(event))) => {
                    let tag = if event.type_ == atoms.xdnd_enter {
                        "ENTER"
                    } else if event.type_ == atoms.xdnd_position {
                        "POSITION"
                    } else if event.type_ == atoms.xdnd_drop {
                        "DROP"
                    } else if event.type_ == atoms.xdnd_leave {
                        "LEAVE"
                    } else {
                        "OTHER"
                    };
                    let w = event.data.as_data32();
                    eprintln!(
                        "SNIFF {tag} type={:#x} win={:#x} words={w:?} (hex {:#x?})",
                        event.type_, event.window, w
                    );
                    if event.type_ == atoms.xdnd_drop {
                        saw_drop = true;
                    }
                    if event.type_ == atoms.xdnd_enter {
                        // Reply STATUS accept so the source proceeds.
                        let src = w[0];
                        let status = ClientMessageEvent {
                            response_type: CLIENT_MESSAGE_EVENT,
                            format: 32,
                            sequence: 0,
                            window: src,
                            type_: atoms.xdnd_status,
                            data: ClientMessageData::from([src, 1, 0, 0, 0]),
                        };
                        let raw: [u8; 32] = status.into();
                        let _ = connection.send_event(false, src, EventMask::NO_EVENT, raw);
                        let _ = connection.flush();
                    }
                    if saw_drop {
                        std::thread::sleep(Duration::from_secs(2));
                        break;
                    }
                }
                Ok(Some(_)) => {}
                Ok(None) => std::thread::sleep(Duration::from_millis(20)),
                Err(e) => {
                    eprintln!("SNIFF poll error: {e}");
                    break;
                }
            }
        }
        eprintln!("SNIFF_DONE saw_drop={saw_drop}");
        let _ = connection.destroy_window(window);
    }

    /// Reverse live probe: impersonate a drag over OUR OWN sniff
    /// target window (accepts, requests the selection after DROP).
    /// Verifies the full impersonation protocol end-to-end without
    /// depending on Thunar's acceptance quirks.
    #[test]
    #[ignore = "live impersonation-vs-sniff probe; run explicitly on X11"]
    fn live_impersonation_against_sniff_target() {
        use x11rb::connection::Connection;
        use x11rb::protocol::xproto::{
            ConnectionExt as _, CreateWindowAux, EventMask, PropMode,
        };
        use x11rb::wrapper::ConnectionExt as _;
        if std::env::var_os("DISPLAY").is_none() {
            return;
        }
        let base = std::env::temp_dir().join(format!("thekvm-xdndrev-{}", std::process::id()));
        let _ = std::fs::create_dir_all(&base);
        let file = base.join("rev.txt");
        std::fs::write(&file, b"rev-content").unwrap();

        let (connection, screen) = x11rb::connect(None).expect("target X connection");
        let root = connection.setup().roots.get(screen).unwrap().root;
        let intern = |name: &[u8]| -> u32 {
            connection
                .intern_atom(false, name)
                .unwrap()
                .reply()
                .unwrap()
                .atom
        };
        let atoms = Atoms {
            xdnd_aware: intern(b"XdndAware"),
            xdnd_enter: intern(b"XdndEnter"),
            xdnd_leave: intern(b"XdndLeave"),
            xdnd_position: intern(b"XdndPosition"),
            xdnd_drop: intern(b"XdndDrop"),
            xdnd_finished: intern(b"XdndFinished"),
            xdnd_status: intern(b"XdndStatus"),
            xdnd_selection: intern(b"XdndSelection"),
            xdnd_type_list: intern(b"XdndTypeList"),
            xdnd_action_list: intern(b"XdndActionList"),
            xdnd_action_copy: intern(b"XdndActionCopy"),
            xdnd_action_move: intern(b"XdndActionMove"),
            xdnd_action_link: intern(b"XdndActionLink"),
            uri_list: intern(b"text/uri-list"),
            gnome_copied: intern(b"x-special/gnome-copied-files"),
            targets: intern(b"TARGETS"),
            timestamp_atom: intern(b"TIMESTAMP"),
            utf8_string: intern(b"UTF8_STRING"),
            string_atom: intern(b"STRING"),
        };
        let target_window = connection.generate_id().unwrap();
        connection
            .create_window(
                x11rb::COPY_DEPTH_FROM_PARENT,
                target_window,
                root,
                900,
                200,
                300,
                300,
                0,
                x11rb::protocol::xproto::WindowClass::INPUT_OUTPUT,
                x11rb::COPY_FROM_PARENT,
                &CreateWindowAux::new().event_mask(EventMask::STRUCTURE_NOTIFY),
            )
            .unwrap()
            .check()
            .unwrap();
        connection
            .change_property32(
                PropMode::REPLACE,
                target_window,
                atoms.xdnd_aware,
                4u32,
                &[XDND_VERSION],
            )
            .unwrap()
            .check()
            .unwrap();
        connection.map_window(target_window).unwrap().check().unwrap();
        connection.flush().unwrap();

        let drag = spawn_xdnd_drag(None, vec![file.clone()]).expect("impersonation spawned");
        // Place + raise the target deterministically (the WM snaps
        // fresh windows to corners): move first, then raise.
        let _ = std::process::Command::new("wmctrl")
            .args([
                "-i",
                "-r",
                &format!("{target_window:#010x}"),
                "-e",
                "0,1100,250,300,300",
            ])
            .status();
        let _ = std::process::Command::new("wmctrl")
            .args(["-i", "-r", &format!("{target_window:#010x}"), "-b", "add,above"])
            .status();
        let _ = std::process::Command::new("wmctrl")
            .args(["-i", "-a", &format!("{target_window:#010x}")])
            .status();
        std::thread::sleep(Duration::from_millis(600));
        use x11rb::protocol::xtest::fake_input;
        let warp = |x: i16, y: i16| {
            let _ = connection.warp_pointer(x11rb::NONE, root, 0, 0, 0, 0, x, y);
            let _ = connection.flush();
        };
        // Target window may have been moved by the WM: read geometry.
        let geom = connection
            .get_geometry(target_window)
            .ok()
            .and_then(|c| c.reply().ok())
            .expect("target geometry");
        let cx = geom.x + (geom.width / 2) as i16;
        let cy = geom.y + (geom.height / 2) as i16;
        eprintln!("reverse: target at ({},{}) {}x{} centre ({cx},{cy})", geom.x, geom.y, geom.width, geom.height);
        warp(cx, cy);
        std::thread::sleep(Duration::from_millis(300));
        fake_input(&connection, 4, 1, 0, root, cx, cy, 0).unwrap().check().unwrap();
        std::thread::sleep(Duration::from_millis(600));
        warp(cx + 40, cy + 30);
        std::thread::sleep(Duration::from_millis(400));
        fake_input(&connection, 5, 1, 0, root, cx + 40, cy + 30, 0).unwrap().check().unwrap();

        // Act as target: STATUS accept on ENTER/POSITION; on DROP,
        // request the uri-list selection from the source window.
        let mut saw: Vec<String> = Vec::new();
        let mut payload: Option<Vec<u8>> = None;
        let mut source_window = 0u32;
        let deadline = Instant::now() + Duration::from_secs(8);
        while Instant::now() < deadline {
            match connection.poll_for_event() {
                Ok(Some(x11rb::protocol::Event::ClientMessage(event))) => {
                    let words = event.data.as_data32();
                    let tag = if event.type_ == atoms.xdnd_enter {
                        "ENTER"
                    } else if event.type_ == atoms.xdnd_position {
                        "POSITION"
                    } else if event.type_ == atoms.xdnd_drop {
                        "DROP"
                    } else if event.type_ == atoms.xdnd_leave {
                        "LEAVE"
                    } else {
                        "OTHER"
                    };
                    saw.push(format!("{tag}:{words:?}"));
                    eprintln!("reverse target: {tag} words={words:?}");
                    if source_window == 0 {
                        source_window = words[0];
                    }
                    if event.type_ == atoms.xdnd_enter || event.type_ == atoms.xdnd_position {
                        let status = x11rb::protocol::xproto::ClientMessageEvent {
                            response_type: x11rb::protocol::xproto::CLIENT_MESSAGE_EVENT,
                            format: 32,
                            sequence: 0,
                            window: source_window,
                            type_: atoms.xdnd_status,
                            data: x11rb::protocol::xproto::ClientMessageData::from([
                                target_window, 1, 0, 0, 0,
                            ]),
                        };
                        let raw: [u8; 32] = status.into();
                        let _ = connection.send_event(false, source_window, EventMask::NO_EVENT, raw);
                        let _ = connection.flush();
                    }
                    if event.type_ == atoms.xdnd_drop {
                        // Request the selection like a real target.
                        use x11rb::protocol::xproto::SelectionRequestEvent;
                        let req = SelectionRequestEvent {
                            response_type: x11rb::protocol::xproto::SELECTION_REQUEST_EVENT,
                            sequence: 0,
                            time: words[2],
                            owner: source_window,
                            requestor: target_window,
                            selection: atoms.xdnd_selection,
                            target: atoms.uri_list,
                            property: atoms.uri_list,
                        };
                        let raw: [u8; 32] = req.into();
                        let _ = connection.send_event(false, source_window, EventMask::NO_EVENT, raw);
                        let _ = connection.flush();
                        // Collect the notify + property.
                        let inner_deadline = Instant::now() + Duration::from_secs(3);
                        while Instant::now() < inner_deadline && payload.is_none() {
                            match connection.poll_for_event() {
                                Ok(Some(x11rb::protocol::Event::SelectionNotify(_))) => {
                                    if let Some(reply) = connection
                                        .get_property(false, target_window, atoms.uri_list, 0u32, 0u32, 4096u32)
                                        .ok()
                                        .and_then(|c| c.reply().ok())
                                    {
                                        payload = Some(reply.value.clone());
                                    }
                                }
                                Ok(Some(_)) => {}
                                Ok(None) => std::thread::sleep(Duration::from_millis(20)),
                                Err(_) => break,
                            }
                        }
                        break;
                    }
                }
                Ok(Some(_)) => {}
                Ok(None) => std::thread::sleep(Duration::from_millis(20)),
                Err(_) => break,
            }
        }
        eprintln!("reverse: saw={saw:?} payload={payload:?} effect={}", drag.effect());
        drag.request_cancel();
        let _ = drag.join();
        let _ = connection.destroy_window(target_window);
        let _ = std::fs::remove_dir_all(&base);
        let payload = payload.expect("selection payload served");
        let text = String::from_utf8_lossy(&payload).into_owned();
        assert!(text.contains("rev.txt"), "payload: {text}");
        assert!(
            saw.iter().any(|s| s.starts_with("DROP:")),
            "target never saw DROP: {saw:?}"
        );
    }

    /// Live probe (manual, on the Mint X11 desktop): impersonate a
    /// drag over a fresh Thunar window, press/move/release with
    /// XTest, and verify Thunar copies the staged file in.
    /// Run: DISPLAY=:0 cargo test -p kvm-platform xdnd -- --ignored --nocapture
    #[test]
    #[ignore = "live Thunar/X11 probe; run explicitly on an interactive X11 desktop"]
    fn live_xdnd_drop_copies_file_into_thunar() {
        use x11rb::connection::Connection;
        use x11rb::protocol::xproto::ConnectionExt as _;
        if std::env::var_os("DISPLAY").is_none() {
            return;
        }
        let base = std::env::temp_dir().join(format!("thekvm-xdnd-{}", std::process::id()));
        let stage = base.join("stage");
        // Unique leaf so the window title search cannot match stale
        // dest windows from earlier runs.
        let dest = base.join(format!("dest{}", std::process::id()));
        let _ = std::fs::create_dir_all(&stage);
        let _ = std::fs::create_dir_all(&dest);
        let file = stage.join("dragme.txt");
        std::fs::write(&file, b"xdnd-live-content").unwrap();

        let drag = spawn_xdnd_drag(None, vec![file.clone()]).expect("xdnd drag spawned");
        let child = std::process::Command::new("thunar")
            .arg(&dest)
            .spawn()
            .expect("thunar spawn");
        std::thread::sleep(Duration::from_secs(3));

        let (connection, screen) = x11rb::connect(None).expect("test X connection");
        let root = connection.setup().roots.get(screen).unwrap().root;
        let intern = |name: &[u8]| -> u32 {
            connection
                .intern_atom(false, name)
                .unwrap()
                .reply()
                .unwrap()
                .atom
        };
        let client_list_atom = intern(b"_NET_CLIENT_LIST");
        let name_atom = intern(b"_NET_WM_NAME");
        let utf8_atom = intern(b"UTF8_STRING");
        // Window readiness is racy: poll the client list for a while,
        // printing every title seen (diagnostics for the probe).
        let mut window: Option<u32> = None;
        let mut geom = (0i16, 0i16, 0u16, 0u16);
        for _attempt in 0..20 {
            let list = connection
                // _NET_CLIENT_LIST carries XA_WINDOW (33), not XA_ATOM.
                .get_property(false, root, client_list_atom, 33u32, 0u32, 64u32)
                .unwrap()
                .reply()
                .unwrap();
            let words: Vec<u32> = list
                .value
                .chunks_exact(4)
                .map(|c| u32::from_ne_bytes(c.try_into().unwrap()))
                .collect();
            let mut titles = Vec::new();
            for win in words {
                let Ok(attrs) = connection
                    .get_geometry(win)
                    .ok()
                    .and_then(|c| c.reply().ok())
                    .ok_or(())
                else {
                    continue;
                };
                let Ok(name_reply) = connection
                    .get_property(false, win, name_atom, utf8_atom, 0u32, 256u32)
                    .ok()
                    .and_then(|c| c.reply().ok())
                    .ok_or(())
                else {
                    continue;
                };
                let title = String::from_utf8_lossy(&name_reply.value).into_owned();
                titles.push(title.clone());
                if title.contains(&format!("dest{}", std::process::id())) {
                    window = Some(win);
                    geom = (attrs.x, attrs.y, attrs.width, attrs.height);
                    break;
                }
            }
            if window.is_some() {
                break;
            }
            eprintln!("thunar search: titles={titles:?}");
            std::thread::sleep(Duration::from_millis(500));
        }
        let win = window.expect("thunar window for dest dir");
        // Raise above every other window and VERIFY the pointer lands
        // on Thunar itself (the desktop has several stacked windows;
        // an unverified raise silently tested the wrong window).
        let (wx, wy, ww, wh) = geom;
        let cx = wx + (ww / 2) as i16;
        let cy = wy + (wh / 2) as i16;
        eprintln!("thunar at ({wx},{wy}) {ww}x{wh}; pointer -> ({cx},{cy})");

        use x11rb::protocol::xtest::fake_input;
        let warp = |x: i16, y: i16| {
            let _ = connection.warp_pointer(x11rb::NONE, root, 0, 0, 0, 0, x, y);
            let _ = connection.flush();
        };
        let pointer_window = |connection: &x11rb::rust_connection::RustConnection| -> u32 {
            connection
                .query_pointer(root)
                .ok()
                .and_then(|c| c.reply().ok())
                .map(|reply| reply.child)
                .unwrap_or(0)
        };
        // Verify stacking through X itself: descend from the pointer
        // to the deepest window, climb to the highest XdndAware
        // ancestor, and require it to be the dest window. Force with
        // ConfigureWindow ABOVE (wmctrl raises raced other windows).
        let aware_atom = intern(b"XdndAware");
        let aware_ancestor_at = |connection: &x11rb::rust_connection::RustConnection| -> Option<u32> {
            let qp = |w: u32| {
                connection
                    .query_pointer(w)
                    .ok()
                    .and_then(|c| c.reply().ok())
            };
            let mut deepest = qp(root)?.child;
            for _ in 0..32 {
                if deepest == 0 {
                    return None;
                }
                match qp(deepest) {
                    Some(reply) if reply.child != 0 && reply.child != deepest => {
                        deepest = reply.child;
                    }
                    _ => break,
                }
            }
            let mut current = deepest;
            let mut best = None;
            for _ in 0..24 {
                let aware = connection
                    .get_property(false, current, aware_atom, 0u32, 0u32, 1u32)
                    .ok()
                    .and_then(|c| c.reply().ok())
                    .map(|r| r.type_ != 0)
                    .unwrap_or(false);
                if aware {
                    best = Some(current);
                }
                let parent = connection
                    .query_tree(current)
                    .ok()
                    .and_then(|c| c.reply().ok())
                    .map(|r| r.parent)
                    .unwrap_or(0);
                if parent == 0 || parent == current || parent == root {
                    break;
                }
                current = parent;
            }
            best
        };
        let mut on_target = false;
        for attempt in 0..10 {
            let _ = std::process::Command::new("wmctrl")
                .args(["-i", "-r", &format!("{win:#010x}"), "-b", "add,above"])
                .status();
            let _ = connection.configure_window(
                win,
                &x11rb::protocol::xproto::ConfigureWindowAux::new()
                    .stack_mode(x11rb::protocol::xproto::StackMode::ABOVE),
            );
            let _ = connection.flush();
            std::thread::sleep(Duration::from_millis(400));
            warp(cx, cy);
            std::thread::sleep(Duration::from_millis(300));
            let top = aware_ancestor_at(&connection);
            eprintln!("attempt {attempt}: aware ancestor={top:?} (dest={win})");
            if top == Some(win) {
                on_target = true;
                break;
            }
            let _ = pointer_window(&connection);
        }
        assert!(on_target, "pointer never landed on the dest Thunar window");
        std::thread::sleep(Duration::from_millis(600));
        // ButtonPress=4, ButtonRelease=5; detail 1 = button 1.
        fake_input(&connection, 4, 1, 0, root, cx, cy, 0).unwrap().check().unwrap();
        std::thread::sleep(Duration::from_millis(500));
        warp(cx + 60, cy + 40);
        std::thread::sleep(Duration::from_millis(400));
        fake_input(&connection, 5, 1, 0, root, cx + 60, cy + 40, 0).unwrap().check().unwrap();

        let landed = dest.join("dragme.txt");
        let mut ok = false;
        for _ in 0..30 {
            if landed.is_file() {
                ok = true;
                break;
            }
            std::thread::sleep(Duration::from_millis(200));
        }
        assert!(ok, "thunar did not copy the dropped file into dest");
        assert_eq!(std::fs::read(&landed).unwrap(), b"xdnd-live-content");
        eprintln!("xdnd live drop ok; effect={}", drag.effect());

        drag.request_cancel();
        let _ = drag.join();
        // Close just our Thunar window (WM_DELETE_CLIENT_MESSAGE).
        let protocols = intern(b"WM_PROTOCOLS");
        let delete = intern(b"WM_DELETE_WINDOW");
        use x11rb::protocol::xproto::{
            ClientMessageData, ClientMessageEvent, EventMask, CLIENT_MESSAGE_EVENT,
        };
        let ev = ClientMessageEvent {
            response_type: CLIENT_MESSAGE_EVENT,
            format: 32,
            sequence: 0,
            window: win,
            type_: protocols,
            data: ClientMessageData::from([delete, 0, 0, 0, 0]),
        };
        let raw: [u8; 32] = ev.into();
        let _ = connection.send_event(false, win, EventMask::NO_EVENT, raw);
        let _ = connection.flush();
        drop(child);
        let _ = std::fs::remove_dir_all(&base);
    }

    /// Driver-side probe: during a held local GTK drag (script holds
    /// the button via xdotool), can a third-party client read the drag
    /// payload by owning nothing and converting XDND_SELECTION? This
    /// is what Linux bridge initiation needs at the crossing moment.
    #[test]
    #[ignore = "live XDND driver sniff; run explicitly with a held xdotool drag"]
    fn live_xdnd_driver_sniff() {
        use x11rb::connection::Connection;
        use x11rb::protocol::xproto::{ConnectionExt as _, CreateWindowAux, EventMask, PropMode};
        use x11rb::wrapper::ConnectionExt as _;
        if std::env::var_os("DISPLAY").is_none() {
            return;
        }
        let (connection, screen) = x11rb::connect(None).expect("driver sniff X connection");
        let root = connection.setup().roots.get(screen).unwrap().root;
        let intern = |name: &[u8]| -> u32 {
            connection
                .intern_atom(false, name)
                .unwrap()
                .reply()
                .unwrap()
                .atom
        };
        let xdnd_selection = intern(b"XdndSelection");
        let uri_list = intern(b"text/uri-list");
        let targets = intern(b"TARGETS");
        let prop = intern(b"THEKVM_XDND_DRIVER_PROBE");
        let clock_prop = intern(b"THEKVM_XDND_CLOCK");
        let string_atom = intern(b"STRING");
        let window = connection.generate_id().unwrap();
        connection
            .create_window(
                x11rb::COPY_DEPTH_FROM_PARENT,
                window,
                root,
                10,
                10,
                16,
                16,
                0,
                x11rb::protocol::xproto::WindowClass::INPUT_OUTPUT,
                x11rb::COPY_FROM_PARENT,
                &CreateWindowAux::new().event_mask(EventMask::PROPERTY_CHANGE),
            )
            .unwrap()
            .check()
            .unwrap();
        connection.flush().unwrap();
        // Server-clock offset (same PropertyNotify trick as the thread).
        let mut offset = 0u32;
        let _ = connection.change_property8(PropMode::REPLACE, window, clock_prop, string_atom, &[0]);
        let _ = connection.flush();
        let deadline = Instant::now() + Duration::from_millis(250);
        while Instant::now() < deadline {
            match connection.poll_for_event() {
                Ok(Some(x11rb::protocol::Event::PropertyNotify(event)))
                    if event.window == window && event.atom == clock_prop =>
                {
                    offset = event.time.wrapping_sub(monotonic_ms());
                    break;
                }
                Ok(Some(_)) => {}
                Ok(None) => std::thread::sleep(Duration::from_millis(5)),
                Err(_) => break,
            }
        }
        eprintln!("DRIVER_READY window={window:#x} offset={offset}");
        // Poll for a drag owner to appear (script holds the drag).
        let deadline = Instant::now() + Duration::from_secs(45);
        let mut owner = 0u32;
        while Instant::now() < deadline {
            owner = connection
                .get_selection_owner(xdnd_selection)
                .unwrap()
                .reply()
                .unwrap()
                .owner;
            if owner != 0 {
                break;
            }
            std::thread::sleep(Duration::from_millis(100));
        }
        eprintln!("DRIVER_OWNER owner={owner:#x}");
        if owner == 0 {
            eprintln!("DRIVER_DONE no_owner");
            return;
        }
        for (label, target) in [("uri-list", uri_list), ("TARGETS", targets)] {
            let ts = server_timestamp(offset);
            connection
                .convert_selection(window, xdnd_selection, target, prop, ts)
                .unwrap()
                .check()
                .unwrap();
            connection.flush().unwrap();
            let notify_deadline = Instant::now() + Duration::from_secs(5);
            let mut got: Option<u32> = None;
            while Instant::now() < notify_deadline {
                match connection.poll_for_event() {
                    Ok(Some(x11rb::protocol::Event::SelectionNotify(event))) => {
                        eprintln!(
                            "DRIVER_NOTIFY {label} property={:#x} type={:#x}",
                            event.property, event.target
                        );
                        got = Some(event.property);
                        break;
                    }
                    Ok(Some(_)) => {}
                    Ok(None) => std::thread::sleep(Duration::from_millis(10)),
                    Err(e) => {
                        eprintln!("DRIVER poll error: {e}");
                        break;
                    }
                }
            }
            match got {
                Some(p) if p != 0 => {
                    let reply = connection
                        .get_property(true, window, prop, 0u32, 0, 65536)
                        .unwrap()
                        .reply()
                        .unwrap();
                    let text = String::from_utf8_lossy(&reply.value).into_owned();
                    eprintln!("DRIVER_DATA {label} type={:#x} len={} text={text:?}", reply.type_, text.len());
                }
                _ => eprintln!("DRIVER_DATA {label} refused_or_timeout"),
            }
        }
        eprintln!("DRIVER_DONE");
        let _ = connection.destroy_window(window);
    }

    /// Production-path probe: during a held local GTK drag (script
    /// holds the button via xdotool), `drag_selection_uris()` must
    /// return the dragged paths.
    #[test]
    #[ignore = "live drag_selection_uris probe; run explicitly with a held xdotool drag"]
    fn live_drag_selection_uris_during_drag() {
        if std::env::var_os("DISPLAY").is_none() {
            return;
        }
        eprintln!("URIS_READY");
        let deadline = Instant::now() + Duration::from_secs(45);
        let mut result: Option<Vec<PathBuf>> = None;
        while Instant::now() < deadline {
            if let Some(paths) = drag_selection_uris() {
                result = Some(paths);
                break;
            }
            std::thread::sleep(Duration::from_millis(200));
        }
        eprintln!("URIS_RESULT {result:?}");
        eprintln!("URIS_DONE");
    }
}
