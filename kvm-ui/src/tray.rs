//! System tray icon with a right-click menu (Show, Disconnect, Open
//! logs, Quit).
//!
//! The window close button hides to the tray instead of exiting (see
//! main.rs `on_close_requested`); only the tray Quit fully terminates the
//! app: every link banned/notified, supervised children killed, the
//! UI-spawned user daemon killed, process exit. The installed system
//! service (thekvmd / TheKVM) is never touched — it belongs to the
//! machine, not the app.
//!
//! Platform event dispatch differs and is the whole point of this module:
//! libappindicator (Linux) dispatches menu-item activation INSIDE the
//! GTK/GLib main loop, so Linux must own the TrayIcon and iterate a real
//! GTK loop on one dedicated thread. The Win32 backend delivers clicks and
//! menu commands through the tray window's thread message queue, so
//! Windows pumps the Win32 message loop on that same dedicated thread.
//! Neither platform can rely on the Slint/winit main loop: its queue is a
//! different thread's.
//!
//! Menu events arrive on tray-icon's global receivers; both pumps forward
//! them to the UI over one channel drained by a watcher thread in main.rs,
//! so clicks act immediately instead of waiting for the 1s status poll.
//!
//! Dark menus (Windows): the popup menu is painted by comctl32, and left
//! alone it follows the LIGHT system theme — which clashed with the app's
//! dark window. The tray window is therefore subclassed here and every
//! menu row converted to owner-draw: `#121212` background, white text, a
//! slightly lighter row only under the cursor. Linux AppIndicator menus
//! follow the desktop theme (Mint dark = dark), so nothing is painted
//! there.

use std::sync::mpsc::{channel, Receiver, Sender};
use tray_icon::icon::Icon;
use tray_icon::menu::{menu_event_receiver, Menu, MenuItem};
use tray_icon::{tray_event_receiver, ClickEvent, TrayIcon, TrayIconBuilder};

/// Commands the tray thread delivers to the UI thread.
pub enum TrayCommand {
    Show,
    Disconnect,
    OpenLogs,
    Quit,
}

type MenuIds = (u32, u32, u32, u32);

/// The four tray menu rows, in menu order. Single source of truth for both
/// the menu builder and the Windows owner-draw painter.
const TRAY_MENU_LABELS: [&str; 4] = ["Show TheKVM", "Disconnect", "Open logs", "Quit TheKVM"];
/// Windows owner-draw indexes into the same order.
#[cfg(target_os = "windows")]
const TRAY_LABELS: [&str; 4] = TRAY_MENU_LABELS;
#[cfg(target_os = "windows")]
const MENU_BG_RGB: u32 = 0x0012_1212;
/// Row highlight while the cursor is over an item.
#[cfg(target_os = "windows")]
const MENU_HIGHLIGHT_RGB: u32 = 0x0033_3333;
/// Menu item text colour.
#[cfg(target_os = "windows")]
const MENU_TEXT_RGB: u32 = 0x00ff_ffff;

/// Everything the pump needs, owned by the thread that built the tray so
/// the `!Send` TrayIcon never crosses threads.
struct TrayHandles {
    _tray: TrayIcon,
    show_id: u32,
    disconnect_id: u32,
    logs_id: u32,
    quit_id: u32,
}

impl TrayHandles {
    fn ids(&self) -> MenuIds {
        (self.show_id, self.disconnect_id, self.logs_id, self.quit_id)
    }
}

/// Build the tray icon + menu and pump its events on a dedicated thread.
/// Returns the command channel, or None when no system tray is available
/// (the app keeps working window-only). Never panics out of the UI: a
/// backend that cannot initialize (no GTK display, no watcher) degrades to
/// window-only instead of taking the whole UI down.
pub fn spawn_tray() -> Option<Receiver<TrayCommand>> {
    let (tx, rx) = channel::<TrayCommand>();
    // The tray icon must never exist without being usable: a dead tray is
    // worse than no tray (the window-hide path would strand the app with no
    // way back). Both platform thread bodies report readiness over this
    // channel; if any step fails the caller sees None and keeps the
    // window-only close-to-exit fallback instead of pretending the tray
    // exists.
    let (ready_tx, ready_rx) = std::sync::mpsc::channel::<bool>();

    // Linux: libappindicator's menu activation callbacks are dispatched by
    // the GTK main loop. Creating the tray without iterating that loop
    // leaves a visible but completely inert icon (Show/Disconnect/Quit
    // never arrive), which strands a close-to-tray app with no way back.
    #[cfg(target_os = "linux")]
    {
        std::thread::Builder::new()
            .name("thekvm-tray".into())
            .spawn(move || {
                // GTK must be initialized on, and pumped by, this thread;
                // no other thread touches it afterwards.
                if gtk::init().is_err() {
                    let _ = ready_tx.send(false);
                    return;
                }
                let built = std::panic::catch_unwind(build_tray_handles);
                let Ok(Some(handles)) = built else {
                    let _ = ready_tx.send(false);
                    return;
                };
                let (show_id, disconnect_id, logs_id, quit_id) = handles.ids();
                // The timeout runs inside the very loop that dispatches the
                // menu callbacks, so receiver events are always delivered.
                gtk::glib::timeout_add_local(std::time::Duration::from_millis(50), move || {
                    match drain_events(show_id, disconnect_id, logs_id, quit_id, &tx) {
                        Ok(false) => gtk::glib::Continue(true),
                        Ok(true) | Err(()) => {
                            gtk::main_quit();
                            gtk::glib::Continue(false)
                        }
                    }
                });
                // Owned by this thread for the whole loop; dropping it would
                // remove the icon.
                let _handles = handles;
                let _ = ready_tx.send(true);
                gtk::main();
            })
            .ok()?;
    }

    // Windows delivers tray clicks and menu commands to the hidden tray
    // window's thread queue, so this thread must run the Win32 message
    // loop. Events reach tray-icon's receivers from inside that dispatch;
    // draining after each message forwards them to the UI immediately.
    #[cfg(target_os = "windows")]
    {
        std::thread::Builder::new()
            .name("thekvm-tray".into())
            .spawn(move || {
                let built = std::panic::catch_unwind(build_tray_handles);
                let Ok(Some(handles)) = built else {
                    let _ = ready_tx.send(false);
                    return;
                };
                // Publish the command channel and item ids so raw Win32
                // menu messages can be dispatched without the menu crate
                // (owner-drawn items deliver WM_MENUCOMMAND, which it
                // ignores), then install the dark menu subclass.
                let ids = [
                    handles.show_id,
                    handles.disconnect_id,
                    handles.logs_id,
                    handles.quit_id,
                ];
                tray_bridge::publish(tx.clone(), ids);
                install_windows_dark_menu();
                let (show_id, disconnect_id, logs_id, quit_id) = handles.ids();
                let _handles = handles;
                let _ = ready_tx.send(true);
                let mut msg = windows::Win32::UI::WindowsAndMessaging::MSG::default();
                loop {
                    // Blocks until a tray/queue message arrives; zero CPU
                    // while idle. 0 = WM_QUIT, -1 = error.
                    let ret = unsafe {
                        windows::Win32::UI::WindowsAndMessaging::GetMessageW(&mut msg, None, 0, 0)
                    };
                    if ret.0 <= 0 {
                        return;
                    }
                    unsafe {
                        let _ = windows::Win32::UI::WindowsAndMessaging::TranslateMessage(&msg);
                        windows::Win32::UI::WindowsAndMessaging::DispatchMessageW(&msg);
                    }
                    match drain_events(show_id, disconnect_id, logs_id, quit_id, &tx) {
                        Ok(false) => {}
                        Ok(true) | Err(()) => return,
                    }
                }
            })
            .ok()?;
    }

    // Other backends pump their own message loop; the icon can live on a
    // plain thread that only moves the global events.
    #[cfg(not(any(target_os = "linux", target_os = "windows")))]
    {
        std::thread::Builder::new()
            .name("thekvm-tray".into())
            .spawn(move || {
                let built = std::panic::catch_unwind(build_tray_handles);
                let Ok(Some(handles)) = built else {
                    let _ = ready_tx.send(false);
                    return;
                };
                let _ = ready_tx.send(true);
                loop {
                    let (show_id, disconnect_id, logs_id, quit_id) = handles.ids();
                    match drain_events(show_id, disconnect_id, logs_id, quit_id, &tx) {
                        Ok(quit) => {
                            if quit {
                                return;
                            }
                        }
                        Err(()) => return,
                    }
                    std::thread::sleep(std::time::Duration::from_millis(50));
                }
            })
            .ok()?;
    }

    // Give the tray thread a bounded window to report success. A missing or
    // broken tray must surface as None so the caller never hides the window
    // into a dead tray.
    match ready_rx.recv_timeout(std::time::Duration::from_secs(4)) {
        Ok(true) => Some(rx),
        _ => None,
    }
}

/// Drain both global receivers once. `Ok(true)` means Quit was delivered
/// (the caller must stop pumping); `Err(())` means the UI is gone.
fn drain_events(
    show_id: u32,
    disconnect_id: u32,
    logs_id: u32,
    quit_id: u32,
    tx: &Sender<TrayCommand>,
) -> Result<bool, ()> {
    let menu_rx = menu_event_receiver();
    while let Ok(event) = menu_rx.try_recv() {
        let command = if event.id == show_id {
            Some(TrayCommand::Show)
        } else if event.id == disconnect_id {
            Some(TrayCommand::Disconnect)
        } else if event.id == logs_id {
            Some(TrayCommand::OpenLogs)
        } else if event.id == quit_id {
            Some(TrayCommand::Quit)
        } else {
            None
        };
        if let Some(command) = command {
            let quit = matches!(command, TrayCommand::Quit);
            tx.send(command).map_err(|_| ())?;
            if quit {
                return Ok(true);
            }
        }
    }
    let tray_rx = tray_event_receiver();
    while let Ok(event) = tray_rx.try_recv() {
        // Left-click and double-click both re-show the window (standard tray
        // UX); anything else is ignored.
        if matches!(event.event, ClickEvent::Left | ClickEvent::Double) {
            tx.send(TrayCommand::Show).map_err(|_| ())?;
        }
    }
    Ok(false)
}

/// Menu labels shared by every platform's menu builder (the Windows
/// owner-draw handler indexes the same order).
fn build_tray_handles() -> Option<TrayHandles> {
    let menu = Menu::new();
    let show = MenuItem::new(TRAY_MENU_LABELS[0], true, None);
    let disconnect = MenuItem::new(TRAY_MENU_LABELS[1], true, None);
    let logs = MenuItem::new(TRAY_MENU_LABELS[2], true, None);
    let quit = MenuItem::new(TRAY_MENU_LABELS[3], true, None);
    let show_id = show.id();
    let disconnect_id = disconnect.id();
    let logs_id = logs.id();
    let quit_id = quit.id();
    menu.append_items(&[&show, &disconnect, &logs, &quit]);
    // Canonical logo mark (see build_icon below).
    let icon = build_icon();
    #[cfg_attr(not(target_os = "linux"), allow(unused_mut))]
    let mut builder = TrayIconBuilder::new()
        .with_menu(Box::new(menu))
        .with_tooltip("TheKVM")
        .with_icon(icon);
    // Linux: the appindicator backend publishes the icon as a PNG file
    // (tray-icon-<n>.png) in a temp dir and hands the panel that absolute
    // path as the icon name. The default location is the SAME on every
    // launch ($XDG_RUNTIME_DIR/tao/tray-icon-1.png), so panels that cache
    // icons by name (Xfce's status-notifier plugin) keep showing the logo
    // from the first run even after the artwork in the binary changed. A
    // per-process directory makes the icon name unique per launch, so the
    // panel always loads the current embedded canonical logo fresh.
    #[cfg(target_os = "linux")]
    {
        let dir = std::env::var_os("XDG_RUNTIME_DIR")
            .map(std::path::PathBuf::from)
            .unwrap_or_else(std::env::temp_dir)
            .join(format!("thekvm-tray-{}", std::process::id()));
        builder = builder.with_temp_dir_path(dir);
    }
    let tray = builder.build().ok()?;
    Some(TrayHandles {
        _tray: tray,
        show_id,
        disconnect_id,
        logs_id,
        quit_id,
    })
}

fn build_icon() -> Icon {
    if let Some((rgba, width, height)) = logo_rgba() {
        if let Ok(icon) = Icon::from_rgba(rgba, width, height) {
            return icon;
        }
    }
    // Fallback only if the embedded PNG cannot decode: a solid glyph
    // keeps the menu reachable (an invisible tray icon strands it).
    let solid: Vec<u8> = (0..24 * 24)
        .flat_map(|_| [0x3b, 0x5b, 0xdb, 0xff])
        .collect();
    Icon::from_rgba(solid, 24, 24)
        .unwrap_or_else(|_| unreachable!("solid 24x24 RGBA icon is always valid"))
}

/// The ONE canonical mark, decoded once: the embedded logo PNG derived from
/// packaging/windows/assets/logo.png (same source as the exe ICO, installer,
/// Linux desktop icon and the Android launcher icon). Shared by the tray
/// icon and the native window icon so every surface shows the same artwork.
pub(crate) fn logo_rgba() -> Option<(Vec<u8>, u32, u32)> {
    const LOGO_PNG: &[u8] = include_bytes!("../../packaging/windows/assets/tray-256.png");
    let mut decoder = png::Decoder::new(std::io::Cursor::new(LOGO_PNG));
    decoder.set_transformations(png::Transformations::EXPAND | png::Transformations::STRIP_16);
    let mut reader = decoder.read_info().ok()?;
    let (width, height, color_type, bit_depth) = {
        let info = reader.info();
        (info.width, info.height, info.color_type, info.bit_depth)
    };
    if bit_depth != png::BitDepth::Eight {
        return None;
    }
    let mut buf = vec![0u8; reader.output_buffer_size()];
    let frame = reader.next_frame(&mut buf).ok()?;
    buf.truncate(frame.buffer_size());
    let rgba = match color_type {
        png::ColorType::Rgba => buf,
        png::ColorType::Rgb => {
            let mut out = Vec::with_capacity((width as usize) * (height as usize) * 4);
            for px in buf.chunks_exact(3) {
                out.extend_from_slice(px);
                out.push(0xff);
            }
            out
        }
        _ => return None,
    };
    Some((rgba, width, height))
}

// ---------------------------------------------------------------------------
// Windows: dark owner-draw tray menu + window focus helper
// ---------------------------------------------------------------------------

/// The tray command channel and the menu item ids, published by `spawn_tray`
/// before the subclass is installed so raw Win32 menu messages can be turned
/// into UI commands directly.
#[cfg(target_os = "windows")]
mod tray_bridge {
    use super::TrayCommand;

    pub static CHANNEL: std::sync::OnceLock<std::sync::mpsc::Sender<TrayCommand>> =
        std::sync::OnceLock::new();
    /// (show, disconnect, logs, quit) command ids, in menu order.
    pub static IDS: std::sync::OnceLock<[u32; 4]> = std::sync::OnceLock::new();

    pub fn publish(tx: std::sync::mpsc::Sender<TrayCommand>, ids: [u32; 4]) {
        let _ = CHANNEL.set(tx);
        let _ = IDS.set(ids);
    }

    pub fn command_for_id(id: u32) -> Option<TrayCommand> {
        let ids = IDS.get()?;
        let index = ids.iter().position(|known| *known == id)?;
        Some(match index {
            0 => TrayCommand::Show,
            1 => TrayCommand::Disconnect,
            2 => TrayCommand::OpenLogs,
            _ => TrayCommand::Quit,
        })
    }

    pub fn send(command: TrayCommand) {
        if let Some(tx) = CHANNEL.get() {
            let _ = tx.send(command);
        }
    }
}

/// Observe the main window's minimized/hidden/size state. Used by the
/// repaint guard: winit on Windows never sends an `Occluded` event, so the
/// software renderer keeps its partial-repaint cache across a minimize or
/// tray hide. The next frames then present only the damaged (hovered)
/// rectangle and the rest of the window stays transparent/white. Watching
/// the real Win32 window lets us dirt the whole surface the moment it comes
/// back, regardless of how it was restored.
#[cfg(target_os = "windows")]
pub fn main_window_state() -> Option<(bool, bool, i32, i32)> {
    use windows::Win32::Foundation::{BOOL, HWND, LPARAM, RECT};
    use windows::Win32::UI::WindowsAndMessaging::{
        EnumWindows, GetWindowRect, GetWindowTextLengthW, GetWindowThreadProcessId, IsIconic,
        IsWindowVisible,
    };

    struct Found {
        slot: Option<(bool, bool, i32, i32)>,
    }
    unsafe extern "system" fn enum_proc(hwnd: HWND, param: LPARAM) -> BOOL {
        let found = &mut *(param.0 as *mut Found);
        let mut pid = 0u32;
        let _ = GetWindowThreadProcessId(hwnd, Some(&mut pid));
        if pid != std::process::id() || GetWindowTextLengthW(hwnd) == 0 {
            return true.into();
        }
        let mut rect = RECT::default();
        let _ = GetWindowRect(hwnd, &mut rect);
        found.slot = Some((
            IsIconic(hwnd).as_bool(),
            IsWindowVisible(hwnd).as_bool(),
            rect.right - rect.left,
            rect.bottom - rect.top,
        ));
        false.into()
    }

    let mut found = Found { slot: None };
    unsafe {
        let _ = EnumWindows(Some(enum_proc), LPARAM(&mut found as *mut Found as isize));
    }
    found.slot
}

/// Bring this app's main window to the foreground (tray "Show TheKVM" and
/// left-click). Slint exposes no focus API, so the titled top-level window
/// owned by this process is located and foregrounded directly.
#[cfg(target_os = "windows")]
pub fn focus_main_window() {
    use windows::Win32::Foundation::{BOOL, HWND, LPARAM};
    use windows::Win32::UI::WindowsAndMessaging::{
        BringWindowToTop, EnumWindows, GetWindowTextLengthW, GetWindowThreadProcessId, IsIconic,
        IsWindowVisible, SetForegroundWindow, ShowWindow, SW_RESTORE,
    };

    let target_pid = std::process::id();
    unsafe extern "system" fn enum_proc(hwnd: HWND, param: LPARAM) -> BOOL {
        let target_pid = param.0 as u32;
        let mut window_pid = 0u32;
        GetWindowThreadProcessId(hwnd, Some(&mut window_pid));
        if window_pid != target_pid {
            return true.into();
        }
        // The tray window and hidden helper windows carry no title; the
        // Slint main window does.
        if GetWindowTextLengthW(hwnd) == 0 || !IsWindowVisible(hwnd).as_bool() {
            return true.into();
        }
        if IsIconic(hwnd).as_bool() {
            let _ = ShowWindow(hwnd, SW_RESTORE);
        }
        let _ = BringWindowToTop(hwnd);
        let _ = SetForegroundWindow(hwnd);
        // Stop at the first match: one main window.
        false.into()
    }

    unsafe {
        let _ = EnumWindows(Some(enum_proc), LPARAM(target_pid as isize));
    }
}

#[cfg(target_os = "linux")]
pub fn focus_main_window() {
    // Activate and raise the TheKVM window on X11 (Wayland compositors
    // usually ignore this; the tray menu still brings it forward on X11,
    // which is the platform where "open in the background" was reported).
    use x11rb::connection::Connection;
    use x11rb::protocol::xproto::{self, ConnectionExt as XprotoConnectionExt};
    let Ok((connection, screen_number)) = x11rb::connect(None) else {
        return;
    };
    let Some(root) = connection
        .setup()
        .roots
        .get(screen_number)
        .map(|screen| screen.root)
    else {
        return;
    };
    let intern = |name: &[u8]| -> Option<xproto::Atom> {
        connection
            .intern_atom(false, name)
            .map_err(|_| ())
            .and_then(|cookie| cookie.reply().map_err(|_| ()))
            .map(|reply| reply.atom)
            .ok()
    };
    let Some(atom_net_client_list) = intern(b"_NET_CLIENT_LIST") else {
        return;
    };
    let Some(atom_net_active_window) = intern(b"_NET_ACTIVE_WINDOW") else {
        return;
    };
    let Some(atom_wm_name) = intern(b"_NET_WM_NAME") else {
        return;
    };
    let Some(atom_utf8) = intern(b"UTF8_STRING") else {
        return;
    };
    let reply = match connection
        .get_property(
            false,
            root,
            atom_net_client_list,
            xproto::AtomEnum::WINDOW,
            0,
            u32::MAX,
        )
        .map_err(|_| ())
        .and_then(|cookie| cookie.reply().map_err(|_| ()))
    {
        Ok(reply) => reply,
        Err(_) => return,
    };
    let windows: Vec<xproto::Window> = reply
        .value
        .chunks_exact(4)
        .map(|bytes| u32::from_le_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]) as xproto::Window)
        .collect();
    let mut target = None;
    for hwnd in windows {
        let prop = match connection
            .get_property(false, hwnd, atom_wm_name, atom_utf8, 0, 256)
            .map_err(|_| ())
            .and_then(|cookie| cookie.reply().map_err(|_| ()))
        {
            Ok(reply) => reply,
            Err(_) => continue,
        };
        let title = String::from_utf8_lossy(&prop.value).into_owned();
        if title.starts_with("TheKVM") {
            target = Some(hwnd);
            break;
        }
    }
    let Some(hwnd) = target else { return };

    // A bare _NET_ACTIVE_WINDOW is not enough when another app owns the
    // screen: the window may be unmapped (hide-on-close), and WMs honour
    // focus-stealing prevention against a plain activation. Unmap->map,
    // raise above siblings, clear the hidden state, then activate and take
    // focus explicitly. This is what lets Show win over a fullscreen app.
    let _ = connection.map_window(hwnd);
    let _ = connection.configure_window(
        hwnd,
        &xproto::ConfigureWindowAux::new().stack_mode(xproto::StackMode::ABOVE),
    );

    if let (Some(atom_state), Some(atom_hidden), Some(atom_above)) = (
        intern(b"_NET_WM_STATE"),
        intern(b"_NET_WM_STATE_HIDDEN"),
        intern(b"_NET_WM_STATE_ABOVE"),
    ) {
        // 0 = remove, 1 = add, 2 = toggle.
        for (action, state) in [(0u32, atom_hidden), (1u32, atom_above)] {
            let data: [u32; 5] = [action, state, 0, 2, 0];
            let _ = connection.send_event(
                false,
                root,
                xproto::EventMask::SUBSTRUCTURE_REDIRECT | xproto::EventMask::SUBSTRUCTURE_NOTIFY,
                xproto::ClientMessageEvent {
                    response_type: 33,
                    format: 32,
                    sequence: 0,
                    window: hwnd,
                    type_: atom_state,
                    data: xproto::ClientMessageData::from(data),
                },
            );
        }
    }

    // _NET_ACTIVE_WINDOW message to the root window asks the WM to activate
    // (raise + focus) our window. Source 2 = direct user action.
    let data: [u32; 5] = [2, x11rb::CURRENT_TIME, 0, 0, 0];
    let _ = connection.send_event(
        false,
        root,
        xproto::EventMask::SUBSTRUCTURE_REDIRECT | xproto::EventMask::SUBSTRUCTURE_NOTIFY,
        xproto::ClientMessageEvent {
            response_type: 33, // ClientMessage
            format: 32,
            sequence: 0,
            window: hwnd,
            type_: atom_net_active_window,
            data: xproto::ClientMessageData::from(data),
        },
    );
    let _ = connection.set_input_focus(xproto::InputFocus::POINTER_ROOT, hwnd, x11rb::CURRENT_TIME);
    let _ = connection.flush();
}

/// Subclass ids: the tray-icon window and the popup menu window are two
/// different windows and each needs its own slot.
#[cfg(target_os = "windows")]
const TRAY_SUBCLASS_ID: usize = 0x0BAD_C0DE;
#[cfg(target_os = "windows")]
const MENU_WINDOW_SUBCLASS_ID: usize = 0x0BAD_C1A1;

/// Apply the in-app theme to the native title bar. Slint draws the client
/// area, but Windows paints the caption, and it follows the DWM attribute,
/// not `Theme.dark`: without this a light UI keeps a black title bar.
#[cfg(target_os = "windows")]
pub fn apply_window_theme(dark: bool) {
    use windows::Win32::Foundation::{BOOL, HWND, LPARAM};
    use windows::Win32::Graphics::Dwm::{
        DwmSetWindowAttribute, DWMWA_CAPTION_COLOR, DWMWA_TEXT_COLOR, DWMWA_USE_IMMERSIVE_DARK_MODE,
    };
    use windows::Win32::UI::WindowsAndMessaging::{
        EnumWindows, GetWindowTextLengthW, GetWindowThreadProcessId, IsWindowVisible,
    };

    unsafe extern "system" fn enum_proc(hwnd: HWND, param: LPARAM) -> BOOL {
        let mut pid = 0u32;
        let _ = unsafe { GetWindowThreadProcessId(hwnd, Some(&mut pid)) };
        if pid != std::process::id() {
            return true.into();
        }
        if unsafe { GetWindowTextLengthW(hwnd) } == 0 || !unsafe { IsWindowVisible(hwnd) }.as_bool()
        {
            return true.into();
        }
        let slot = unsafe { &mut *(param.0 as *mut Option<HWND>) };
        if slot.is_none() {
            *slot = Some(hwnd);
        }
        false.into()
    }

    let mut found: Option<HWND> = None;
    unsafe {
        let _ = EnumWindows(Some(enum_proc), LPARAM(&mut found as *mut _ as isize));
    }
    let Some(hwnd) = found else {
        return;
    };
    // COLORREF is 0x00BBGGRR.
    let (caption, text) = if dark {
        (0x001c_1c1c_u32, 0x00f6_f4f3_u32)
    } else {
        (0x00f7_f5f4_u32, 0x000a_0a0a_u32)
    };
    let dark_flag: BOOL = dark.into();
    unsafe {
        let _ = DwmSetWindowAttribute(
            hwnd,
            DWMWA_USE_IMMERSIVE_DARK_MODE,
            &dark_flag as *const _ as *const _,
            std::mem::size_of::<BOOL>() as u32,
        );
        let _ = DwmSetWindowAttribute(
            hwnd,
            DWMWA_CAPTION_COLOR,
            &caption as *const _ as *const _,
            std::mem::size_of::<u32>() as u32,
        );
        let _ = DwmSetWindowAttribute(
            hwnd,
            DWMWA_TEXT_COLOR,
            &text as *const _ as *const _,
            std::mem::size_of::<u32>() as u32,
        );
    }
}

#[cfg(not(target_os = "windows"))]
pub fn apply_window_theme(_dark: bool) {}

/// Locate the live tray window (tray-icon creates a hidden window with the
/// class name `tray_icon_app`) and install the dark menu subclass on it.
/// Called from the tray thread after the tray is built. The enumeration is
/// PID-filtered: bare `FindWindowW("tray_icon_app")` would hand our subclass
/// to *any* muda/tray-icon app sharing the desktop, and that other app would
/// then paint our dark menu (and swallow our menu commands) instead of
/// ours.
#[cfg(target_os = "windows")]
fn install_windows_dark_menu() {
    use windows::Win32::Foundation::HWND;
    use windows::Win32::UI::WindowsAndMessaging::EnumWindows;

    fn pid_of(hwnd: HWND) -> u32 {
        let mut pid = 0u32;
        let _ = unsafe {
            windows::Win32::UI::WindowsAndMessaging::GetWindowThreadProcessId(hwnd, Some(&mut pid))
        };
        pid
    }

    unsafe extern "system" fn enum_proc(
        hwnd: HWND,
        param: windows::Win32::Foundation::LPARAM,
    ) -> windows::Win32::Foundation::BOOL {
        use windows::Win32::UI::WindowsAndMessaging::GetClassNameW;
        if pid_of(hwnd) != std::process::id() {
            return true.into();
        }
        let mut class = [0u16; 64];
        let len = unsafe { GetClassNameW(hwnd, &mut class) };
        let name = String::from_utf16_lossy(&class[..len as usize]);
        if name == "tray_icon_app" {
            let slot = &mut *(param.0 as *mut Option<HWND>);
            if slot.is_none() {
                *slot = Some(hwnd);
            }
            return false.into();
        }
        true.into()
    }

    let mut found: Option<HWND> = None;
    unsafe {
        let _ = EnumWindows(
            Some(enum_proc),
            windows::Win32::Foundation::LPARAM(&mut found as *mut _ as isize),
        );
    }
    let Some(hwnd) = found else {
        crate::ui_log("tray: tray window not found for this process; dark menu not installed");
        return;
    };
    unsafe {
        set_dark_theme_globals(hwnd);
        let proc: windows::Win32::UI::Shell::SUBCLASSPROC = Some(tray_menu_subclass_proc);
        let _ = windows::Win32::UI::Shell::SetWindowSubclass(hwnd, proc, TRAY_SUBCLASS_ID, 0);
    }
}

/// Ask comctl32/DWM to treat this window (and the process) as dark. Best
/// effort: the undocumented ordinals simply do not exist on older builds,
/// and the owner-draw handler below carries the exact palette regardless.
#[cfg(target_os = "windows")]
unsafe fn set_dark_theme_globals(hwnd: windows::Win32::Foundation::HWND) {
    use windows::Win32::Foundation::HMODULE;
    use windows::Win32::Graphics::Dwm::{DwmSetWindowAttribute, DWMWA_USE_IMMERSIVE_DARK_MODE};
    use windows::Win32::System::LibraryLoader::{GetModuleHandleW, GetProcAddress};
    use windows::Win32::UI::Controls::SetWindowTheme;

    let explorer: Vec<u16> = "DarkMode_Explorer\0".encode_utf16().collect();
    let sub: Vec<u16> = "DarkMode_CFD\0".encode_utf16().collect();
    let _ = SetWindowTheme(
        hwnd,
        windows::core::PCWSTR(explorer.as_ptr()),
        windows::core::PCWSTR(sub.as_ptr()),
    );
    let dark: windows::Win32::Foundation::BOOL = true.into();
    let _ = DwmSetWindowAttribute(
        hwnd,
        DWMWA_USE_IMMERSIVE_DARK_MODE,
        &dark as *const _ as *const _,
        std::mem::size_of::<windows::Win32::Foundation::BOOL>() as u32,
    );

    type BoolFn = unsafe extern "system" fn(usize, bool) -> bool;
    type ModeFn = unsafe extern "system" fn(i32);
    type FlushFn = unsafe extern "system" fn();
    let module: HMODULE = GetModuleHandleW(windows::core::w!("uxtheme.dll")).unwrap_or_default();
    if module.0.is_null() {
        return;
    }
    let ordinal = |slot: Option<&[u8]>, number: usize| -> Option<usize> {
        let proc = match slot {
            Some(bytes) => GetProcAddress(module, windows::core::PCSTR(bytes.as_ptr())),
            None => GetProcAddress(module, windows::core::PCSTR(number as *const u8)),
        };
        proc.map(|proc| proc as usize)
    };
    // AllowDarkModeForWindow(hwnd, true)
    if let Some(address) =
        ordinal(Some(b"AllowDarkModeForWindow\0"), 133).or_else(|| ordinal(None, 133))
    {
        let func: BoolFn = std::mem::transmute(address);
        func(hwnd.0 as usize, true);
    }
    // SetPreferredAppMode(2 /* AllowDark */)
    if let Some(address) = ordinal(None, 135) {
        let func: ModeFn = std::mem::transmute(address);
        func(2);
    }
    // FlushMenuThemes()
    if let Some(address) = ordinal(None, 136) {
        let func: FlushFn = std::mem::transmute(address);
        func();
    }
}

/// System menu font handle (cached for the process) used to measure and
/// paint menu rows.
#[cfg(target_os = "windows")]
fn menu_font() -> usize {
    use windows::Win32::Graphics::Gdi::{
        CreateFontIndirectW, GetStockObject, DEFAULT_GUI_FONT, LOGFONTW,
    };
    use windows::Win32::UI::WindowsAndMessaging::{
        SystemParametersInfoW, NONCLIENTMETRICSW, SPI_GETNONCLIENTMETRICS,
    };

    static FONT: std::sync::OnceLock<usize> = std::sync::OnceLock::new();
    *FONT.get_or_init(|| unsafe {
        let mut metrics = NONCLIENTMETRICSW {
            cbSize: std::mem::size_of::<NONCLIENTMETRICSW>() as u32,
            ..Default::default()
        };
        let ok = SystemParametersInfoW(
            SPI_GETNONCLIENTMETRICS,
            metrics.cbSize,
            Some(&mut metrics as *mut NONCLIENTMETRICSW as *mut std::ffi::c_void),
            Default::default(),
        );
        let logfont: LOGFONTW = if ok.is_ok() {
            metrics.lfMenuFont
        } else {
            LOGFONTW::default()
        };
        let font = CreateFontIndirectW(&logfont);
        if font.is_invalid() {
            let stock = GetStockObject(DEFAULT_GUI_FONT);
            stock.0 as usize
        } else {
            // Deliberately leaked: one font for the process lifetime.
            font.0 as usize
        }
    })
}

/// Fill a 1px frame of a rectangle with a solid colour (no `FrameRect`
/// dependency, same result).
#[cfg(target_os = "windows")]
unsafe fn frame_rect_solid(
    hdc: windows::Win32::Graphics::Gdi::HDC,
    rect: windows::Win32::Foundation::RECT,
    color: u32,
) {
    use windows::Win32::Foundation::RECT;
    use windows::Win32::Graphics::Gdi::{CreateSolidBrush, DeleteObject, FillRect};
    let brush = CreateSolidBrush(windows::Win32::Foundation::COLORREF(color));
    let thickness = 1;
    let parts = [
        RECT {
            left: rect.left,
            top: rect.top,
            right: rect.right,
            bottom: rect.top + thickness,
        },
        RECT {
            left: rect.left,
            top: rect.bottom - thickness,
            right: rect.right,
            bottom: rect.bottom,
        },
        RECT {
            left: rect.left,
            top: rect.top + thickness,
            right: rect.left + thickness,
            bottom: rect.bottom - thickness,
        },
        RECT {
            left: rect.right - thickness,
            top: rect.top + thickness,
            right: rect.right,
            bottom: rect.bottom - thickness,
        },
    ];
    for part in parts {
        FillRect(hdc, &part, brush);
    }
    let _ = DeleteObject(brush);
}

/// Convert every command row of `menu` to owner-draw, tagging it with its
/// label index so the drawing handler knows which text to paint.
#[cfg(target_os = "windows")]
unsafe fn owner_draw_menu_items(menu: windows::Win32::UI::WindowsAndMessaging::HMENU) {
    use windows::Win32::UI::WindowsAndMessaging::{
        GetMenuItemCount, GetMenuItemInfoW, SetMenuItemInfoW, MENUITEMINFOW, MFT_OWNERDRAW,
        MIIM_DATA, MIIM_ID, MIIM_SUBMENU, MIIM_TYPE,
    };

    let count = GetMenuItemCount(menu);
    for position in 0..count {
        let mut info = MENUITEMINFOW {
            cbSize: std::mem::size_of::<MENUITEMINFOW>() as u32,
            fMask: MIIM_SUBMENU | MIIM_TYPE | MIIM_ID,
            ..Default::default()
        };
        if GetMenuItemInfoW(menu, position as u32, true, &mut info).is_err() {
            continue;
        }
        if !info.hSubMenu.is_invalid() {
            owner_draw_menu_items(info.hSubMenu);
            continue;
        }
        if (info.fType & MFT_OWNERDRAW) == MFT_OWNERDRAW || info.wID == 0 {
            continue;
        }
        // Keep the command id exactly as it was: the tray dispatch (and the
        // menu crate's own channel) match on it. Only the paint type and the
        // owner-draw payload change. MIIM_DATA is required for dwItemData to
        // take effect at all - without it Win32 silently keeps the item's
        // previous payload (0), which made every owner-draw row paint the
        // label at index 0 ("Show TheKVM") while the background click still
        // invoked the right command.
        let update = MENUITEMINFOW {
            cbSize: std::mem::size_of::<MENUITEMINFOW>() as u32,
            fMask: MIIM_TYPE | MIIM_ID | MIIM_DATA,
            fType: MFT_OWNERDRAW,
            wID: info.wID,
            dwItemData: position as usize,
            ..Default::default()
        };
        let _ = SetMenuItemInfoW(menu, position as u32, true, &update);
    }
}

/// Find the visible popup-menu window (class `#32768`) belonging to this
/// process. One search is enough: the app shows a single tray popup.
#[cfg(target_os = "windows")]
fn find_menu_window() -> Option<windows::Win32::Foundation::HWND> {
    use windows::Win32::Foundation::{BOOL, HWND, LPARAM};
    use windows::Win32::UI::WindowsAndMessaging::{
        EnumWindows, GetClassNameW, GetWindowThreadProcessId,
    };

    let mut found: Option<HWND> = None;
    unsafe extern "system" fn find_enum_proc(hwnd: HWND, param: LPARAM) -> BOOL {
        let target_pid = std::process::id();
        let mut window_pid = 0u32;
        GetWindowThreadProcessId(hwnd, Some(&mut window_pid));
        if window_pid != target_pid {
            return true.into();
        }
        let mut class = [0u16; 32];
        let len = GetClassNameW(hwnd, &mut class);
        let name = String::from_utf16_lossy(&class[..len as usize]);
        if name == "#32768" {
            // Stash into the out param carried through lparam.
            unsafe {
                let slot = &mut *((param.0 as usize) as *mut Option<HWND>);
                if slot.is_none() {
                    *slot = Some(hwnd);
                }
            }
            return false.into();
        }
        true.into()
    }
    unsafe {
        let _ = EnumWindows(
            Some(find_enum_proc),
            LPARAM((&mut found as *mut Option<HWND>) as isize),
        );
    }
    found
}

/// One brush for the whole process (the menu popup uses it every time it
/// paints its dark background). Creating one per right-click was leaking a
/// GDI object every time; the process never got them back.
#[cfg(target_os = "windows")]
fn dark_brush() -> windows::Win32::Graphics::Gdi::HBRUSH {
    use windows::Win32::Foundation::COLORREF;
    use windows::Win32::Graphics::Gdi::{CreateSolidBrush, HBRUSH};
    struct SharedBrush(HBRUSH);
    unsafe impl Send for SharedBrush {}
    unsafe impl Sync for SharedBrush {}
    static BRUSH: std::sync::OnceLock<SharedBrush> = std::sync::OnceLock::new();
    BRUSH
        .get_or_init(|| SharedBrush(unsafe { CreateSolidBrush(COLORREF(MENU_BG_RGB)) }))
        .0
}
/// Called from a short-lived thread spawned on WM_INITMENUPOPUP so the tray
#[cfg(target_os = "windows")]
fn install_menu_window_with_retry() {
    for _ in 0..20 {
        std::thread::sleep(std::time::Duration::from_millis(50));
        if let Some(menu_hwnd) = find_menu_window() {
            unsafe { darken_menu_window(menu_hwnd) };
            return;
        }
    }
}

/// Paint the menu window's frame with the menu colour instead of the light
/// system 3D edge, and mark the window dark for comctl32.
#[cfg(target_os = "windows")]
unsafe fn darken_menu_window(hwnd: windows::Win32::Foundation::HWND) {
    use windows::Win32::Graphics::Gdi::{GetWindowDC, ReleaseDC};
    use windows::Win32::UI::Controls::SetWindowTheme;
    use windows::Win32::UI::Shell::SetWindowSubclass;

    // Theme + subclass are one-time installs; only the frame paint is
    // per-repaint. Repeating the theme/subclass calls on every NCPAINT was
    // extra flicker and per-paint GDI churn.
    static INSTALLED: std::sync::OnceLock<()> = std::sync::OnceLock::new();
    INSTALLED.get_or_init(|| {
        let explorer: Vec<u16> = "DarkMode_Explorer\0".encode_utf16().collect();
        let none: Vec<u16> = "\0".encode_utf16().collect();
        let _ = SetWindowTheme(
            hwnd,
            windows::core::PCWSTR(explorer.as_ptr()),
            windows::core::PCWSTR(none.as_ptr()),
        );
        let proc: windows::Win32::UI::Shell::SUBCLASSPROC = Some(tray_menu_subclass_proc);
        let _ = SetWindowSubclass(hwnd, proc, MENU_WINDOW_SUBCLASS_ID, 0);
    });
    let mut rect = windows::Win32::Foundation::RECT::default();
    if windows::Win32::UI::WindowsAndMessaging::GetWindowRect(hwnd, &mut rect).is_ok() {
        let hdc = GetWindowDC(hwnd);
        if !hdc.is_invalid() {
            let frame = windows::Win32::Foundation::RECT {
                left: 0,
                top: 0,
                right: rect.right - rect.left,
                bottom: rect.bottom - rect.top,
            };
            frame_rect_solid(hdc, frame, MENU_BG_RGB);
            let _ = ReleaseDC(hwnd, hdc);
        }
    }
}

/// Resolve the selected menu item's command id from a `WM_COMMAND` or a
/// `WM_MENUCOMMAND` message.
#[cfg(target_os = "windows")]
fn menu_command_id(message: u32, wparam: usize, lparam: isize) -> Option<u32> {
    use windows::Win32::UI::WindowsAndMessaging::{GetMenuItemID, HMENU};

    if message == 0x0111 {
        // WM_COMMAND: the low word is the item id.
        let id = (wparam & 0xffff) as u32;
        return tray_bridge::command_for_id(id).map(|_| id);
    }
    // WM_MENUCOMMAND: wparam is the item POSITION inside the menu named by
    // lparam, never the command id. Resolve the position through the menu;
    // treating the position as an id made row 2 fire row 1's command (and
    // so on) because muda numbers its items 1, 2, 3, 4.
    let menu = HMENU(lparam as *mut _);
    let position = wparam as i32;
    if !menu.0.is_null() {
        let id = unsafe { GetMenuItemID(menu, position) };
        if id != u32::MAX && id != 0 {
            return tray_bridge::command_for_id(id).map(|_| id);
        }
    }
    None
}

#[cfg(target_os = "windows")]
unsafe extern "system" fn tray_menu_subclass_proc(
    hwnd: windows::Win32::Foundation::HWND,
    message: u32,
    wparam: windows::Win32::Foundation::WPARAM,
    lparam: windows::Win32::Foundation::LPARAM,
    id: usize,
    _data: usize,
) -> windows::Win32::Foundation::LRESULT {
    use windows::Win32::Foundation::{COLORREF, LRESULT, SIZE};
    use windows::Win32::Graphics::Gdi::{
        CreateSolidBrush, DeleteObject, DrawTextW, FillRect, GetTextExtentPoint32W, GetWindowDC,
        ReleaseDC, SelectObject, SetBkMode, SetTextColor, DT_LEFT, DT_SINGLELINE, DT_VCENTER,
        HBRUSH, HDC, HGDIOBJ, TRANSPARENT,
    };
    use windows::Win32::UI::Controls::{DRAWITEMSTRUCT, MEASUREITEMSTRUCT, ODT_MENU};
    use windows::Win32::UI::Shell::DefSubclassProc;
    use windows::Win32::UI::WindowsAndMessaging::{
        SetMenuInfo, HMENU, MENUINFO, MIM_BACKGROUND, WM_COMMAND, WM_DRAWITEM, WM_INITMENUPOPUP,
        WM_MEASUREITEM, WM_MENUCOMMAND,
    };

    // The popup-menu window: keep its frame dark on every repaint.
    if id == MENU_WINDOW_SUBCLASS_ID && message == 0x0085 {
        // WM_NCPAINT
        darken_menu_window(hwnd);
        return LRESULT(0);
    }

    match message {
        WM_INITMENUPOPUP => {
            let menu = HMENU(wparam.0 as *mut _);
            owner_draw_menu_items(menu);
            let brush: HBRUSH = dark_brush();
            let info = MENUINFO {
                cbSize: std::mem::size_of::<MENUINFO>() as u32,
                fMask: MIM_BACKGROUND,
                dwStyle: Default::default(),
                cyMax: 0,
                hbrBack: brush,
                dwContextHelpID: 0,
                dwMenuData: 0,
            };
            let _ = SetMenuInfo(menu, &info);
            // The popup window may not exist yet at this exact moment; ask a
            // short-lived thread to find and darken it as soon as it does.
            // Retrying beats missing the menu frame on the first (or every)
            // right-click.
            std::thread::spawn(install_menu_window_with_retry);
            return DefSubclassProc(hwnd, message, wparam, lparam);
        }
        WM_MEASUREITEM => {
            let measure = &mut *(lparam.0 as *mut MEASUREITEMSTRUCT);
            if measure.CtlType != ODT_MENU {
                return DefSubclassProc(hwnd, message, wparam, lparam);
            }
            let label = TRAY_LABELS
                .get(measure.itemData)
                .copied()
                .unwrap_or("TheKVM");
            let wide: Vec<u16> = label.encode_utf16().collect();
            let font = HGDIOBJ(menu_font() as *mut _);
            let screen_dc: HDC = GetWindowDC(hwnd);
            if !screen_dc.is_invalid() {
                let mut size = SIZE::default();
                let old = SelectObject(screen_dc, font);
                let _ = GetTextExtentPoint32W(screen_dc, &wide, &mut size);
                SelectObject(screen_dc, old);
                let _ = ReleaseDC(hwnd, screen_dc);
                measure.itemWidth = (size.cx + 44) as u32;
                measure.itemHeight = (size.cy + 12) as u32;
            } else {
                measure.itemWidth = 200;
                measure.itemHeight = 28;
            }
            return LRESULT(1);
        }
        WM_DRAWITEM => {
            let draw = &mut *(lparam.0 as *mut DRAWITEMSTRUCT);
            if draw.CtlType != ODT_MENU {
                return DefSubclassProc(hwnd, message, wparam, lparam);
            }
            let label = TRAY_LABELS.get(draw.itemData).copied().unwrap_or("TheKVM");
            let mut wide: Vec<u16> = label.encode_utf16().collect();
            // ODS_SELECTED = 0x0001
            let selected = draw.itemState.0 & 0x1 != 0;
            let background = CreateSolidBrush(COLORREF(if selected {
                MENU_HIGHLIGHT_RGB
            } else {
                MENU_BG_RGB
            }));
            FillRect(draw.hDC, &draw.rcItem, background);
            let _ = DeleteObject(background);
            let font = HGDIOBJ(menu_font() as *mut _);
            let old_font = SelectObject(draw.hDC, font);
            let _ = SetBkMode(draw.hDC, TRANSPARENT);
            let _ = SetTextColor(draw.hDC, COLORREF(MENU_TEXT_RGB));
            let mut rect = draw.rcItem;
            rect.left += 22;
            rect.right -= 12;
            let _ = DrawTextW(
                draw.hDC,
                &mut wide,
                &mut rect,
                DT_LEFT | DT_SINGLELINE | DT_VCENTER,
            );
            SelectObject(draw.hDC, old_font);
            return LRESULT(1);
        }
        WM_COMMAND | WM_MENUCOMMAND if id == TRAY_SUBCLASS_ID => {
            // Menu selection. Owner-drawn items arrive as WM_MENUCOMMAND;
            // string items as WM_COMMAND. Both are answered here, which is
            // what makes every tray button work.
            if let Some(item_id) = menu_command_id(message, wparam.0, lparam.0) {
                if let Some(command) = tray_bridge::command_for_id(item_id) {
                    tray_bridge::send(command);
                    return LRESULT(0);
                }
            }
        }
        _ => {}
    }
    DefSubclassProc(hwnd, message, wparam, lparam)
}
