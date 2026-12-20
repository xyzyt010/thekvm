// GUI subsystem on Windows so double-clicking the app never flashes a
// console window; diagnostics go through the status line and logs.
#![cfg_attr(target_os = "windows", windows_subsystem = "windows")]

// mimalloc as the global allocator on Linux only: glibc malloc holds freed
// arena memory (VmRSS >> live set — measured 15+ MB heap stranded), while
// mimalloc returns idle pages promptly. On Windows the OS allocator is used:
// full crash dumps proved the long-idle STATUS_ACCESS_VIOLATION crashes were
// inside mimalloc's free-page walk (reading a -1 next-pointer), across both
// the v2 and v3 lines. Keeping it Linux-only preserves the memory win there
// without the Windows crash. Everything else is allocator-independent.
#[cfg(target_os = "linux")]
#[global_allocator]
static GLOBAL: mimalloc::MiMalloc = mimalloc::MiMalloc;

slint::include_modules!();

mod child_guard;
mod tray;

use anyhow::{Context, Result};
use kvm_core::{DoubleEdgeStyle, EdgeMode, Mode, TransportProtocol};
use kvm_protocol::control::{
    read_response, write_request, ClipboardKind, ControlRequest, ControlResponse, DaemonStatus,
    PendingLink, PendingPairing,
};
use kvm_protocol::pairing::Identity;
use kvm_protocol::transport;
use kvm_protocol::wire::{read_frame, write_frame, WireMessage};
use sha2::{Digest, Sha256};
use slint::{ComponentHandle, Global, ModelRc, SharedString, VecModel};
use std::net::{SocketAddr, ToSocketAddrs};
use std::path::PathBuf;
use std::sync::{Arc, Mutex};

struct PendingPair {
    peer_fingerprint: String,
    peer_node_name: String,
    address: String,
    /// Six-digit code derived from the USER identity (the identity the
    /// controller session dials with) and the peer fingerprint, so both
    /// screens show the same digits. verification_code() is order
    /// independent, matching what the receiver displays for the dialing
    /// fingerprint.
    verification_code: String,
    /// The open pairing channel to the peer. It MUST stay alive between the
    /// code screen and the confirm click: the station registers our request
    /// when the challenge goes out and waits for our PairConfirm on this
    /// exact stream. Dropping it here is what used to make the station-side
    /// popup impossible — the request vanished before it could be shown.
    pairing: Option<PairingChannel>,
    /// Distinguishes successive code checks so a late event (e.g. the
    /// station closing yesterday's request) can never clear today's screen.
    generation: u64,
    /// True when the station's challenge says it already approved this exact
    /// request (we typed its rotating pairing code). The UI must then finish
    /// WITHOUT a compare screen: no station click is outstanding.
    station_pre_approved: bool,
    /// True when a typed code went out with the request but the station did
    /// NOT pre-approve (wrong/stale code): the status text must say so
    /// honestly instead of implying the station is showing a popup for us.
    typed_code_sent: bool,
}

/// One initiator-side pairing conversation, kept open across the two user
/// clicks (code compare, then confirm) so the station's approval and our
/// confirmation can arrive in either order.
struct PairingChannel {
    connection: quinn::Connection,
    send: quinn::SendStream,
    recv: quinn::RecvStream,
}

/// A controller session supervised by the UI: `kvm-daemon connect` retries
/// internally forever, so the UI only needs to start it, watch it, and kill
/// it on Disconnect. `verified` is set only when the child reports a live,
/// verified session, so the UI can never again claim "Connected" for a
/// process that merely started.
struct Session {
    child: std::process::Child,
    address: String,
    verified: Arc<std::sync::atomic::AtomicBool>,
    /// True when this child is the automatic station dial-back (link half
    /// we never dialed ourselves) as opposed to the user's own Connect.
    /// A user Connect always supersedes a dial-back; a dial-back never
    /// blocks one.
    dialback: bool,
    /// Administrative link epoch both sides share: minted fresh on every
    /// user Connect, learned from the inbound session on dial-back. Our
    /// Disconnect bans it locally so a stale redial can never resurrect
    /// the dead link as a zombie.
    link_id: Option<u64>,
}

/// Mint one administrative link epoch: nanos since the Unix epoch folded
/// with the process id and a salt counter. Uniqueness only needs to beat
/// the daemon's small ended-set, so wall-clock entropy is plenty — no rng
/// dependency. The counter covers two mints inside one clock tick.
fn mint_link_id() -> u64 {
    static SALT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos() as u64;
    let salt = SALT.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    nanos
        ^ ((std::process::id() as u64).wrapping_mul(0x9E37_79B9_7F4A_7C15))
        ^ salt.wrapping_mul(0xBF58_476D_1CE4_E5B9)
}

/// Addresses the user just hung up on locally. The daemon teardown and the
/// child kill are asynchronous; without this, follow_link saw the still-fresh
/// inbound record and dialled the link straight back (observed 3ms after
/// Disconnect). Only the automatic dial-back is suppressed — a peer's fresh
/// epoch or a manual Connect still arms normally. Entries expire so a later
/// reconnect from either side is never blocked.
static DIALBACK_TOMBSTONES: std::sync::OnceLock<
    Mutex<std::collections::HashMap<String, std::time::Instant>>,
> = std::sync::OnceLock::new();

fn dialback_tombstones() -> &'static Mutex<std::collections::HashMap<String, std::time::Instant>> {
    DIALBACK_TOMBSTONES.get_or_init(|| Mutex::new(std::collections::HashMap::new()))
}

/// Host-part key: `192.168.1.7` and `192.168.1.7:42110` are the same peer.
/// IPv6 addresses keep their full form (more than one colon).
fn dialback_host(address: &str) -> &str {
    let trimmed = address.trim();
    if trimmed.matches(':').count() == 1 {
        trimmed.split(':').next().unwrap_or(trimmed)
    } else {
        trimmed
    }
}

fn tombstone_dialback(address: &str) {
    let key = dialback_host(address).to_ascii_lowercase();
    if key.is_empty() {
        return;
    }
    if let Ok(mut map) = dialback_tombstones().lock() {
        let now = std::time::Instant::now();
        map.retain(|_, when| now.duration_since(*when) < std::time::Duration::from_secs(30));
        map.insert(key, now);
    }
}

fn clear_dialback_tombstone(address: &str) {
    let key = dialback_host(address).to_ascii_lowercase();
    if let Ok(mut map) = dialback_tombstones().lock() {
        map.remove(&key);
    }
}

fn dialback_suppressed(address: &str) -> bool {
    let key = dialback_host(address).to_ascii_lowercase();
    let Ok(mut map) = dialback_tombstones().lock() else {
        return false;
    };
    let now = std::time::Instant::now();
    map.retain(|_, when| now.duration_since(*when) < std::time::Duration::from_secs(30));
    map.contains_key(&key)
}

/// One Disconnect shuts auto-connect down for the rest of THIS app run:
/// nothing after that press — not a fresh login, a tray Disconnect, a
/// settings change, an advertisement refresh, or a poll tick — auto-dials
/// the peer again, until TheKVM is quit and relaunched. Deliberately
/// in-memory and session-scoped: the persisted `auto_connect_enabled`
/// and `auto_connect_address` are left untouched, so a relaunch re-arms
/// auto-connect exactly the way the app always has. A manual Connect
/// lifts the ban for the peer (explicit intent is intent) and is never
/// itself refused by it.
static PERMANENT_AUTOCONNECT_BANS: std::sync::OnceLock<Mutex<std::collections::HashSet<String>>> =
    std::sync::OnceLock::new();

fn permanent_bans() -> &'static Mutex<std::collections::HashSet<String>> {
    PERMANENT_AUTOCONNECT_BANS.get_or_init(|| Mutex::new(std::collections::HashSet::new()))
}

fn ban_autoconnect_permanent(address: &str) {
    let key = dialback_host(address).to_ascii_lowercase();
    if key.is_empty() {
        return;
    }
    if let Ok(mut set) = permanent_bans().lock() {
        set.insert(key);
        ui_log(&format!(
            "autoconnect: permanently banned for {address} for this app run (quit and relaunch to re-arm)"
        ));
    }
}

fn autoconnect_banned(address: &str) -> bool {
    let key = dialback_host(address).to_ascii_lowercase();
    permanent_bans().lock().is_ok_and(|set| set.contains(&key))
}

fn clear_autoconnect_ban(address: &str) {
    let key = dialback_host(address).to_ascii_lowercase();
    if key.is_empty() {
        return;
    }
    if let Ok(mut set) = permanent_bans().lock() {
        set.remove(&key);
    }
}

/// Banner the running instance answers on the single-instance lock port.
/// The probe requires it, so a stranger holding the same port (dev servers
/// love 421xx) can never make this UI exit thinking another instance runs.
const UI_LOCK_GREETING: [u8; 12] = *b"THEKVM-UI-1\n";

/// The display this UI is showing on, as the small number that picks its
/// single-instance lock port: 0 for the physical seat, 1 for a VNC/remote
/// desktop session, and so on. Falls back to 0 when nothing parses.
fn session_display_number() -> u32 {
    let raw = std::env::var("DISPLAY")
        .or_else(|_| std::env::var("WAYLAND_DISPLAY"))
        .or_else(|_| std::env::var("WAYLAND_SOCKET"))
        .unwrap_or_default();
    // "host:1.0", ":1", "unix:1": the number after the last ':' is the
    // display; the ".0" screen suffix shares one server (one session).
    // Wayland names are "wayland-1": keep the trailing digits there.
    let tail = raw.rsplit(':').next().unwrap_or(&raw);
    let number = tail.split('.').next().unwrap_or(tail);
    let digits: String = number
        .chars()
        .rev()
        .take_while(|c| c.is_ascii_digit())
        .collect();
    digits.chars().rev().collect::<String>().parse().unwrap_or(0)
}

fn main() -> Result<()> {
    // Escalate the UI process before any startup work so the first paint and
    // the tray/event loop are not scheduled behind background load. Best
    // effort on both Windows (HIGH_PRIORITY_CLASS + 1 ms timer) and Linux
    // (nice -20 + oom_score_adj -900); failure is non-fatal.
    kvm_platform::process::raise_priority();

    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env().unwrap_or_else(|_| "info".into()),
        )
        .init();

    // One UI per display session. A second window on the same display
    // splits attention (an approval can sit unseen in the other one) and
    // doubles daemon traffic - but a VNC/remote desktop session (:1) and
    // the physical seat (:0) are separate sessions with separate windows
    // and trays: a machine-wide lock let the first one to start own the
    // port and the other exit silently, with no window and no tray icon
    // (seen live: a KasmVNC :1 session blocking the physical :0 seat).
    // A loopback TCP bind is the lock: the OS holds it while we live and
    // releases it on ANY death, so unlike a pidfile it can never go
    // stale. Display 0 keeps port 42109 (the historical lock; 42110
    // sessions, 42111 discovery); other displays step by 1000.
    // THEKVM_UI_LOCK_PORT lets a sidecar/test instance use its own port;
    // production launches always take the per-display default.
    // Fail-open: on exotic machines without loopback we run unguarded
    // rather than refuse to start.
    let lock_port: u16 = std::env::var("THEKVM_UI_LOCK_PORT")
        .ok()
        .and_then(|value| value.trim().parse().ok())
        .unwrap_or_else(|| {
            // Below 65535 for every display number that can realistically
            // exist; anything absurd clamps instead of wrapping.
            42109u16.saturating_add((session_display_number().min(23) as u16) * 1000)
        });
    let instance_lock = match std::net::TcpListener::bind(("127.0.0.1", lock_port)) {
        Ok(listener) => Some(listener),
        Err(error) => {
            ui_log(&format!(
                "single-instance lock unavailable ({error}); running unguarded"
            ));
            None
        }
    };
    if instance_lock.is_none() {
        // Distinguish "no loopback" from "already running": a connect probe
        // answers only when a live instance holds the port - and the port may
        // be taken by an unrelated program (seen live: a Cloudflare workerd
        // dev server on 42109), which must NOT make the UI exit silently.
        // The running instance greets with a fixed banner; anything else
        // means the port is simply busy and we run unguarded (fail-open).
        use std::io::{Read, Write};
        if let Ok(mut probe) = std::net::TcpStream::connect(("127.0.0.1", lock_port)) {
            let _ = probe.set_read_timeout(Some(std::time::Duration::from_millis(250)));
            let mut greeting = [0u8; 12];
            let read = probe.read(&mut greeting).unwrap_or(0);
            if read == UI_LOCK_GREETING.len() && greeting == UI_LOCK_GREETING {
                ui_log("second UI instance: the running one re-shows its window");
                return Ok(());
            }
            ui_log(&format!(
                "single-instance lock port {lock_port} is held by another program; running unguarded"
            ));
        }
    }

    // Pin the runtime backend/renderer instead of relying on Slint's default
    // or SLINT_BACKEND: winit + Skia gives the high-quality anti-aliased text
    // and primitives on both Windows and Linux. Skia's default surface is the
    // CPU rasterizer presented through softbuffer, so no OpenGL/Mesa context
    // is required at runtime. Both names are set explicitly, which bypasses
    // environment overrides in BackendSelector::select().
    if let Err(error) = slint::BackendSelector::new()
        .backend_name("winit".into())
        .renderer_name("skia".into())
        .select()
    {
        ui_log(&format!(
            "renderer: failed to select winit backend with Skia renderer ({error})"
        ));
        return Err(anyhow::anyhow!(
            "renderer: failed to select winit backend with Skia renderer: {error}"
        ));
    }
    ui_log("renderer: winit backend with Skia CPU renderer selected");
    let ui = AppWindow::new()?;
    // Canonical native window icon (title bar / taskbar / Alt-Tab / X11
    // _NET_WM_ICON) on every platform, from the same embedded logo the tray
    // uses. Runs on a helper thread because the native window only exists
    // after the first show.
    apply_window_icon();
    // Internal verification aid: launch the installed binary with
    // THEKVM_START_VIEW=settings to capture the Settings screen on machines
    // where synthetic mouse input is unavailable. Normal launches are
    // unaffected (and always start on Connect).
    if std::env::var("THEKVM_START_VIEW").as_deref() == Ok("settings") {
        ui.set_view(slint::SharedString::from("settings"));
        ui.set_settings_section(slint::SharedString::from("devices"));
    }
    // First run ever: open on the graphical guide, exactly once. The
    // seen marker is UI-local (like the theme), written by guide-done.
    // THEKVM_START_VIEW=guide forces it for verification captures.
    if std::env::var("THEKVM_START_VIEW").as_deref() == Ok("guide") {
        ui.set_guide_return_view(slint::SharedString::from("main"));
        ui.set_onboarding_mode(true);
        ui.set_guide_offset(0);
        ui.set_guide_page(0);
        ui.set_view(slint::SharedString::from("guide"));
    } else if !guide_seen() && std::env::var("THEKVM_START_VIEW").is_err() {
        // First run ever: the radar onboarding (exclusive to this
        // launch; reopening the guide later starts at Roles).
        ui.set_guide_return_view(slint::SharedString::from("main"));
        ui.set_onboarding_mode(true);
        ui.set_guide_offset(0);
        ui.set_guide_page(0);
        ui.set_view(slint::SharedString::from("guide"));
    }
    // Windows software-rendering repair: see spawn_repaint_guard.
    #[cfg(target_os = "windows")]
    spawn_repaint_guard(ui.as_weak());
    // Explicit initial size in LOGICAL pixels. The design is two
    // panels wide; letting winit pick the layout's preferred size made
    // the first frame inconsistent across DPI scales (on 125% it opened
    // at ~920 logical and the right column clipped). 1200x640 fits the
    // 1536x960 logical desktop with room to spare and, with the 320px
    // vertical floor in app.slint, the window stays vertically
    // minimisable to a slim strip (pages scroll) while the width —
    // which the two-panel design needs — is unchanged.
    ui.window().set_size(slint::LogicalSize::new(1200.0, 640.0));
    if let Some(listener) = instance_lock {
        let weak = ui.as_weak();
        std::thread::Builder::new()
            .name("thekvm-instance-lock".into())
            .spawn(move || {
                use std::io::Write;
                for stream in listener.incoming() {
                    if let Ok(mut stream) = stream {
                        // Identify ourselves: the probe only treats a
                        // greeting match as "another instance".
                        let _ = stream.write_all(&UI_LOCK_GREETING);
                    }
                    let weak = weak.clone();
                    let _ = slint::invoke_from_event_loop(move || {
                        if let Some(ui) = weak.upgrade() {
                            let _ = ui.window().show();
                        }
                    });
                }
            })
            .ok();
    }
    let pending_pair = Arc::new(Mutex::new(None::<PendingPair>));
    // Last polled inbound-link queue (see ListPendingLinks): handlers need
    // each entry's epoch to approve/deny it.
    let pending_links = Arc::new(Mutex::new(Vec::<PendingLink>::new()));
    let pending_links_for_poll = pending_links.clone();
    let startup_dir = data_dir();
    ui.set_app_version(SharedString::from(format!(
        "v{}",
        env!("CARGO_PKG_VERSION")
    )));
    // Theme (dark #121212 / light white-blue). Stored UI-local so the
    // daemon never has to know; both the global palette and the toggle
    // are driven from the same value.
    let dark = load_dark_mode();
    Theme::get(&ui).set_dark(dark);
    ui.set_dark_mode(dark);
    // Nearby-devices card layout (0 Stacked / 1 Command bar / 2 Grid),
    // UI-local like the theme.
    ui.set_nearby_layout(load_nearby_layout());
    // DS-07: the OS "show animations" preference gates spinners/radar.
    let reduced = kvm_platform::prefs::reduced_motion();
    Theme::get(&ui).set_reduced(reduced);
    ui.set_reduced_motion(reduced);
    // Multi-node grid state (Devices). Placed machines persist locally;
    // applying pushes the whole arrangement to every pinned peer.
    let mesh_state = Arc::new(Mutex::new(load_mesh_state()));
    ui.set_multi_node(mesh_state.lock().ok().is_some_and(|state| state.multi_node));
    ui.set_mesh_mode(SharedString::from(
        mesh_state
            .lock()
            .ok()
            .map(|state| state.mode.clone())
            .unwrap_or_else(|| "bidirectional".into()),
    ));
    {
        let state = mesh_state.lock().ok();
        if let Some(state) = state.as_ref() {
            ui.set_multi_h_edges(state.horizontal_edges);
            ui.set_multi_v_edges(state.vertical_edges);
            ui.set_wrap_edges(state.wrap_edges);
        }
    }
    refresh_grid_peers(&ui.as_weak(), &mesh_state);

    // A GUI-subsystem app has no console: without this hook any panicking
    // background thread dies silently and the UI just looks "dead" (this is
    // how permanently unresponsive buttons happened with zero log evidence).
    // Route every panic into ui.log with its location.
    {
        let panic_log_dir = startup_dir.clone();
        std::panic::set_hook(Box::new(move |info| {
            use std::io::Write as _;
            let dir = panic_log_dir.clone();
            let _ = std::fs::create_dir_all(&dir);
            if let Ok(mut file) = std::fs::OpenOptions::new()
                .create(true)
                .append(true)
                .open(dir.join("ui.log"))
            {
                let millis = std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .unwrap_or_default()
                    .as_millis();
                let _ = writeln!(file, "{millis}\tUI thread panicked: {info}");
            }
        }));
    }

    // Presence lease: the daemon lists this computer as a connectable
    // device and accepts incoming links only while this app is alive (see
    // spawn_presence_heartbeat). Started before any UI state so a link can
    // never race the lease.
    spawn_presence_heartbeat();

    if let Ok(config) = kvm_core::Config::load(&startup_dir.join("config.json")) {
        ui.set_lock_screen_control(config.allow_lock_screen_control);
        ui.set_hotkey_switch_enabled(config.hotkey_switch_enabled);
        ui.set_clipboard_enabled(config.clipboard_enabled);
        ui.set_reverse_scroll(config.reverse_scroll);
        ui.set_auto_discover(config.auto_discover);
        ui.set_manual_control_enabled(config.manual_control_enabled);
        ui.set_clipboard_max_mb(SharedString::from(config.clipboard_max_mb.to_string()));
        ui.set_device_name(SharedString::from(config.device_name.clone()));
        ui.set_auto_connect_address(SharedString::from(
            config.auto_connect_address.clone().unwrap_or_default(),
        ));
        ui.set_auto_connect_on_start(config.auto_connect_enabled);
        ui.set_auto_connect_known(config.auto_connect_enabled);
        ui.set_mode_index(match config.mode {
            kvm_core::Mode::Bidirectional => 0,
            kvm_core::Mode::ServerClient => 1,
            kvm_core::Mode::ClientOnly => 2,
        });
        ui.set_edge_mode_index(edge_choice_index(
            config.edge_mode,
            config.double_edge_style,
        ));
        // Seed the green "Current role" text from the same file: until the
        // first successful poll it is the only source of truth on screen.
        ui.set_role_text(SharedString::from(role_name(config.mode)));
    }

    let weak = ui.as_weak();
    let last_invite = Arc::new(Mutex::new(String::new()));
    let invite_state = last_invite.clone();
    // Controller session supervised by this UI (at most one).
    let session: Arc<Mutex<Option<Session>>> = Arc::new(Mutex::new(None));
    let session_state = session.clone();
    let session_for_poll = session.clone();
    // Throttle for automatic background-daemon starts: at most one attempt
    // per poll window so a broken install cannot fork-bomb the machine.
    let last_autostart = Arc::new(Mutex::new(None::<std::time::Instant>));
    let autostart_state = last_autostart.clone();
    // Link-following state: last seen inbound identity (fingerprint plus
    // link epoch) for transition detection, last dial-back attempt (30s
    // throttle for retries, bypassed for fresh links), and last proof the
    // link is alive (45s display grace latch).
    let last_inbound = Arc::new(Mutex::new(None::<(String, Option<u64>)>));
    let last_inbound_state = last_inbound.clone();
    let last_dialback = Arc::new(Mutex::new(None::<std::time::Instant>));
    let last_dialback_state = last_dialback.clone();
    let last_link_seen = Arc::new(Mutex::new(None::<std::time::Instant>));
    let last_link_seen_state = last_link_seen.clone();
    // Last "our child holds the winning epoch" decision already logged (see
    // follow_link): keeps the tie-break line to once per link instead of
    // once per poll second.
    let epoch_hold = Arc::new(Mutex::new(None::<(String, Option<u64>)>));
    let epoch_hold_state = epoch_hold.clone();
    let pending_for_poll = pending_pair.clone();
    let link_dir = startup_dir.clone();
    // Last LAN scan results (dial addresses in ComboBox order): shared by
    // the manual Scan button, the automatic poll-loop scan, and the
    // click-to-connect handler so all three see the same list.
    let discovered: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
    let discovered_for_poll = discovered.clone();
    // Local LAN address is shown even while the daemon is unreachable so the
    // Status tab never reads "unknown" for something the UI can compute
    // itself. Interface enumeration / route probing runs on a worker thread
    // so it cannot hold up first paint.
    set_local_address_direct(&weak);
    ui_log(&format!(
        "UI started; user state at {}",
        startup_dir.display()
    ));
    // A fresh app launch is the ONLY thing that re-arms the auto-connect
    // pauses recorded by a manual Disconnect. Presence-lease renewals do
    // not: they must never resurrect a link the user deliberately ended.
    // Control requests can block up to 10s while the daemon is busy/wedged,
    // so re-arming happens off the UI/first-paint thread.
    if let Err(error) = std::thread::Builder::new()
        .name("thekvm-resume-controllers".into())
        .spawn(|| {
            let _ = control_request(ControlRequest::ResumeControllers);
        })
    {
        ui_log(&format!(
            "startup: controller-resume thread failed to spawn ({error})"
        ));
    }
    // Let the headless system daemon place entry warps on this session's
    // X server: without the grant its receiver drives unplaced (entries
    // land mid-screen). Localhost-only, warp-scoped in practice, and best
    // effort — a missing xhost binary just keeps today's behavior. xhost is
    // spawned off the UI thread so a slow/hung X tool cannot delay paint.
    #[cfg(target_os = "linux")]
    if let Err(error) = std::thread::Builder::new()
        .name("thekvm-xhost-grant".into())
        .spawn(grant_daemon_x_access)
    {
        ui_log(&format!("x11: xhost grant thread failed to spawn ({error})"));
    }
    // Login auto-start: enabled by default on first run so TheKVM launches
    // automatically after reboots and shutdowns. Reading/writing the startup
    // entry can touch the filesystem and, on non-installer Windows layouts,
    // run PowerShell; keep it off the first-paint path and publish the state
    // when the worker finishes.
    ui.set_autostart_supported(kvm_platform::autostart::SUPPORTED);
    ui.set_autostart_busy(true);
    {
        let weak = ui.as_weak();
        let startup_dir = startup_dir.clone();
        let spawned = std::thread::Builder::new()
            .name("thekvm-autostart-init".into())
            .spawn(move || {
                let supported = kvm_platform::autostart::SUPPORTED;
                if supported {
                    let marker = startup_dir.join(".autostart-initialized");
                    if !marker.exists() {
                        let _ = std::fs::create_dir_all(&startup_dir);
                        if kvm_platform::autostart::set_enabled(true).is_ok() {
                            let _ = std::fs::write(&marker, b"1");
                            ui_log("autostart: enabled login auto-start by default on first run");
                        }
                    }
                }
                let state = kvm_platform::autostart::enabled();
                let _ = slint::invoke_from_event_loop(move || {
                    if let Some(ui) = weak.upgrade() {
                        ui.set_autostart_supported(supported);
                        match state {
                            Ok(on) => {
                                ui.set_autostart_enabled(on);
                                ui.set_autostart_note(
                                    if on {
                                        "TheKVM starts when you log in."
                                    } else {
                                        "TheKVM will not start at login."
                                    }
                                    .into(),
                                );
                            }
                            Err(error) => {
                                ui.set_autostart_note(
                                    format!("Login auto-start unavailable: {error}").into(),
                                );
                                ui.set_autostart_supported(false);
                            }
                        }
                        ui.set_autostart_busy(false);
                    }
                });
            });
        if let Err(error) = spawned {
            ui_log(&format!(
                "autostart: init thread failed to spawn ({error})"
            ));
            ui.set_autostart_busy(false);
        }
    }
    // Clipboard relay: the headless service that serves inbound episodes
    // has no user session, so peer pastes stash in its relay slot instead
    // of landing. This thread takes them and applies them with the
    // logged-in session's own clipboard — text and screenshots alike.
    spawn_clipboard_relay();
    // Default-on startup auto-connect: once the background daemon is
    // reachable, resolve the paired peer from `auto_connect_address`,
    // daemon `ListPeers`, or user `PeerBook` and launch the supervised
    // `connect` session (which continuously retries and heals changed LAN
    // IPs via discovery/history).
    {
        let weak = weak.clone();
        let pending = pending_pair.clone();
        let session = session_state.clone();
        let data_dir = startup_dir.clone();
        std::thread::spawn(move || {
            let mut endpoint_ready = false;
            for _ in 0..30 {
                if control_request(ControlRequest::Status).is_ok() {
                    endpoint_ready = true;
                    break;
                }
                std::thread::sleep(std::time::Duration::from_millis(500));
            }
            if !endpoint_ready {
                match ensure_user_daemon() {
                    Ok(()) => ui_log("autoconnect: started a user-session daemon"),
                    Err(error) => {
                        ui_log(&format!("autoconnect: daemon not ready ({error}); waiting"));
                        for _ in 0..12 {
                            std::thread::sleep(std::time::Duration::from_millis(500));
                            if control_request(ControlRequest::Status).is_ok() {
                                break;
                            }
                        }
                    }
                }
            }
            let Ok(ControlResponse::Status(status)) = control_request(ControlRequest::Status)
            else {
                ui_log("autoconnect: background service unreachable; not reconnecting");
                return;
            };
            if !status.auto_connect_enabled || status.mode == kvm_core::Mode::ClientOnly {
                return;
            }
            // A live pre-login child already owns this link. Minting a fresh
            // epoch here is the double-Connect that tore the link down at
            // login; arm on the child's epoch instead (`follow_link` dials
            // back on `prelogin_link_id`).
            if let Some(epoch) = status.prelogin_link_id {
                ui_log(&format!(
                    "autoconnect: pre-login link {epoch} is live; arming on it instead of minting a competing epoch"
                ));
                return;
            }
            ensure_link_arrangement();
            // De-race the mutual startup dial: both machines autostart at
            // the same moment, and two independent fresh epochs fight (the
            // double-Connect churn). Wait a moment for the peer's inbound
            // link to appear first; `follow_link` then arms our half on the
            // peer's live epoch instead of minting a competing one.
            let jitter_ms = std::process::id() % 300;
            std::thread::sleep(std::time::Duration::from_millis(u64::from(jitter_ms)));
            for _ in 0..6 {
                if child_running(&session) {
                    return;
                }
                match control_request(ControlRequest::Status) {
                    Ok(ControlResponse::Status(live)) => {
                        if !live.sessions.is_empty()
                            || live
                                .recent_inbound
                                .iter()
                                .any(|recent| recent.last_seen_secs_ago <= 30)
                        {
                            ui_log(
                                "autoconnect: peer is already linking this machine; arming our half on their live link",
                            );
                            return;
                        }
                    }
                    _ => break,
                }
                std::thread::sleep(std::time::Duration::from_millis(150));
            }
            if child_running(&session) {
                return;
            }
            let user_cfg = kvm_core::Config::load(&data_dir.join("config.json")).ok();
            let daemon_peers = match control_request(ControlRequest::ListPeers) {
                Ok(ControlResponse::Peers(p)) => p,
                _ => Vec::new(),
            };
            let user_peers = kvm_protocol::pairing::PeerBook::load_or_create(&data_dir)
                .map(|b| b.peers)
                .unwrap_or_default();
            // Ensure both peer books share all known pins and addresses.
            for p in &daemon_peers {
                ensure_user_pin(&p.fingerprint_hex, &p.name, p.address.as_deref());
            }
            for p in &user_peers {
                if !daemon_peers
                    .iter()
                    .any(|dp| dp.fingerprint_hex == p.fingerprint_hex)
                {
                    pin_daemon_peer(&p.fingerprint_hex, &p.name, p.address.as_deref());
                }
            }
            let target_address = status
                .auto_connect_address
                .clone()
                .filter(|a| !a.trim().is_empty())
                .or_else(|| {
                    user_cfg
                        .and_then(|c| c.auto_connect_address)
                        .filter(|a| !a.trim().is_empty())
                })
                .or_else(|| {
                    status
                        .sessions
                        .first()
                        .map(|s| s.address.clone())
                        .filter(|a| !a.trim().is_empty())
                })
                .or_else(|| {
                    status
                        .recent_inbound
                        .first()
                        .map(|r| r.address.clone())
                        .filter(|a| !a.trim().is_empty())
                })
                .or_else(|| {
                    daemon_peers
                        .iter()
                        .find_map(|p| p.address.clone())
                        .filter(|a| !a.trim().is_empty())
                })
                .or_else(|| {
                    user_peers
                        .iter()
                        .find_map(|p| p.address.clone())
                        .filter(|a| !a.trim().is_empty())
                })
                .or_else(|| {
                    if !daemon_peers.is_empty() || !user_peers.is_empty() {
                        Some(format!("0.0.0.0:{}", kvm_protocol::DEFAULT_PORT))
                    } else {
                        None
                    }
                });
            let Some(address) = target_address else {
                return;
            };
            // One Disconnect in this app run shuts the startup autolink for
            // this peer: the link re-appears only after a quit + relaunch
            // (or an explicit Connect).
            if autoconnect_banned(&address) {
                ui_log(&format!(
                    "autoconnect: suppressed by this session's Disconnect | {address} stays down until TheKVM is relaunched"
                ));
                return;
            }
            if child_running(&session) {
                return;
            }
            ui_log(&format!("autoconnect: startup auto-linking to {address}"));
            if !address.starts_with("0.0.0.0:") {
                set_peer_address_field(&weak, &address);
                remember_auto_connect_peer(&data_dir, &address);
            }
            set_link_connecting(&weak, true);
            spawn_session(&weak, &session, &pending, &data_dir, address);
        });
    }

    // Poll thread owns no UI handles (see NOTE inside the loop); everything
    // it needs is cloned here.
    let poll_weak = weak.clone();
    std::thread::spawn(move || {
        let weak = poll_weak;
        let mut consecutive_failures: u32 = 0;
        let mut was_failing = false;
        // Countdown to the next background LAN scan (see below): ~15s.
        let mut auto_scan_in: u32 = 1;
        let mut cached_peers: Vec<kvm_protocol::pairing::Peer> = Vec::new();
        let mut last_peer_count: usize = usize::MAX;
        let mut last_link_running = false;
        // This computer's role, refreshed from every status poll so the
        // arrangement mesh can draw role-accurate crossing arrows.
        let mut our_mode = Mode::Bidirectional;
        let mut peer_refresh_ticks: u32 = 0;
        let mut mirror_ticks: u32 = 0;
        ui_log("poll thread started");
        loop {
            let iteration = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                match control_request(ControlRequest::Status) {
                    Ok(ControlResponse::Status(status)) => {
                        // ---- Auto reconnect -------------------------------
                        // The startup link is not infinite. A restart, an
                        // ended session, or a peer Disconnect ban kills it —
                        // and without this block BOTH sides sit "Not
                        // connected" forever. The poll re-arms a silent
                        // dial to the remembered peer with backoff; an
                        // explicit Disconnect clears the remembered address
                        // (and bans the peer for the run) so it never fights
                        // a deliberate disconnect.
                        if status.auto_connect_enabled
                            && status.active_session_count == 0
                            && status.prelogin_link_id.is_none()
                        {
                            let ceremony_open = pending_for_poll
                                .lock()
                                .ok()
                                .is_some_and(|slot| slot.is_some());
                            let session_running = session_for_poll
                                .lock()
                                .ok()
                                .is_some_and(|slot| slot.is_some());
                            if !ceremony_open && !session_running {
                                if let Some(address) = status
                                    .auto_connect_address
                                    .clone()
                                    .filter(|a| !a.trim().is_empty())
                                {
                                    if !autoconnect_banned(&address) {
                                        let now_ms = std::time::SystemTime::now()
                                            .duration_since(std::time::UNIX_EPOCH)
                                            .map(|d| d.as_millis() as u64)
                                            .unwrap_or(0);
                                        let next_allowed = AUTOLINK_RETRY_AT_MS
                                            .load(std::sync::atomic::Ordering::Relaxed);
                                        if now_ms >= next_allowed {
                                            let attempt = AUTOLINK_RETRY_ATTEMPTS
                                                .load(std::sync::atomic::Ordering::Relaxed)
                                                .saturating_add(1);
                                            AUTOLINK_RETRY_ATTEMPTS.store(
                                                attempt,
                                                std::sync::atomic::Ordering::Relaxed,
                                            );
                                            let backoff = if attempt <= 2 {
                                                AUTOLINK_RETRY_INITIAL_MS
                                            } else {
                                                AUTOLINK_RETRY_BACKOFF_MS
                                            };
                                            AUTOLINK_RETRY_AT_MS.store(
                                                now_ms.saturating_add(backoff),
                                                std::sync::atomic::Ordering::Relaxed,
                                            );
                                            ui_log(&format!(
                                                "autoconnect: reconnecting remembered peer {address} (attempt {attempt})"
                                            ));
                                            set_link_connecting(&weak, true);
                                            spawn_session(
                                                &weak,
                                                &session_for_poll,
                                                &pending_for_poll,
                                                &link_dir,
                                                address,
                                            );
                                        }
                                    }
                                }
                            }
                        }
                        if status.active_session_count > 0 {
                            AUTOLINK_RETRY_ATTEMPTS.store(0, std::sync::atomic::Ordering::Relaxed);
                        }
                        // Received-grid mirror (split daemon/user dirs):
                        // a mesh pushed BY a peer lands in the daemon
                        // config; this machine's sender child reads the
                        // user config — mirror the layout across so its
                        // routing sees the same spatial grid.
                        mirror_ticks = mirror_ticks.saturating_add(1);
                        if mirror_ticks % 10 == 0 {
                            mirror_received_layout();
                        }
                        let code_state = if status.pairing_code.is_empty() {
                            "station code unset"
                        } else {
                            "station code set"
                        };
                        if was_failing {
                            was_failing = false;
                            ui_log(&format!(
                                "poll: daemon reachable again after failures ({} peers, {code_state})",
                                status.peer_count
                            ));
                        }
                        if !POLL_FIRST_OK.swap(true, std::sync::atomic::Ordering::Relaxed) {
                            ui_log(&format!(
                                "poll: first status ok ({} peers, {code_state})",
                                status.peer_count
                            ));
                        }
                        consecutive_failures = 0;
                        POLL_FAIL_COUNT.store(0, std::sync::atomic::Ordering::Relaxed);
                        ensure_link_arrangement();
                        let link_running = session_for_poll
                            .lock()
                            .ok()
                            .is_some_and(|slot| slot.is_some());
                        peer_refresh_ticks = peer_refresh_ticks.wrapping_add(1);
                        if status.peer_count != last_peer_count
                            || link_running != last_link_running
                            || peer_refresh_ticks.is_multiple_of(5)
                        {
                            last_link_running = link_running;
                            refresh_arrangement(&weak, link_running);
                        }
                        follow_link(
                            &weak,
                            &status,
                            &session_for_poll,
                            &pending_for_poll,
                            &link_dir,
                            &last_inbound_state,
                            &last_dialback_state,
                            &last_link_seen_state,
                            &epoch_hold_state,
                        );
                        let peer_ended_ours = session_for_poll.lock().ok().and_then(|slot| {
                            slot.as_ref()
                                .and_then(|session| session.link_id)
                                .filter(|id| status.peer_ended_links.contains(id))
                        });
                        if let Some(link_id) = peer_ended_ours {
                            stop_session(&weak, &session_for_poll, "Peer disconnected");
                            ui_log(&format!(
                                "link: peer ended epoch {link_id} | our side down too"
                            ));
                            set_status(&weak, "Peer disconnected | link down on both sides".into());
                        }
                        let port = status.listen_port;
                        let fingerprint = status.fingerprint_hex.clone();
                        let peer_count = status.peer_count;
                        our_mode = status.mode;
                        set_daemon_status(&weak, status);
                        refresh_invite(&weak, &invite_state, port, &fingerprint);
                        if peer_count != last_peer_count || peer_refresh_ticks.is_multiple_of(5) {
                            if let Ok(ControlResponse::Peers(peers)) =
                                control_request(ControlRequest::ListPeers)
                            {
                                last_peer_count = peer_count;
                                if peers != cached_peers {
                                    cached_peers = peers.clone();
                                    set_peer_list(&weak, peers);
                                }
                            }
                        }
                        if let Ok(ControlResponse::PendingPairings(pairings)) =
                            control_request(ControlRequest::ListPendingPairings)
                        {
                            // Log arrivals and clears: "UI knew but didn't show" vs
                            // "UI never knew" must always be answerable from ui.log.
                            let count = pairings.len();
                            let prev = LAST_INCOMING_COUNT
                                .swap(count, std::sync::atomic::Ordering::Relaxed);
                            if prev != count {
                                ui_log(&format!("poll: {count} incoming pairing(s) listed"));
                            }
                            if prev != count || count > 0 {
                                set_incoming_pairing(&weak, pairings);
                            }
                        }
                        if let Ok(ControlResponse::PendingLinks(links)) =
                            control_request(ControlRequest::ListPendingLinks)
                        {
                            // Our own link's other half never pops: the peer's
                            // dial-back carries the epoch WE minted, so
                            // approve it silently (logged) instead of asking
                            // the local human to approve their own link.
                            let outbound_epoch = session_for_poll
                                .lock()
                                .ok()
                                .and_then(|slot| slot.as_ref().and_then(|session| session.link_id));
                            let mut visible = Vec::new();
                            for link in links {
                                if link.link_id.is_some() && link.link_id == outbound_epoch {
                                    ui_log(&format!(
                                        "link: approved our own outbound epoch {} silently (dial-back half)",
                                        link.link_id.unwrap_or(0)
                                    ));
                                    let _ = control_request(ControlRequest::ApproveLink {
                                        fingerprint_hex: link.fingerprint_hex.clone(),
                                        link_id: link.link_id,
                                    });
                                    continue;
                                }
                                visible.push(link);
                            }
                            let count = visible.len();
                            let prev = LAST_INCOMING_LINK_COUNT
                                .swap(count, std::sync::atomic::Ordering::Relaxed);
                            if prev != count {
                                ui_log(&format!("poll: {count} incoming link(s) listed"));
                            }
                            if let Ok(mut slot) = pending_links_for_poll.lock() {
                                *slot = visible.clone();
                            }
                            if prev != count || count > 0 {
                                set_incoming_link(&weak, visible);
                            }
                        }
                    }
                    Ok(other) => {
                        consecutive_failures += 1;
                        was_failing = true;
                        ui_log(&format!("poll: unexpected daemon status: {other:?}"));
                        if poll_should_mark_offline(consecutive_failures) {
                            set_daemon_offline(
                                &weak,
                                format!("Unexpected daemon status: {other:?}"),
                            );
                        }
                        clear_invite(&weak, &invite_state);
                        set_local_address_direct(&weak);
                    }
                    Err(error) => {
                        consecutive_failures += 1;
                        was_failing = true;
                        let failure = classify_control_error(&error);
                        match failure {
                            ControlFailure::Missing => {
                                // No daemon endpoint at all: start a user-session
                                // daemon next to this app so launching TheKVM always
                                // yields a working app, then keep polling until its
                                // control endpoint appears.
                                let mut attempt = false;
                                if let Ok(mut slot) = autostart_state.lock() {
                                    let due = slot
                                        .map(|last| {
                                            last.elapsed() >= std::time::Duration::from_secs(15)
                                        })
                                        .unwrap_or(true);
                                    if due {
                                        *slot = Some(std::time::Instant::now());
                                        attempt = true;
                                    }
                                }
                                if attempt {
                                    match ensure_user_daemon() {
                                        Ok(()) => {
                                            ui_log("poll: no daemon endpoint; started user-session daemon");
                                            set_status(
                                        &weak,
                                        "Background service was not running; started it, connecting…"
                                            .into(),
                                    )
                                        }
                                        Err(start_error) => {
                                            ui_log(&format!(
                                                "poll: daemon autostart failed: {start_error}"
                                            ));
                                            if poll_should_mark_offline(consecutive_failures) {
                                                set_daemon_offline(
                                                    &weak,
                                                    format!("Daemon not started: {start_error}"),
                                                );
                                            }
                                        }
                                    }
                                }
                            }
                            ControlFailure::AccessDenied => {
                                // A daemon owns this machine but this session may not
                                // reach it (Linux: desktop session predates the
                                // `thekvm` group). Never spawn a second daemon here:
                                // it would steal port 42110 from the real service.
                                ui_log("poll: access denied to daemon control endpoint");
                                set_daemon_offline(
                                    &weak,
                                    control_denied_status(
                                        &error,
                                        "Access denied to the background service",
                                    ),
                                );
                            }
                            ControlFailure::Busy => {
                                // Daemon alive, pipe pool saturated. Keep the
                                // last-known connected/session state; only a
                                // full minute of continuous busy is treated as
                                // a wedged service the user must restart.
                                let failure = POLL_FAIL_COUNT
                                    .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                                if failure == 0 || failure.is_multiple_of(60) {
                                    ui_log(&format!(
                                        "poll: daemon control pipe busy ({failure} consecutive); daemon alive, retrying"
                                    ));
                                }
                                if failure == 0 {
                                    set_status(
                                        &weak,
                                        "Background service is busy — retrying…".into(),
                                    );
                                }
                                if consecutive_failures >= 60 {
                                    set_daemon_offline(
                                        &weak,
                                        "Background service is not responding. Press Start service to restart it.".into(),
                                    );
                                }
                            }
                            ControlFailure::Other(message) => {
                                // One line per transition and then one every
                                // minute, not one per second for days: this
                                // used to bury the journal on a wedged link.
                                let failure = POLL_FAIL_COUNT
                                    .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                                if failure == 0 || failure.is_multiple_of(60) {
                                    ui_log(&format!(
                                        "poll: daemon control failed ({failure} consecutive): {message}"
                                    ));
                                }
                                if poll_should_mark_offline(consecutive_failures) {
                                    set_daemon_offline(
                                        &weak,
                                        format!("Daemon not started: {message}"),
                                    );
                                }
                            }
                        }
                        clear_invite(&weak, &invite_state);
                        set_local_address_direct(&weak);
                    }
                }
                // The supervised `connect` process retries internally, so an exit
                // always means the session ended abnormally (or was disconnected,
                // which clears the slot first). Surface it instead of silently
                // showing a stale "connected" state. The verified flag keeps the
                // message honest: a child that never reported `established` never
                // connected, so say so instead of implying a live session dropped.
                if let Ok(mut slot) = session_for_poll.lock() {
                    if let Some(session) = slot.as_mut() {
                        match session.child.try_wait() {
                            Ok(Some(status)) => {
                                let address = session.address.clone();
                                let verified =
                                    session.verified.load(std::sync::atomic::Ordering::Relaxed);
                                *slot = None;
                                report_session_exit(&weak, &address, verified, &status);
                            }
                            Ok(None) => {}
                            Err(error) => {
                                let address = session.address.clone();
                                *slot = None;
                                set_session(&weak, None);
                                set_status(&weak, format!("Connection to {address} lost: {error}"));
                            }
                        }
                    }
                }
                // Automatic LAN discovery (Settings, default on): every ~15s
                // while no link runs, refresh the device lists in the
                // background. Listing only — never autofills, never dials.
                // Skipped while a link runs so scans never disturb a drive.
                // The first scan fires on the second poll tick so the card
                // at the top of the Connect tab populates right after
                // startup (plus the dedicated startup scan below).
                if auto_scan_in == 0 {
                    auto_scan_in = 20;
                    let wanted = kvm_core::Config::load(&link_dir.join("config.json"))
                        .map(|config| config.auto_discover)
                        .unwrap_or(true);
                    if wanted && scan_in_flight() {
                        // A previous scan is still running; try again soon.
                        auto_scan_in = 5;
                    } else if wanted {
                        let scan_weak = weak.clone();
                        let scan_peers = discovered_for_poll.clone();
                        let linked_fp = status_peer_fingerprint();
                        let our_m = our_mode;
                        std::thread::Builder::new()
                            .name("thekvm-auto-scan".into())
                            .spawn(move || {
                                set_scan_in_flight(true);
                                set_discovery_scanning(&scan_weak, true);
                                let found_full = scan_lan_devices_full();
                                set_discovery_scanning(&scan_weak, false);
                                // Remember the linked peer's advertised role so the
                                // arrangement arrows reflect what BOTH computers
                                // allow (both ways -> two arrows, server/client ->
                                // one arrow in that direction). Runs whether or not
                                // a link is live, off the poll thread, so the
                                // arrowheads never show a stale role.
                                if let Some(mode) = found_full
                                    .iter()
                                    .find(|(_, _, fp, _, _)| {
                                        Some(fp.as_str()) == linked_fp.as_deref()
                                    })
                                    .map(|(_, _, _, mode, _)| *mode)
                                {
                                    set_arrangement_modes(&scan_weak, our_m, mode);
                                }
                                let found: RosterRows = found_full
                                    .into_iter()
                                    .map(|(label, address, fingerprint, _, android)| {
                                        (
                                            label,
                                            address,
                                            fingerprint,
                                            android,
                                            kvm_protocol::pairing::SPEED_FINE_NEUTRAL,
                                            kvm_protocol::pairing::SPEED_FINE_NEUTRAL,
                                        )
                                    })
                                    .collect();
                                // Publish EVERY scan result, including an
                                // empty one. The old code only stored
                                // non-empty results, so a peer whose app was
                                // killed stayed in Nearby devices (and in the
                                // tap-to-connect list) forever: the empty
                                // scans that proved it gone were discarded.
                                // Change detection compares address AND
                                // fingerprint, so a reinstalled peer (new
                                // fingerprint, same IP) also counts.
                                let changed = {
                                    let old_addrs = scan_peers
                                        .lock()
                                        .map(|slot| {
                                            let mut addrs = slot.clone();
                                            addrs.sort();
                                            addrs
                                        })
                                        .unwrap_or_default();
                                    let mut new_addrs: Vec<String> = found
                                        .iter()
                                        .map(|(_, addr, _, _, _, _)| addr.clone())
                                        .collect();
                                    new_addrs.sort();
                                    let old_fps = roster_discovered_slot()
                                        .lock()
                                        .map(|rows| {
                                            let mut fps: Vec<String> = rows
                                                .iter()
                                                .map(|(_, _, fp, _, _, _)| fp.clone())
                                                .collect();
                                            fps.sort();
                                            fps
                                        })
                                        .unwrap_or_default();
                                    let mut new_fps: Vec<String> = found
                                        .iter()
                                        .map(|(_, _, fp, _, _, _)| fp.clone())
                                        .collect();
                                    new_fps.sort();
                                    old_addrs != new_addrs || old_fps != new_fps
                                };
                                if changed {
                                    if found.is_empty() {
                                        ui_log(
                                            "discovery: auto-scan found no devices; nearby list cleared",
                                        );
                                    } else {
                                        ui_log(&format!(
                                            "discovery: auto-scan found {} device(s): {}",
                                            found.len(),
                                            found
                                                .iter()
                                                .map(|(label, _, _, _, _, _)| label.clone())
                                                .collect::<Vec<_>>()
                                                .join("; ")
                                        ));
                                        // A newly detected computer must be visible
                                        // even if the card was hidden earlier: only
                                        // an UNCHANGED set respects the user's x.
                                        set_discovery_card(&scan_weak, true);
                                    }
                                    store_discovered(&scan_weak, &scan_peers, found, false);
                                }
                                set_scan_in_flight(false);
                            })
                            .ok();
                    }
                } else {
                    auto_scan_in -= 1;
                }
            })); // end catch_unwind for one poll iteration
            if iteration.is_err() {
                consecutive_failures += 1;
                was_failing = true;
                ui_log("poll: iteration panicked and was caught; continuing");
            }
            // Status is intentionally polled instead of pushed over the local
            // endpoint so the UI also recovers cleanly when the privileged daemon
            // restarts, upgrades, or changes active sessions. After sustained
            // failure, back off so a dead endpoint cannot churn threads: the
            // Start button and any later poll still retry.
            if consecutive_failures == 10 {
                ui_log("poll: 10 consecutive failures; backing off to 5s intervals");
            }
            std::thread::sleep(std::time::Duration::from_secs(
                if consecutive_failures >= 10 { 5 } else { 1 },
            ));
        }
    });

    /// A `SetConfig` that changes ONLY the auto-connect fields: every other
    /// setting is read back from the live daemon config first, so a
    /// one-switch press can never silently reset the role, clipboard, or
    /// transport behind the user's back.
    fn only_auto_connect(
        current: &kvm_core::Config,
        address: Option<String>,
        clear: bool,
        enabled: bool,
    ) -> ControlRequest {
        ControlRequest::SetConfig {
            device_name: Some(current.device_name.clone()),
            mode: Some(current.mode),
            allow_lock_screen_control: Some(current.allow_lock_screen_control),
            allow_prelogin_auto_connect: None,
            listen_port: None,
            layout: None,
            auto_connect_address: address,
            clear_auto_connect: clear,
            clipboard_enabled: Some(current.clipboard_enabled),
            clipboard_max_mb: None,
            edge_mode: None,
            transport: None,
            reverse_scroll: None,
            auto_discover: None,
            double_edge_style: None,
            auto_connect_enabled: Some(enabled),
            manual_control_enabled: None,
            hotkey_switch_enabled: None,
        }
    }

    /// One-line, user-shaped outcome of a control request, for the switch
    /// note and the log.
    fn describe_control_outcome(outcome: Result<ControlResponse>, action: &str) -> String {
        match outcome {
            Ok(ControlResponse::Error { message }) => {
                format!("The daemon refused to {action} this: {message}")
            }
            Ok(other) => format!("Unexpected daemon response: {other:?}"),
            Err(error) => format!("Could not {action} this: {error}"),
        }
    }

    /// Settle the auto-connect switch after an attempt: the switch follows
    /// the persisted state, the note says what happened.
    fn finish_auto_connect(weak: &slint::Weak<AppWindow>, on: bool, note: String) {
        if let Some(ui) = weak.upgrade() {
            ui.set_auto_connect_on_start(on);
            ui.set_auto_connect_known(on);
            ui.set_auto_connect_note(note.into());
            ui.set_auto_connect_busy(false);
        }
    }

    let weak = ui.as_weak();
    let pending_for_connect = pending_pair.clone();
    let connect_data_dir = startup_dir.clone();
    let connect_session = session_state.clone();
    ui.on_connect_to(move |address, code| {
        let code = code.trim().to_owned();
        // First-connect loading animation (see link-connecting): the
        // spinner runs until the session display settles — and the
        // daemon gates crossings until edge-ready, so the first push
        // after it rides the warmed stream.
        set_link_connecting(&weak, true);
        start_session_flow(
            &weak,
            &pending_for_connect,
            &connect_data_dir,
            &connect_session,
            address.to_string(),
            (!code.is_empty()).then_some(code),
        );
    });

    // Login auto-start (Problem 3: "the app starts by itself when I log
    // in"). The state lives in the OS (Startup-folder shortcut on
    // Windows, XDG autostart entry / Hidden=true mask on desktops), so
    // the switch is re-read after every change and a failure is SHOWN:
    // the checkbox must never claim a state the machine does not have.
    {
        let weak = ui.as_weak();
        ui.on_apply_autostart(move |requested| {
            let weak = weak.clone();
            if let Some(ui) = weak.upgrade() {
                ui.set_autostart_busy(true);
            }
            let result = kvm_platform::autostart::set_enabled(requested);
            let (now_enabled, note) = match (&result, kvm_platform::autostart::enabled()) {
                (Ok(()), Ok(now)) => (
                    now,
                    if now {
                        "TheKVM will start when you log in.".to_owned()
                    } else {
                        "TheKVM will not start at login.".to_owned()
                    },
                ),
                (Ok(()), Err(error)) => (requested, format!("Cannot read login state: {error}")),
                (Err(error), _) => (
                    !requested,
                    format!("Cannot change login auto-start: {error}"),
                ),
            };
            match &result {
                Ok(()) => ui_log(&format!(
                    "autostart: login auto-start now {now_enabled} (requested {requested})"
                )),
                Err(error) => ui_log(&format!("autostart: {error}")),
            }
            if let Some(ui) = weak.upgrade() {
                ui.set_autostart_enabled(now_enabled);
                ui.set_autostart_note(note.into());
                ui.set_autostart_busy(false);
            }
        });
    }

    // Auto-reconnect (enabled by default): automatically connects to paired
    // peers on startup and across restarts/lockscreens/IP changes.
    {
        let weak = ui.as_weak();
        let auto_data_dir = startup_dir.clone();
        ui.on_apply_auto_connect(move |wanted| {
            let weak = weak.clone();
            if let Some(ui) = weak.upgrade() {
                ui.set_auto_connect_busy(true);
            }
            let current = match control_request(ControlRequest::GetConfig) {
                Ok(ControlResponse::Config(config)) => config,
                Ok(other) => {
                    finish_auto_connect(&weak, false, format!("Cannot read settings: {other:?}"));
                    return;
                }
                Err(error) => {
                    finish_auto_connect(&weak, false, format!("Settings unreachable: {error}"));
                    return;
                }
            };
            if !wanted {
                match control_request(only_auto_connect(&current, None, true, false)) {
                    Ok(ControlResponse::Applied { .. }) => {
                        let path = auto_data_dir.join("config.json");
                        if let Ok(mut ucfg) = kvm_core::Config::load(&path) {
                            ucfg.auto_connect_enabled = false;
                            ucfg.auto_connect_address = None;
                            let _ = ucfg.save(&path);
                        }
                        ui_log("auto-connect: disabled; the next start stays local");
                        finish_auto_connect(
                            &weak,
                            false,
                            "TheKVM starts local and waits for you to connect.".to_owned(),
                        );
                    }
                    other => {
                        let message = describe_control_outcome(other, "clear");
                        ui_log(&format!("auto-connect: {message}"));
                        finish_auto_connect(&weak, current.auto_connect_enabled, message);
                    }
                }
                return;
            }
            let address = current
                .auto_connect_address
                .clone()
                .filter(|a| !a.trim().is_empty())
                .or_else(|| match control_request(ControlRequest::ListPeers) {
                    Ok(ControlResponse::Peers(peers)) => peers.into_iter().find_map(|p| p.address),
                    _ => None,
                })
                .or_else(|| {
                    kvm_protocol::pairing::PeerBook::load_or_create(&auto_data_dir)
                        .ok()
                        .and_then(|b| b.peers.into_iter().find_map(|p| p.address))
                });
            match control_request(only_auto_connect(&current, address.clone(), false, true)) {
                Ok(ControlResponse::Applied { .. }) => {
                    let path = auto_data_dir.join("config.json");
                    if let Ok(mut ucfg) = kvm_core::Config::load(&path) {
                        ucfg.auto_connect_enabled = true;
                        if address.is_some() {
                            ucfg.auto_connect_address = address.clone();
                        }
                        let _ = ucfg.save(&path);
                    }
                    let note = match &address {
                        Some(addr) => format!("Reconnects to {addr} at startup."),
                        None => {
                            "Auto-connect enabled: will reconnect to paired computers at startup."
                                .to_owned()
                        }
                    };
                    ui_log(&format!("auto-connect: enabled ({note})"));
                    finish_auto_connect(&weak, true, note);
                }
                other => {
                    let message = describe_control_outcome(other, "save");
                    ui_log(&format!("auto-connect: {message}"));
                    finish_auto_connect(&weak, false, message);
                }
            }
        });
    }

    let weak = ui.as_weak();
    let role_session = session_state.clone();
    let role_pending = pending_pair.clone();
    let role_dir = startup_dir.clone();
    let role_inbound = last_inbound.clone();
    ui.on_set_role(move |role| {
        let weak = weak.clone();
        let role_session = role_session.clone();
        let role_pending = role_pending.clone();
        let role_dir = role_dir.clone();
        let role_inbound = role_inbound.clone();
        ui_log(&format!("role button pressed: {role}"));
        // Instant local feedback: the press always lands, even if the daemon
        // turns out to be unreachable. The result overwrites this below.
        set_role_applying(&weak, true);
        set_status(&weak, "Applying role…".into());
        std::thread::spawn(move || {
            let requested = match role {
                1 => Mode::ServerClient,
                2 => Mode::ClientOnly,
                _ => Mode::Bidirectional,
            };
            // Read-modify-write against the live daemon config so pressing a
            // role button only ever changes the role, never anything else.
            // Every outcome is logged: a silent press must be impossible.
            let current = match control_request(ControlRequest::GetConfig) {
                Ok(ControlResponse::Config(config)) => config,
                Ok(other) => {
                    set_role_applying(&weak, false);
                    ui_log(&format!("role change: cannot read settings: {other:?}"));
                    set_status(&weak, format!("Cannot read settings: {other:?}"));
                    return;
                }
                Err(error) => {
                    set_role_applying(&weak, false);
                    ui_log(&format!("role change: settings unreadable: {error:#}"));
                    set_status(&weak, control_denied_status(&error, "Background service unreachable"));
                    return;
                }
            };
            match control_request(ControlRequest::SetConfig {
                device_name: Some(current.device_name.clone()),
                mode: Some(requested),
                allow_lock_screen_control: Some(current.allow_lock_screen_control),
                allow_prelogin_auto_connect: None,
                listen_port: None,
                layout: None,
                auto_connect_address: current.auto_connect_address.clone(),
                clear_auto_connect: current.auto_connect_address.is_none(),
                clipboard_enabled: Some(current.clipboard_enabled),
                clipboard_max_mb: None,
                edge_mode: None,
                transport: None,
                reverse_scroll: None,
                auto_discover: None,
                double_edge_style: None,
                auto_connect_enabled: None,
                manual_control_enabled: None,
                hotkey_switch_enabled: None,
            }) {
                Ok(ControlResponse::Applied { .. }) => {
                    set_role_applying(&weak, false);
                    set_role_applied(&weak);
                    mirror_user_config(
                        &current.device_name,
                        requested,
                        current.allow_lock_screen_control,
                        current.clipboard_enabled,
                        None,
                        None,
                        Some(current.edge_mode),
                        None,
                        None,
                        None,
                        None,
                        None,
                    );
                    ui_log(&format!("role applied: {}", role_name(requested)));
                    // Update the green role text from the authoritative
                    // Applied result now; the poll refreshes it again when
                    // healthy.
                    set_role_display(&weak, requested);
                    // One-way roles silently strand the other direction
                    // (the classic trap: "Server" reads as "drive the peer"
                    // but also rejects every incoming session, so the peer
                    // can never drive back). When a link is live, say the
                    // cost out loud at press time.
                    let mut one_way_cost = String::new();
                    if requested != Mode::Bidirectional {
                        let inbound = match control_request(ControlRequest::Status) {
                            Ok(ControlResponse::Status(status)) => status.sessions.first().cloned(),
                            _ => None,
                        };
                        if let Some(link) = inbound {
                            one_way_cost = match requested {
                                Mode::ServerClient => format!(
                                    " {} can no longer drive this computer | switch back to Both ways to restore two-way control.",
                                    link.node_name
                                ),
                                _ => format!(
                                    " This computer can no longer drive {} | switch back to Both ways to restore two-way control.",
                                    link.node_name
                                ),
                            };
                            ui_log(&format!(
                                "role change: one-way role with a live link:{one_way_cost}"
                            ));
                        }
                    }
                    // Edge control drives under a role contract: a role
                    // change re-links at once (progress spinner included)
                    // rather than driving under a stale one or stranding
                    // the user on a dead "Link stopped" line.
                    relink_with_new_settings(
                        &weak,
                        &role_session,
                        &role_pending,
                        &role_dir,
                        &role_inbound,
                        format!("Role set: {}.{one_way_cost}", role_name(requested)),
                        requested != Mode::ClientOnly,
                    );
                }
                Ok(ControlResponse::Error { message }) => {
                    set_role_applying(&weak, false);
                    ui_log(&format!("role change refused: {message}"));
                    set_status(&weak, message)
                }
                Ok(other) => {
                    set_role_applying(&weak, false);
                    ui_log(&format!("role change unexpected: {other:?}"));
                    set_status(&weak, format!("Unexpected daemon response: {other:?}"))
                }
                Err(error) => {
                    set_role_applying(&weak, false);
                    ui_log(&format!("role change failed: {error}"));
                    set_status(&weak, format!("Cannot set role: {error}"))
                }
            }
        });
    });

    let weak = ui.as_weak();
    let edge_session = session_state.clone();
    ui.on_set_edge_mode(move |index| {
        let weak = weak.clone();
        let edge_session = edge_session.clone();
        let (requested_mode, requested_style) = edge_choice_from_index(index);
        ui_log(&format!(
            "edge button pressed: {}",
            edge_choice_name(requested_mode, requested_style)
        ));
        set_edge_applying(&weak, true);
        std::thread::spawn(move || {
            // Read-modify-write so the toggle only ever changes the edge
            // discipline, never anything else.
            let current = match control_request(ControlRequest::GetConfig) {
                Ok(ControlResponse::Config(config)) => config,
                Ok(other) => {
                    set_edge_applying(&weak, false);
                    ui_log(&format!("edge change: cannot read settings: {other:?}"));
                    set_status(&weak, format!("Cannot read settings: {other:?}"));
                    return;
                }
                Err(error) => {
                    set_edge_applying(&weak, false);
                    ui_log(&format!("edge change: settings unreadable: {error:#}"));
                    set_status(
                        &weak,
                        control_denied_status(&error, "Background service unreachable"),
                    );
                    return;
                }
            };
            match control_request(ControlRequest::SetConfig {
                device_name: Some(current.device_name.clone()),
                mode: Some(current.mode),
                allow_lock_screen_control: Some(current.allow_lock_screen_control),
                allow_prelogin_auto_connect: None,
                listen_port: None,
                layout: None,
                auto_connect_address: current.auto_connect_address.clone(),
                clear_auto_connect: current.auto_connect_address.is_none(),
                clipboard_enabled: Some(current.clipboard_enabled),
                clipboard_max_mb: None,
                edge_mode: Some(requested_mode),
                transport: None,
                reverse_scroll: None,
                auto_discover: None,
                double_edge_style: Some(requested_style),
                auto_connect_enabled: None,
                manual_control_enabled: None,
                hotkey_switch_enabled: None,
            }) {
                Ok(ControlResponse::Applied { .. }) => {
                    mirror_user_config(
                        &current.device_name,
                        current.mode,
                        current.allow_lock_screen_control,
                        current.clipboard_enabled,
                        None,
                        None,
                        Some(requested_mode),
                        None,
                        None,
                        None,
                        Some(requested_style),
                        None,
                    );
                    ui_log(&format!(
                        "edge crossing applied: {}",
                        edge_choice_name(requested_mode, requested_style)
                    ));
                    set_edge_mode_display(&weak, requested_mode, requested_style);
                    refresh_arrangement(&weak, child_running(&edge_session));
                    // Live apply: the supervised child re-reads config.json
                    // and applies the discipline to its next handoff, so no
                    // relink is needed. The tile's donut ends on the child's
                    // `edge-applied` ack (relay) or on this timeout.
                    schedule_edge_applying_timeout(&weak, child_running(&edge_session));
                }
                Ok(ControlResponse::Error { message }) => {
                    set_edge_applying(&weak, false);
                    ui_log(&format!("edge change refused: {message}"));
                    set_status(&weak, message)
                }
                Ok(other) => {
                    set_edge_applying(&weak, false);
                    ui_log(&format!("edge change unexpected: {other:?}"));
                    set_status(&weak, format!("Unexpected daemon response: {other:?}"))
                }
                Err(error) => {
                    set_edge_applying(&weak, false);
                    ui_log(&format!("edge change failed: {error}"));
                    set_status(&weak, format!("Cannot set edge crossing: {error}"))
                }
            }
        });
    });

    let weak = ui.as_weak();
    let scroll_session = session_state.clone();
    let scroll_pending = pending_pair.clone();
    let scroll_dir = startup_dir.clone();
    let scroll_inbound = last_inbound.clone();
    ui.on_set_reverse_scroll(move |wanted| {
        let weak = weak.clone();
        let scroll_session = scroll_session.clone();
        let scroll_pending = scroll_pending.clone();
        let scroll_dir = scroll_dir.clone();
        let scroll_inbound = scroll_inbound.clone();
        set_status(&weak, "Applying scroll direction…".into());
        std::thread::spawn(move || {
            let current = match control_request(ControlRequest::GetConfig) {
                Ok(ControlResponse::Config(config)) => config,
                Ok(other) => {
                    set_status(&weak, format!("Cannot read settings: {other:?}"));
                    return;
                }
                Err(error) => {
                    set_status(
                        &weak,
                        control_denied_status(&error, "Background service unreachable"),
                    );
                    return;
                }
            };
            match control_request(ControlRequest::SetConfig {
                device_name: Some(current.device_name.clone()),
                mode: Some(current.mode),
                allow_lock_screen_control: Some(current.allow_lock_screen_control),
                allow_prelogin_auto_connect: None,
                listen_port: None,
                layout: None,
                auto_connect_address: current.auto_connect_address.clone(),
                clear_auto_connect: current.auto_connect_address.is_none(),
                clipboard_enabled: Some(current.clipboard_enabled),
                clipboard_max_mb: None,
                edge_mode: None,
                transport: None,
                reverse_scroll: Some(wanted),
                auto_discover: None,
                double_edge_style: None,
                auto_connect_enabled: None,
                manual_control_enabled: None,
                hotkey_switch_enabled: None,
            }) {
                Ok(ControlResponse::Applied { .. }) => {
                    mirror_user_config(
                        &current.device_name,
                        current.mode,
                        current.allow_lock_screen_control,
                        current.clipboard_enabled,
                        None,
                        None,
                        None,
                        None,
                        Some(wanted),
                        None,
                        None,
                        None,
                    );
                    let _ = slint::invoke_from_event_loop({
                        let weak = weak.clone();
                        move || {
                            if let Some(ui) = weak.upgrade() {
                                ui.set_reverse_scroll(wanted);
                            }
                        }
                    });
                    ui_log(&format!(
                        "reverse scroll {}",
                        if wanted { "on" } else { "off" }
                    ));
                    // The running child captured under the old direction:
                    // re-link at once under the new one (spinner shows
                    // the progress) — same rule as edge crossing.
                    relink_with_new_settings(
                        &weak,
                        &scroll_session,
                        &scroll_pending,
                        &scroll_dir,
                        &scroll_inbound,
                        if wanted {
                            "Reverse scroll on: mouse + trackpad scroll the opposite way on the peer."
                                .into()
                        } else {
                            "Reverse scroll off: scrolling normally on the peer.".into()
                        },
                        current.mode != Mode::ClientOnly,
                    );
                }
                Ok(ControlResponse::Error { message }) => set_status(&weak, message),
                Ok(other) => set_status(&weak, format!("Unexpected daemon response: {other:?}")),
                Err(error) => set_status(&weak, format!("Cannot set scroll direction: {error}")),
            }
        });
    });

    // Per-peer pointer/scroll speed sliders (0.20x..=4.00x fine hundredths).
    // Slider drags arrive at pointer-move rate, so updates are queued into
    // one persistent coalescing worker instead of spawning a thread per
    // event: the first change is sent immediately (live effect), bursts
    // collapse to the latest values at ~60Hz, and the daemon response's
    // refreshed peer rows update the model immediately so the knob never
    // snaps back to a stale value after release.
    start_peer_speed_worker(ui.as_weak());
    let fine_speed = |value: f32| -> u16 {
        if value.is_finite() {
            ((value * 100.0).round() as i32).clamp(
                i32::from(kvm_protocol::pairing::SPEED_FINE_MIN),
                i32::from(kvm_protocol::pairing::SPEED_FINE_MAX),
            ) as u16
        } else {
            kvm_protocol::pairing::SPEED_FINE_NEUTRAL
        }
    };
    {
        ui.on_set_peer_pointer_speed(move |fingerprint, value| {
            queue_peer_speed_update(PeerSpeedUpdate {
                fingerprint: slint::SharedString::from(fingerprint.clone()).to_string(),
                pointer_fine: Some(fine_speed(value)),
                scroll_fine: None,
            });
        });
    }
    {
        ui.on_set_peer_scroll_speed(move |fingerprint, value| {
            queue_peer_speed_update(PeerSpeedUpdate {
                fingerprint: slint::SharedString::from(fingerprint.clone()).to_string(),
                pointer_fine: None,
                scroll_fine: Some(fine_speed(value)),
            });
        });
    }

    // Transport is cemented to UDP: no selector, no per-link choice. The
    // supervised child and the daemon always dial UDP motion with automatic
    // QUIC fallback per packet; nothing here can select QUIC anymore.

    let _weak = ui.as_weak();
    ui.on_open_log_folder(move || {
        open_log_folder();
    });

    // Logs viewer (Settings > General > Logs): tail the daemon/UI/link
    // journals with a level filter. Registration is cheap; the file
    // reads happen only on open/refresh/level-change.
    {
        let weak = ui.as_weak();
        ui.on_refresh_logs(move || {
            if let Some(ui) = weak.upgrade() {
                let level = ui.get_log_level();
                let (text, path) = read_log_tail(level);
                ui.set_logs_text(SharedString::from(text));
                ui.set_logs_path(SharedString::from(path));
            }
        });
    }
    {
        let weak = ui.as_weak();
        ui.on_set_log_level(move |level| {
            if let Some(ui) = weak.upgrade() {
                ui.set_log_level(level);
                let (text, path) = read_log_tail(level);
                ui.set_logs_text(SharedString::from(text));
                ui.set_logs_path(SharedString::from(path));
            }
        });
    }

    // Guide completion: persist the seen marker (so first-run shows the
    // tour exactly once) and return to wherever it was opened from.
    {
        let weak = ui.as_weak();
        ui.on_guide_done(move || {
            mark_guide_seen();
            if let Some(ui) = weak.upgrade() {
                let back = ui.get_guide_return_view();
                ui.set_view(if back.is_empty() {
                    SharedString::from("main")
                } else {
                    back
                });
                ui.set_guide_page(0);
            }
        });
    }

    let weak = ui.as_weak();
    let disconnect_session = session_state.clone();
    ui.on_disconnect(move || {
        // One daemon call ends the whole outbound link: ban the epoch,
        // drop live inbound sessions from the peer, revoke its approvals,
        // and tell the peer (background). Sent BEFORE the child is killed
        // so a redial landing mid-teardown is already rejected instead of
        // rebuilding the zombie we are tearing down. Trust is untouched —
        // the next Connect mints a fresh epoch.
        let outbound = disconnect_session.lock().ok().and_then(|slot| {
            slot.as_ref()
                .map(|session| (session.address.clone(), session.link_id))
        });
        if let Some((address, link_id)) = outbound {
            // Stop follow_link from re-dialling this peer while the daemon
            // teardown is still in flight (the exact 3ms resurrection).
            tombstone_dialback(&address);
            // One Disconnect shuts auto-connect down for the rest of this
            // app run — the user's request: the link stays dead until they
            // relaunch TheKVM, then auto-connect re-arms.
            ban_autoconnect_permanent(&address);
            let fingerprint = fingerprint_for_address(&data_dir(), &address);
            disconnect_link(fingerprint.as_deref(), Some(&address), link_id);
        }
        stop_session(&weak, &disconnect_session, "Disconnected");
        // Links we never dialed have no supervised child; hang them up too
        // (epoch ban, session drop, peer courtesy in the same call), so one
        // Disconnect ends the whole link on both computers. The daemon
        // reports live sessions, so this stays a single extra round-trip.
        std::thread::spawn(move || {
            if let Ok(ControlResponse::Status(status)) = control_request(ControlRequest::Status) {
                for link in &status.sessions {
                    tombstone_dialback(&link.address);
                    ban_autoconnect_permanent(&link.address);
                    disconnect_link(
                        Some(&link.fingerprint_hex),
                        Some(&link.address),
                        link.link_id,
                    );
                }
            }
        });
    });

    let weak = ui.as_weak();
    ui.on_place_peer_left(move || {
        let weak = weak.clone();
        std::thread::spawn(move || {
            arrange_place_first_peer(&weak, kvm_core::Edge::Left);
        });
    });

    let weak = ui.as_weak();
    ui.on_place_peer_right(move || {
        let weak = weak.clone();
        std::thread::spawn(move || {
            arrange_place_first_peer(&weak, kvm_core::Edge::Right);
        });
    });

    let weak = ui.as_weak();
    ui.on_toggle_theme(move || {
        let dark = !load_dark_mode();
        let _ = std::fs::write(ui_theme_path(), if dark { "dark" } else { "light" });
        let weak = weak.clone();
        let _ = slint::invoke_from_event_loop(move || {
            if let Some(ui) = weak.upgrade() {
                ui.set_dark_mode(dark);
                Theme::get(&ui).set_dark(dark);
                crate::tray::apply_window_theme(dark);
            }
        });
        ui_log(&format!("theme: {}", if dark { "dark" } else { "light" }));
    });

    ui.on_nearby_layout_picked(move |layout| {
        let layout = layout.clamp(0, 2);
        let _ = std::fs::write(nearby_layout_path(), layout.to_string());
        ui_log(&format!("nearby layout: {layout}"));
    });

    let weak = ui.as_weak();
    let mesh_for_toggle = mesh_state.clone();
    ui.on_toggle_multi_node(move || {
        if let Ok(mut state) = mesh_for_toggle.lock() {
            state.multi_node = !state.multi_node;
            save_mesh_state(&state);
            let enabled = state.multi_node;
            let weak = weak.clone();
            let _ = slint::invoke_from_event_loop(move || {
                if let Some(ui) = weak.upgrade() {
                    ui.set_multi_node(enabled);
                }
            });
            ui_log(&format!(
                "multi-node: {}",
                if enabled { "on" } else { "off" }
            ));
        }
    });

    let weak = ui.as_weak();
    let mesh_for_mode = mesh_state.clone();
    ui.on_set_mesh_mode(move |mode| {
        let mode = mode.trim().to_lowercase();
        if !matches!(
            mode.as_str(),
            "bidirectional" | "server_client" | "client_only"
        ) {
            return;
        }
        if let Ok(mut state) = mesh_for_mode.lock() {
            state.mode = mode.clone();
            save_mesh_state(&state);
        }
        let weak = weak.clone();
        let _ = slint::invoke_from_event_loop(move || {
            if let Some(ui) = weak.upgrade() {
                ui.set_mesh_mode(SharedString::from(mode));
            }
        });
    });

    let weak = ui.as_weak();
    let mesh_for_open = mesh_state.clone();
    ui.on_open_mesh_grid(move || {
        refresh_grid_peers(&weak, &mesh_for_open);
        let weak = weak.clone();
        let _ = slint::invoke_from_event_loop(move || {
            if let Some(ui) = weak.upgrade() {
                ui.set_grid_open(true);
            }
        });
    });

    let weak = ui.as_weak();
    ui.on_close_mesh_grid(move || {
        let weak = weak.clone();
        let _ = slint::invoke_from_event_loop(move || {
            if let Some(ui) = weak.upgrade() {
                ui.set_grid_open(false);
            }
        });
    });

    let weak = ui.as_weak();
    let mesh_for_tap = mesh_state.clone();
    ui.on_grid_peer_tap(move |fingerprint| {
        let fingerprint = fingerprint.to_string();
        if let Ok(mut state) = mesh_for_tap.lock() {
            let pending = if state.grid_pending == fingerprint {
                String::new()
            } else {
                fingerprint.clone()
            };
            state.grid_pending = pending;
        }
        let pending = mesh_for_tap
            .lock()
            .ok()
            .map(|state| state.grid_pending.clone())
            .unwrap_or_default();
        let weak = weak.clone();
        let _ = slint::invoke_from_event_loop(move || {
            if let Some(ui) = weak.upgrade() {
                ui.set_grid_pending(SharedString::from(pending));
            }
        });
    });

    let weak = ui.as_weak();
    let mesh_for_cell = mesh_state.clone();
    ui.on_grid_cell_down(move |col, row| {
        let (col, row) = (col, row);
        if !(0..5).contains(&col) || !(0..3).contains(&row) {
            return;
        }
        let mut placed = false;
        let mut dragged = String::new();
        if let Ok(mut state) = mesh_for_cell.lock() {
            let occupant = state
                .entries
                .iter()
                .find(|entry| entry.col == col && entry.row == row)
                .map(|entry| entry.fingerprint.clone());
            if let Some(fingerprint) = occupant {
                state.grid_drag = Some(fingerprint.clone());
                dragged = fingerprint;
            } else if !state.grid_pending.is_empty() {
                let fingerprint = state.grid_pending.clone();
                state.grid_pending = String::new();
                let name = state
                    .entries
                    .iter()
                    .find(|entry| entry.fingerprint == fingerprint)
                    .map(|entry| entry.name.clone())
                    .unwrap_or_else(|| fingerprint[..8.min(fingerprint.len())].to_owned());
                state.entries.retain(|entry| {
                    entry.fingerprint != fingerprint && !(entry.col == col && entry.row == row)
                });
                if state.entries.len() < 15 {
                    state.entries.push(MeshEntry {
                        name,
                        fingerprint,
                        col,
                        row,
                    });
                    save_mesh_state(&state);
                    placed = true;
                }
            }
        }
        if placed {
            refresh_grid_peers(&weak, &mesh_for_cell);
        }
        let (drag, pending, col, row) = {
            let state = mesh_for_cell.lock().ok();
            (
                state
                    .as_ref()
                    .and_then(|state| state.grid_drag.clone())
                    .unwrap_or_default(),
                state
                    .as_ref()
                    .map(|state| state.grid_pending.clone())
                    .unwrap_or_default(),
                col,
                row,
            )
        };
        let weak = weak.clone();
        let _ = slint::invoke_from_event_loop(move || {
            if let Some(ui) = weak.upgrade() {
                ui.set_grid_drag(SharedString::from(drag));
                ui.set_grid_pending(SharedString::from(pending));
                ui.set_hover_col(col);
                ui.set_hover_row(row);
            }
        });
        let _ = dragged;
    });

    let weak = ui.as_weak();
    ui.on_grid_cell_move(move |col, row| {
        let weak = weak.clone();
        let _ = slint::invoke_from_event_loop(move || {
            if let Some(ui) = weak.upgrade() {
                ui.set_hover_col(col);
                ui.set_hover_row(row);
            }
        });
    });

    let weak = ui.as_weak();
    let mesh_for_up = mesh_state.clone();
    ui.on_grid_cell_up(move |col, row| {
        let (col, row) = (col, row);
        let fingerprint = mesh_for_up
            .lock()
            .ok()
            .and_then(|mut state| state.grid_drag.take());
        let placed = match (
            fingerprint,
            !(0..5).contains(&col) || !(0..3).contains(&row),
        ) {
            (Some(fingerprint), false) => {
                if let Ok(mut state) = mesh_for_up.lock() {
                    let name = state
                        .entries
                        .iter()
                        .find(|entry| entry.fingerprint == fingerprint)
                        .map(|entry| entry.name.clone())
                        .unwrap_or_else(|| fingerprint[..8.min(fingerprint.len())].to_owned());
                    state.entries.retain(|entry| {
                        entry.fingerprint != fingerprint && !(entry.col == col && entry.row == row)
                    });
                    if state.entries.len() < 15 {
                        state.entries.push(MeshEntry {
                            name,
                            fingerprint,
                            col,
                            row,
                        });
                        save_mesh_state(&state);
                        true
                    } else {
                        false
                    }
                } else {
                    false
                }
            }
            _ => false,
        };
        if placed {
            refresh_grid_peers(&weak, &mesh_for_up);
        }
        let weak = weak.clone();
        let _ = slint::invoke_from_event_loop(move || {
            if let Some(ui) = weak.upgrade() {
                ui.set_grid_drag(SharedString::new());
                ui.set_hover_col(-1);
                ui.set_hover_row(-1);
            }
        });
    });

    let weak = ui.as_weak();
    let mesh_for_remove = mesh_state.clone();
    ui.on_grid_remove(move |fingerprint| {
        let fingerprint = fingerprint.to_string();
        if let Ok(mut state) = mesh_for_remove.lock() {
            state
                .entries
                .retain(|entry| entry.fingerprint != fingerprint);
            state.grid_drag = None;
            state.grid_pending = String::new();
            save_mesh_state(&state);
        }
        refresh_grid_peers(&weak, &mesh_for_remove);
        let weak = weak.clone();
        let _ = slint::invoke_from_event_loop(move || {
            if let Some(ui) = weak.upgrade() {
                ui.set_grid_drag(SharedString::new());
                ui.set_grid_pending(SharedString::new());
            }
        });
    });

    let weak = ui.as_weak();
    let mesh_for_apply = mesh_state.clone();
    let weak_for_apply = ui.as_weak();
    ui.on_apply_mesh(move || {
        let (placed, mode, flags) = {
            let state = mesh_for_apply.lock().ok();
            match state.as_ref() {
                Some(state) => (
                    state
                        .entries
                        .iter()
                        .filter(|entry| entry.col >= 0 && entry.row >= 0)
                        .cloned()
                        .collect::<Vec<_>>(),
                    state.mode.clone(),
                    (
                        state.horizontal_edges,
                        state.vertical_edges,
                        state.wrap_edges,
                    ),
                ),
                None => (Vec::new(), "bidirectional".to_owned(), (true, true, true)),
            }
        };
        spawn_mesh_push(&weak_for_apply, placed, mode, flags);
    });

    // Spatial axis toggles (Devices multi-node): persist at once, and
    // re-push the arrangement when a grid is already placed so live
    // children pick the new gates up without another Apply press.
    let mesh_for_axes = mesh_state.clone();
    let weak_for_axes = ui.as_weak();
    ui.on_apply_multi_edges(move |horizontal, vertical, wrap| {
        let placed = {
            let mut state = match mesh_for_axes.lock() {
                Ok(guard) => guard,
                Err(_) => return,
            };
            state.horizontal_edges = horizontal;
            state.vertical_edges = vertical;
            state.wrap_edges = wrap;
            save_mesh_state(&state);
            state
                .entries
                .iter()
                .filter(|entry| entry.col >= 0 && entry.row >= 0)
                .cloned()
                .collect::<Vec<_>>()
        };
        if placed.len() >= 2 {
            let mode = mesh_for_axes
                .lock()
                .ok()
                .map(|state| state.mode.clone())
                .unwrap_or_else(|| "bidirectional".to_owned());
            spawn_mesh_push(&weak_for_axes, placed, mode, (horizontal, vertical, wrap));
        } else {
            set_status(
                &weak_for_axes,
                "Spatial edge settings saved | place computers in the grid, then press Apply"
                    .into(),
            );
        }
    });

    let weak = ui.as_weak();
    let pending_for_invite = pending_pair.clone();
    let invite_data_dir = startup_dir.clone();
    let invite_session = session_state.clone();
    ui.on_pair_from_invite(move |invite| {
        let weak = weak.clone();
        match kvm_protocol::invite::parse(&invite) {
            // An invite is just a trusted address: fill the field and run
            // the same connect flow as a typed IP.
            Ok((target, _)) if !target.trim().is_empty() => {
                set_peer_address_field(&weak, &target);
                start_session_flow(
                    &weak,
                    &pending_for_invite,
                    &invite_data_dir,
                    &invite_session,
                    target,
                    None,
                );
            }
            Ok(_) => set_status(
                &weak,
                "Invite has no address; enter the peer's LAN IP manually".into(),
            ),
            Err(error) => set_status(&weak, format!("Invalid invite: {error}")),
        }
    });

    let weak = ui.as_weak();
    let discovered_for_scan = discovered.clone();
    ui.on_discover_lan(move || {
        let weak = weak.clone();
        let discovered_for_scan = discovered_for_scan.clone();
        set_discovery_card(&weak, true);
        set_discovery_scanning(&weak, true);
        set_discovery(
            &weak,
            "Scanning… devices appear below as they answer".into(),
            None,
        );
        std::thread::spawn(move || {
            let found = scan_lan_devices();
            let single = found.len() == 1;
            if found.is_empty() {
                ui_log("discovery: manual scan found nothing");
            } else {
                ui_log(&format!(
                    "discovery: manual scan found {} device(s)",
                    found.len()
                ));
            }
            store_discovered(&weak, &discovered_for_scan, found, single);
            set_discovery_scanning(&weak, false);
        });
    });

    // Nearby-devices card ✕ (top of the Connect tab): hides the card,
    // cancelling the visible scan. Any later Scan re-shows it.
    let weak = ui.as_weak();
    ui.on_hide_discovery(move || {
        set_discovery_card(&weak, false);
        set_discovery_scanning(&weak, false);
        ui_log("discovery: nearby-devices card hidden");
    });
    // Discovery sheet (Settings +): opens the radar panel and starts a
    // scan; closing it hides the panel (results stay cached).
    {
        let weak = ui.as_weak();
        let discovered_for_sheet = discovered.clone();
        ui.on_open_discovery(move || {
            if let Some(ui) = weak.upgrade() {
                ui.set_discovery_open(true);
            }
            set_discovery_scanning(&weak, true);
            set_discovery(
                &weak,
                "Scanning… devices appear below as they answer".into(),
                None,
            );
            let weak = weak.clone();
            let discovered_for_scan = discovered_for_sheet.clone();
            std::thread::spawn(move || {
                let found = scan_lan_devices();
                ui_log(&format!(
                    "discovery: sheet scan found {} device(s)",
                    found.len()
                ));
                let single = found.len() == 1;
                store_discovered(&weak, &discovered_for_scan, found, single);
                set_discovery_scanning(&weak, false);
            });
        });
    }
    {
        let weak = ui.as_weak();
        ui.on_close_discovery(move || {
            if let Some(ui) = weak.upgrade() {
                ui.set_discovery_open(false);
            }
        });
    }
    // Delete confirmation (Settings trash): the popup asks first; only
    // confirm revokes the peer, cancel clears the pending state.
    {
        let weak = ui.as_weak();
        ui.on_confirm_delete(move || {
            let peer = ui_pending_delete(&weak);
            if let Some(ui) = weak.upgrade() {
                ui.set_pending_delete(SharedString::new());
                ui.set_pending_delete_name(SharedString::new());
            }
            if let Some(fingerprint) = peer {
                revoke_peer_now(&weak, &fingerprint);
            }
        });
    }
    {
        let weak = ui.as_weak();
        ui.on_cancel_delete(move || {
            if let Some(ui) = weak.upgrade() {
                ui.set_pending_delete(SharedString::new());
                ui.set_pending_delete_name(SharedString::new());
            }
        });
    }
    // Overflow-menu actions (SET-06): View details, Device keys and
    // fingerprint, Copy address, Rename. Remove routes to the same
    // pending-delete confirmation as the trash button.
    {
        let weak = ui.as_weak();
        ui.on_peer_view_details(move |fingerprint| {
            let fingerprint = fingerprint.to_string();
            let entry = roster_peers_slot()
                .lock()
                .ok()
                .and_then(|peers| {
                    peers
                        .iter()
                        .find(|(_, _, fp, _, _, _)| *fp == fingerprint)
                        .cloned()
                })
                .or_else(|| {
                    // Discovered (unpaired) device: show what the scan saw.
                    roster_discovered_slot().lock().ok().and_then(|found| {
                        found.iter().find(|(_, _, fp, _, _, _)| *fp == fingerprint).map(
                            |(label, addr, fp, _, _, _)| {
                                (
                                    label.split(" | ").next().unwrap_or(label).trim().to_owned(),
                                    addr.clone(),
                                    fp.clone(),
                                    false,
                                    kvm_protocol::pairing::SPEED_FINE_NEUTRAL,
                                    kvm_protocol::pairing::SPEED_FINE_NEUTRAL,
                                )
                            },
                        )
                    })
                });
            let (name, address, fp, ..) = entry.unwrap_or_default();
            let joined_address = merged_display_address(&fp, &address);
            let active = if peer_linked_now(&fp, &joined_address) {
                active_address_for_peer(&fp, &joined_address)
            } else {
                None
            };
            let markup = address_styled_text(&joined_address, active.as_deref());
            set_details_peer_selection(&fp, &joined_address);
            let _ = slint::invoke_from_event_loop({
                let weak = weak.clone();
                move || {
                    if let Some(ui) = weak.upgrade() {
                        ui.set_details_peer_name(SharedString::from(name));
                        ui.set_details_peer_address(SharedString::from(joined_address));
                        ui.set_details_peer_address_markup(markup);
                        ui.set_details_peer_fingerprint(SharedString::from(fp));
                        ui.set_details_expanded(true);
                    }
                }
            });
            set_status(&weak, "Details are in Settings > Devices.".into());
        });
    }
    {
        let weak = ui.as_weak();
        ui.on_peer_show_keys(move |fingerprint| {
            let fingerprint = fingerprint.to_string();
            let short = if fingerprint.len() > 16 {
                format!("{}…", &fingerprint[..16])
            } else {
                fingerprint.clone()
            };
            set_status(
                &weak,
                format!("Device keys | fingerprint {short} | full fingerprint in Devices details"),
            );
            let entry = roster_peers_slot().lock().ok().and_then(|peers| {
                peers
                    .iter()
                    .find(|(_, _, fp, ..)| *fp == fingerprint)
                    .cloned()
            });
            if let Some((name, address, fp, ..)) = entry {
                let joined_address = merged_display_address(&fp, &address);
                let active = if peer_linked_now(&fp, &joined_address) {
                    active_address_for_peer(&fp, &joined_address)
                } else {
                    None
                };
                let markup = address_styled_text(&joined_address, active.as_deref());
                set_details_peer_selection(&fp, &joined_address);
                let _ = slint::invoke_from_event_loop({
                    let weak = weak.clone();
                    move || {
                        if let Some(ui) = weak.upgrade() {
                            ui.set_details_peer_name(SharedString::from(name));
                            ui.set_details_peer_address(SharedString::from(joined_address));
                            ui.set_details_peer_address_markup(markup);
                            ui.set_details_peer_fingerprint(SharedString::from(fp));
                            ui.set_details_expanded(true);
                        }
                    }
                });
            }
        });
    }
    {
        let weak = ui.as_weak();
        ui.on_peer_copy_address(move |fingerprint| {
            let fingerprint = fingerprint.to_string();
            let address = roster_peers_slot()
                .lock()
                .ok()
                .and_then(|peers| {
                    peers
                        .iter()
                        .find(|(_, _, fp, ..)| *fp == fingerprint)
                        .map(|(_, addr, ..)| addr.clone())
                })
                .unwrap_or_default();
            let weak = weak.clone();
            std::thread::spawn(move || {
                if address.is_empty() {
                    set_status(&weak, "No address recorded for that computer yet.".into());
                    return;
                }
                match kvm_platform::clipboard::SystemClipboard::create() {
                    Ok(mut clipboard) => match clipboard.set_text(address.clone()) {
                        Ok(()) => set_status(&weak, format!("Copied {address}")),
                        Err(error) => set_status(&weak, format!("Copy failed: {error}")),
                    },
                    Err(error) => set_status(&weak, format!("Copy failed: {error}")),
                }
            });
        });
    }
    {
        let weak = ui.as_weak();
        ui.on_peer_rename(move |fingerprint, name| {
            let fingerprint = fingerprint.to_string();
            let name = name.to_string();
            let _ = slint::invoke_from_event_loop({
                let weak = weak.clone();
                move || {
                    if let Some(ui) = weak.upgrade() {
                        ui.set_rename_peer_fp(SharedString::from(fingerprint));
                        ui.set_rename_peer_name(SharedString::from(name));
                    }
                }
            });
        });
    }
    {
        let weak = ui.as_weak();
        ui.on_peer_save_rename(move |fingerprint, name| {
            let fingerprint = fingerprint.to_string();
            let name = name.to_string();
            let weak = weak.clone();
            std::thread::spawn(move || {
                let name = name.trim().to_owned();
                if name.is_empty() {
                    set_status(&weak, "Name cannot be empty.".into());
                    return;
                }
                // PinPeer upserts the name in the daemon book (address kept).
                match control_request(ControlRequest::PinPeer {
                    fingerprint_hex: fingerprint.clone(),
                    node_name: Some(name.clone()),
                    address: None,
                }) {
                    Ok(ControlResponse::Pinned { .. }) => {
                        if let Ok(mut book) =
                            kvm_protocol::pairing::PeerBook::load_or_create(&data_dir())
                        {
                            let address = book
                                .peers
                                .iter()
                                .find(|p| p.fingerprint_hex == fingerprint)
                                .and_then(|p| p.address.clone());
                            if let Err(error) =
                                book.pin_with_address(name.as_str(), fingerprint.clone(), address)
                            {
                                ui_log(&format!("rename: user book update failed: {error:#}"));
                            }
                        }
                        set_status(&weak, format!("Renamed computer to {name}"));
                        if let Ok(ControlResponse::Peers(peers)) =
                            control_request(ControlRequest::ListPeers)
                        {
                            set_peer_list(&weak, peers);
                        }
                    }
                    Ok(ControlResponse::Error { message }) => set_status(&weak, message),
                    Ok(other) => {
                        set_status(&weak, format!("Unexpected rename response: {other:?}"))
                    }
                    Err(error) => set_status(&weak, format!("Rename failed: {error}")),
                }
            });
        });
    }

    // Startup scan: the card is visible from the first frame, so populate
    // it immediately instead of waiting for the first poll tick.
    {
        let weak = ui.as_weak();
        let discovered_for_startup = discovered.clone();
        std::thread::spawn(move || {
            std::thread::sleep(std::time::Duration::from_millis(800));
            set_discovery_card(&weak, true);
            set_discovery_scanning(&weak, true);
            let found = scan_lan_devices();
            if !found.is_empty() {
                ui_log(&format!(
                    "discovery: startup scan found {} device(s)",
                    found.len()
                ));
            }
            // Always publish (even empty): keeps the slot, roster and
            // labels consistent with this scan instead of leaving any
            // earlier state in place.
            store_discovered(&weak, &discovered_for_startup, found, false);
            set_discovery_scanning(&weak, false);
        });
    }

    // Click-to-connect for a scanned device: dials the address behind the
    // selected ComboBox row through the normal session flow (pairing
    // ceremony + mode checks included — a tap never bypasses approval).
    let weak = ui.as_weak();
    let pending_for_scanned = pending_pair.clone();
    let scanned_data_dir = startup_dir.clone();
    let scanned_session = session_state.clone();
    let discovered_for_connect = discovered.clone();
    ui.on_connect_discovered(move |index| {
        let address = discovered_for_connect
            .lock()
            .ok()
            .and_then(|slot| slot.get(index as usize).cloned());
        match address {
            Some(address) => {
                ui_log(&format!(
                    "discovery: connecting to scanned device {address}"
                ));
                set_link_connecting(&weak, true);
                // Tap-time liveness probe: the row was live at scan time,
                // but the peer may have died since. Probe its discovery
                // port first (sub-second when alive); only a live answer
                // proceeds to the dial. A dead answer refreshes the list
                // (dropping the row) instead of a long dial timeout.
                let weak_probe = weak.clone();
                let pending_probe = pending_for_scanned.clone();
                let dir_probe = scanned_data_dir.clone();
                let session_probe = scanned_session.clone();
                let discovered_probe = discovered_for_connect.clone();
                std::thread::Builder::new()
                    .name("thekvm-connect-probe".into())
                    .spawn(move || {
                        let alive = address
                            .parse::<std::net::SocketAddr>()
                            .map(|target| {
                                runtime().block_on(kvm_protocol::discovery::probe_target(
                                    target,
                                    std::time::Duration::from_millis(600),
                                ))
                            })
                            .unwrap_or(false);
                        if alive {
                            let _ = slint::invoke_from_event_loop({
                                let weak = weak_probe.clone();
                                let pending = pending_probe.clone();
                                let dir = dir_probe.clone();
                                let session = session_probe.clone();
                                let address = address.clone();
                                move || {
                                    start_session_flow(
                                        &weak, &pending, &dir, &session, address, None,
                                    );
                                }
                            });
                        } else {
                            set_link_connecting(&weak_probe, false);
                            ui_log(&format!(
                                "discovery: scanned device {address} did not answer the liveness probe; refreshing nearby list"
                            ));
                            set_status(
                                &weak_probe,
                                "That computer is no longer responding | Nearby devices refreshed."
                                    .into(),
                            );
                            let found = scan_lan_devices();
                            store_discovered(&weak_probe, &discovered_probe, found, false);
                        }
                    })
                    .ok();
            }
            None => set_status(
                &weak,
                "That scanned device is no longer listed | press Scan network and try again."
                    .into(),
            ),
        }
    });

    // Automatic LAN discovery listing (Settings, default on): listing only,
    // never dials. Takes effect at once; the poll loop picks it up within
    // one scan interval.
    let weak = ui.as_weak();
    ui.on_apply_auto_discover(move |wanted| {
        let weak = weak.clone();
        set_status(&weak, "Applying device discovery…".into());
        std::thread::spawn(move || {
            let current = match control_request(ControlRequest::GetConfig) {
                Ok(ControlResponse::Config(config)) => config,
                Ok(other) => {
                    set_status(&weak, format!("Cannot read settings: {other:?}"));
                    return;
                }
                Err(error) => {
                    set_status(
                        &weak,
                        control_denied_status(&error, "Background service unreachable"),
                    );
                    return;
                }
            };
            match control_request(ControlRequest::SetConfig {
                device_name: Some(current.device_name.clone()),
                mode: Some(current.mode),
                allow_lock_screen_control: Some(current.allow_lock_screen_control),
                allow_prelogin_auto_connect: None,
                listen_port: None,
                layout: None,
                auto_connect_address: current.auto_connect_address.clone(),
                clear_auto_connect: current.auto_connect_address.is_none(),
                clipboard_enabled: Some(current.clipboard_enabled),
                clipboard_max_mb: None,
                edge_mode: None,
                transport: None,
                reverse_scroll: None,
                auto_discover: Some(wanted),
                double_edge_style: None,
                auto_connect_enabled: None,
                manual_control_enabled: None,
                hotkey_switch_enabled: None,
            }) {
                Ok(ControlResponse::Applied { .. }) => {
                    mirror_user_config(
                        &current.device_name,
                        current.mode,
                        current.allow_lock_screen_control,
                        current.clipboard_enabled,
                        None,
                        None,
                        None,
                        None,
                        None,
                        Some(wanted),
                        None,
                        None,
                    );
                    let _ = slint::invoke_from_event_loop({
                        let weak = weak.clone();
                        move || {
                            if let Some(ui) = weak.upgrade() {
                                ui.set_auto_discover(wanted);
                            }
                        }
                    });
                    set_status(
                        &weak,
                        if wanted {
                            "Automatic device discovery on: nearby TheKVM computers appear under Devices."
                                .into()
                        } else {
                            "Automatic device discovery off: use Scan network to look once.".into()
                        },
                    );
                }
                Ok(ControlResponse::Error { message }) => set_status(&weak, message),
                Ok(other) => set_status(&weak, format!("Unexpected daemon response: {other:?}")),
                Err(error) => set_status(&weak, format!("Cannot set discovery: {error}")),
            }
        });
    });

    let weak = ui.as_weak();
    ui.on_apply_manual_control(move |wanted| {
        let weak = weak.clone();
        set_status(&weak, "Applying manual control…".into());
        std::thread::spawn(move || {
            let current = match control_request(ControlRequest::GetConfig) {
                Ok(ControlResponse::Config(config)) => config,
                Ok(other) => {
                    set_status(&weak, format!("Cannot read settings: {other:?}"));
                    return;
                }
                Err(error) => {
                    set_status(
                        &weak,
                        control_denied_status(&error, "Background service unreachable"),
                    );
                    return;
                }
            };
            match control_request(ControlRequest::SetConfig {
                device_name: Some(current.device_name.clone()),
                mode: Some(current.mode),
                allow_lock_screen_control: Some(current.allow_lock_screen_control),
                allow_prelogin_auto_connect: None,
                listen_port: None,
                layout: None,
                auto_connect_address: current.auto_connect_address.clone(),
                clear_auto_connect: current.auto_connect_address.is_none(),
                clipboard_enabled: Some(current.clipboard_enabled),
                clipboard_max_mb: None,
                edge_mode: None,
                transport: None,
                reverse_scroll: None,
                auto_discover: None,
                double_edge_style: None,
                auto_connect_enabled: None,
                manual_control_enabled: Some(wanted),
                hotkey_switch_enabled: None,
            }) {
                Ok(ControlResponse::Applied { .. }) => {
                    mirror_user_config(
                        &current.device_name,
                        current.mode,
                        current.allow_lock_screen_control,
                        current.clipboard_enabled,
                        None,
                        None,
                        None,
                        None,
                        None,
                        None,
                        None,
                        Some(wanted),
                    );
                    let _ = slint::invoke_from_event_loop({
                        let weak = weak.clone();
                        move || {
                            if let Some(ui) = weak.upgrade() {
                                ui.set_manual_control_enabled(wanted);
                            }
                        }
                    });
                    set_status(
                        &weak,
                        if wanted {
                            "Manual control on: type an address and pairing code to connect.".into()
                        } else {
                            "Manual control off: auto-connect is the only way in.".into()
                        },
                    );
                }
                Ok(ControlResponse::Error { message }) => set_status(&weak, message),
                Ok(other) => set_status(&weak, format!("Unexpected daemon response: {other:?}")),
                Err(error) => set_status(&weak, format!("Cannot set manual control: {error}")),
            }
        });
    });

    // Ctrl+Shift+number instant switching (Settings toggle). The daemon owns
    // the chord; this only persists the off-ramp. A minimal SetConfig keeps
    // every other policy exactly as it was.
    let weak = ui.as_weak();
    ui.on_apply_hotkey_switch(move |enabled| {
        let weak = weak.clone();
        std::thread::spawn(move || {
            match control_request(ControlRequest::SetConfig {
                device_name: None,
                mode: None,
                allow_lock_screen_control: None,
                allow_prelogin_auto_connect: None,
                listen_port: None,
                layout: None,
                auto_connect_address: None,
                clear_auto_connect: false,
                clipboard_enabled: None,
                clipboard_max_mb: None,
                edge_mode: None,
                transport: None,
                reverse_scroll: None,
                auto_discover: None,
                double_edge_style: None,
                auto_connect_enabled: None,
                manual_control_enabled: None,
                hotkey_switch_enabled: Some(enabled),
            }) {
                Ok(ControlResponse::Applied { .. }) => set_status(
                    &weak,
                    if enabled {
                        "Ctrl+Shift+number switching on: Ctrl+Shift+0 returns here, Ctrl+Shift+1..9 drives that computer."
                            .into()
                    } else {
                        "Ctrl+Shift+number switching off; edge crossings still work.".into()
                    },
                ),
                Ok(ControlResponse::Error { message }) => {
                    // Put the switch back on the daemon's real value.
                    let _ = slint::invoke_from_event_loop({
                        let weak = weak.clone();
                        move || {
                            if let Some(ui) = weak.upgrade() {
                                ui.set_hotkey_switch_enabled(!enabled);
                            }
                        }
                    });
                    set_status(&weak, message);
                }
                Ok(other) => set_status(&weak, format!("Unexpected daemon response: {other:?}")),
                Err(error) => {
                    let _ = slint::invoke_from_event_loop({
                        let weak = weak.clone();
                        move || {
                            if let Some(ui) = weak.upgrade() {
                                ui.set_hotkey_switch_enabled(!enabled);
                            }
                        }
                    });
                    set_status(&weak, format!("Cannot set hotkey switching: {error}"));
                }
            }
        });
    });

    let weak = ui.as_weak();
    ui.on_start_daemon(move || {
        let weak = weak.clone();
        if let Some(ui) = weak.upgrade() {
            ui.set_service_starting(true);
        }
        std::thread::spawn(move || {
            // Explicit button press, so an admin prompt is appropriate:
            // when the packaged system service exists but is stopped,
            // start (and enable) it with one approval instead of making
            // the user open a terminal. The unit check runs first so a
            // machine without the package never sees a password prompt.
            #[cfg(target_os = "linux")]
            if !systemctl_ok("is-active", "thekvmd") && systemctl_unit_present("thekvmd") {
                let elevated = std::process::Command::new("pkexec")
                    .args(["systemctl", "enable", "--now", "thekvmd"])
                    .stdin(std::process::Stdio::null())
                    .stdout(std::process::Stdio::null())
                    .stderr(std::process::Stdio::null())
                    .status()
                    .map(|status| status.success())
                    .unwrap_or(false);
                if elevated {
                    ui_log("background service started from the Start button");
                    set_status(&weak, "Background service started.".into());
                    return;
                }
            }
            // Windows: the packaged machine service is the only daemon
            // that can serve the lock screen. Start it through SCM (one
            // UAC prompt when not already elevated); machines without it
            // fall through to the user-session daemon below.
            #[cfg(target_os = "windows")]
            if start_machine_service() {
                // Running is not the same as answering: a wedged service
                // (control endpoint silent past every retry) needs a
                // restart, not airmail. The button was pressed because
                // the daemon is unreachable — verify, then restart.
                if control_request(ControlRequest::Status).is_ok() {
                    ui_log("background service started from the Start button (SCM)");
                    set_status(&weak, "Background service started.".into());
                    return;
                }
                if restart_machine_service()
                    && control_request(ControlRequest::Status).is_ok()
                {
                    ui_log("background service restarted from the Start button (SCM)");
                    set_status(&weak, "Background service restarted.".into());
                    return;
                }
                ui_log("background service running but still unreachable after restart attempt; falling through to user daemon");
            }
            match ensure_user_daemon() {
                Ok(()) => set_status(&weak, "Background service started, connecting…".into()),
                Err(error) => {
                    let _ = slint::invoke_from_event_loop({
                        let weak = weak.clone();
                        move || {
                            if let Some(ui) = weak.upgrade() {
                                ui.set_service_starting(false);
                            }
                        }
                    });
                    set_status(
                        &weak,
                        format!("Could not start background service: {error}"),
                    );
                }
            }
        });
    });

    let weak = ui.as_weak();
    let pending_for_confirm = pending_pair.clone();
    let confirm_data_dir = startup_dir.clone();
    let confirm_session = session_state.clone();
    ui.on_confirm_pairing(move || {
        let pending = pending_for_confirm
            .lock()
            .ok()
            .and_then(|mut slot| slot.take());
        let Some(pending) = pending else {
            set_status(&weak, "No pending pairing".into());
            return;
        };
        run_pair_confirm(
            &weak,
            confirm_data_dir.clone(),
            &confirm_session,
            &pending_for_confirm,
            pending,
        );
    });

    let weak = ui.as_weak();
    let pending_for_cancel = pending_pair.clone();
    ui.on_cancel_pairing(move || {
        if let Ok(mut slot) = pending_for_cancel.lock() {
            // Dropping the open channel tells the station to withdraw the
            // approval request it is showing.
            *slot = None;
        }
        ui_log("pairing: cancelled by user");
        set_pending(&weak, String::new(), String::new(), String::new());
        set_status(&weak, "Pairing cancelled".into());
    });

    let weak = ui.as_weak();
    ui.on_approve_incoming_pairing(move |fingerprint, autoconnect| {
        decide_incoming_pairing(&weak, fingerprint.to_string(), true, autoconnect);
    });

    let weak = ui.as_weak();
    ui.on_reject_incoming_pairing(move |fingerprint| {
        decide_incoming_pairing(&weak, fingerprint.to_string(), false, false);
    });

    let weak = ui.as_weak();
    let links_for_approve = pending_links.clone();
    let approve_session = session_state.clone();
    let approve_pending = pending_pair.clone();
    let approve_dir = startup_dir.clone();
    ui.on_approve_incoming_link(move |fingerprint, autoconnect| {
        decide_incoming_link(
            &weak,
            &links_for_approve,
            &approve_session,
            &approve_pending,
            &approve_dir,
            fingerprint.to_string(),
            true,
            autoconnect,
        );
    });

    let weak = ui.as_weak();
    let links_for_reject = pending_links.clone();
    let reject_session = session_state.clone();
    let reject_pending = pending_pair.clone();
    let reject_dir = startup_dir.clone();
    ui.on_reject_incoming_link(move |fingerprint| {
        decide_incoming_link(
            &weak,
            &links_for_reject,
            &reject_session,
            &reject_pending,
            &reject_dir,
            fingerprint.to_string(),
            false,
            false,
        );
    });

    let weak = ui.as_weak();
    ui.on_revoke_peer(move |fingerprint| {
        revoke_peer_now(&weak, fingerprint.as_ref());
    });

    let weak = ui.as_weak();
    ui.on_apply_config(
        move |allow_lock_screen,
              mode_index,
              device_name,
              auto_address,
              clipboard_enabled,
              clipboard_max_mb| {
            let weak = weak.clone();
            let device_name = device_name.to_string();
            let auto_address = auto_address.to_string();
            let clipboard_max_mb = clipboard_max_mb.to_string();
            let config_session = session_state.clone();
            let config_pending = pending_pair.clone();
            let config_dir = startup_dir.clone();
            let config_inbound = last_inbound.clone();
            std::thread::spawn(move || {
                let requested_mode = match mode_index {
                    1 => Mode::ServerClient,
                    2 => Mode::ClientOnly,
                    _ => Mode::Bidirectional,
                };
                // Transport is cemented to UDP: the form carries no
                // selector, so every save pins UDP on both configs.
                let requested_transport = TransportProtocol::Udp;
                // Clipboard cap from the MB field: refuse garbage instead
                // of silently keeping the old limit.
                let max_mb: u32 = match clipboard_max_mb.trim().parse() {
                    Ok(mb) if (1..=kvm_core::config::MAX_CLIPBOARD_MAX_MB).contains(&mb) => mb,
                    _ => {
                        let message = format!(
                            "Clipboard limit must be 1..={} MB",
                            kvm_core::config::MAX_CLIPBOARD_MAX_MB
                        );
                        ui_log(&format!("settings save refused: {message}"));
                        set_status(&weak, message);
                        return;
                    }
                };
                // The supervised controller session reads the USER config, so
                // mirror the same choices there (without any boot peer, which
                // the user config must never carry). Edge discipline is not
                // part of this form: preserve whatever the file already has.
                mirror_user_config(
                    &device_name,
                    requested_mode,
                    allow_lock_screen,
                    clipboard_enabled,
                    Some(max_mb),
                    None,
                    None,
                    Some(requested_transport),
                    None,
                    None,
                    None,
                    None,
                );
                let mode = match mode_index {
                    1 => "server-client",
                    2 => "receiver-only",
                    _ => "bidirectional",
                };
                let transport_arg = "udp";
                let daemon =
                    std::env::var("THEKVM_DAEMON_PATH").unwrap_or_else(|_| "kvm-daemon".into());
                let mut command = std::process::Command::new(daemon);
                #[cfg(target_os = "windows")]
                {
                    // A spawned console binary flashes a terminal otherwise.
                    use std::os::windows::process::CommandExt;
                    const CREATE_NO_WINDOW: u32 = 0x0800_0000;
                    command.creation_flags(CREATE_NO_WINDOW);
                }
                command.args(["configure", "--mode", mode]);
                command.arg("--device-name").arg(&device_name);
                if allow_lock_screen {
                    command.arg("--allow-lock-screen-control");
                    // The same toggle is the pre-login (boot greeter)
                    // opt-in: ON also allows control before login.
                    command.arg("--allow-prelogin-auto-connect");
                } else {
                    command.arg("--disable-lock-screen-control");
                    command.arg("--disable-prelogin-auto-connect");
                }
                if !auto_address.trim().is_empty() {
                    command.arg("--auto-connect").arg(&auto_address);
                } else {
                    command.arg("--clear-auto-connect");
                }
                if clipboard_enabled {
                    command.arg("--enable-clipboard");
                } else {
                    command.arg("--disable-clipboard");
                }
                command.arg("--clipboard-max-mb").arg(max_mb.to_string());
                command.arg("--transport").arg(transport_arg);
                match control_request(ControlRequest::SetConfig {
                    device_name: Some(device_name.clone()),
                    mode: Some(requested_mode),
                    allow_lock_screen_control: Some(allow_lock_screen),
                    // "Control login and lock screens" is the deliberate
                    // opt-in for BOTH the locked desktop and the boot
                    // greeter, so the toggle drives the pre-login flag
                    // with it. Every other save preserves pre-login.
                    allow_prelogin_auto_connect: Some(allow_lock_screen),
                    listen_port: None,
                    layout: None,
                    auto_connect_address: (!auto_address.trim().is_empty())
                        .then_some(auto_address.clone()),
                    clear_auto_connect: auto_address.trim().is_empty(),
                    clipboard_enabled: Some(clipboard_enabled),
                    clipboard_max_mb: Some(max_mb),
                    // The Settings form has no edge control: preserve it.
                    edge_mode: None,
                    transport: Some(requested_transport),
                    reverse_scroll: None,
                    auto_discover: None,
                    double_edge_style: None,
                    auto_connect_enabled: None,
                    manual_control_enabled: None,
                    hotkey_switch_enabled: None,
                }) {
                    Ok(ControlResponse::Applied { restart_required }) => {
                        // Same truth rule as the role buttons: the green
                        // role text follows the Applied result at once.
                        set_role_display(&weak, requested_mode);
                        // A saved Settings form can invalidate a running
                        // link contract: re-link at once under the new one
                        // (spinner shows the progress), unless the daemon
                        // itself needs a restart first.
                        if restart_required {
                            if config_session
                                .lock()
                                .ok()
                                .is_some_and(|slot| slot.as_ref().is_some())
                            {
                                stop_session(&weak, &config_session, "Link stopped");
                            }
                            set_status(&weak, "Configuration saved; restart daemon".into());
                        } else {
                            relink_with_new_settings(
                                &weak,
                                &config_session,
                                &config_pending,
                                &config_dir,
                                &config_inbound,
                                "Configuration saved.".into(),
                                requested_mode != Mode::ClientOnly,
                            );
                        }
                    }
                    Ok(ControlResponse::Error { message }) => {
                        ui_log(&format!("settings save refused: {message}"));
                        set_status(&weak, message)
                    }
                    Ok(other) => {
                        ui_log(&format!("settings save unexpected: {other:?}"));
                        set_status(&weak, format!("Unexpected daemon response: {other:?}"))
                    }
                    Err(control_error) => match command.output() {
                        Ok(output) if output.status.success() => {
                            set_role_display(&weak, requested_mode);
                            set_status(&weak, "Configuration saved (CLI fallback)".into())
                        }
                        Ok(output) => set_status(
                            &weak,
                            format!(
                                "Configuration failed: {}; control: {control_error}",
                                String::from_utf8_lossy(&output.stderr)
                            ),
                        ),
                        Err(error) => set_status(
                            &weak,
                            format!("Cannot start daemon: {error}; control: {control_error}"),
                        ),
                    },
                }
            });
        },
    );

    let weak = ui.as_weak();
    ui.on_import_layout(move |path| {
        let weak = weak.clone();
        let path = PathBuf::from(path.to_string());
        std::thread::spawn(move || {
            let result = (|| -> Result<()> {
                let raw = std::fs::read_to_string(&path)
                    .with_context(|| format!("read layout {}", path.display()))?;
                let layout: kvm_core::Layout = serde_json::from_str(&raw)
                    .with_context(|| format!("decode layout {}", path.display()))?;
                layout.validate().map_err(anyhow::Error::msg)?;
                match control_request(ControlRequest::GetConfig) {
                    Ok(ControlResponse::Config(current)) => {
                        match control_request(ControlRequest::SetConfig {
                            device_name: Some(current.device_name.clone()),
                            mode: Some(current.mode),
                            allow_lock_screen_control: Some(current.allow_lock_screen_control),
                            allow_prelogin_auto_connect: None,
                            listen_port: None,
                            layout: Some(layout),
                            auto_connect_address: None,
                            clear_auto_connect: false,
                            clipboard_enabled: Some(current.clipboard_enabled),
                            clipboard_max_mb: None,
                            edge_mode: None,
                            transport: None,
                            reverse_scroll: None,
                            auto_discover: None,
                            double_edge_style: None,
                            auto_connect_enabled: None,
                            manual_control_enabled: None,
                            hotkey_switch_enabled: None,
                        })? {
                            ControlResponse::Applied { .. } => Ok(()),
                            ControlResponse::Error { message } => anyhow::bail!(message),
                            other => anyhow::bail!("unexpected daemon response: {other:?}"),
                        }
                    }
                    Ok(other) => anyhow::bail!("unexpected daemon config response: {other:?}"),
                    Err(control_error) => {
                        let daemon = std::env::var("THEKVM_DAEMON_PATH")
                            .unwrap_or_else(|_| "kvm-daemon".into());
                        let mut fallback = std::process::Command::new(daemon);
                        #[cfg(target_os = "windows")]
                        {
                            use std::os::windows::process::CommandExt;
                            const CREATE_NO_WINDOW: u32 = 0x0800_0000;
                            fallback.creation_flags(CREATE_NO_WINDOW);
                        }
                        let output = fallback
                            .args(["configure", "--layout"])
                            .arg(&path)
                            .output()
                            .with_context(|| {
                                format!("start daemon CLI after control error: {control_error}")
                            })?;
                        if output.status.success() {
                            Ok(())
                        } else {
                            anyhow::bail!(
                                "daemon CLI failed: {}",
                                String::from_utf8_lossy(&output.stderr)
                            )
                        }
                    }
                }
            })();
            match result {
                Ok(()) => set_status(&weak, "Screen topology imported".into()),
                Err(error) => set_status(&weak, format!("Topology import failed: {error}")),
            }
        });
    });

    // System tray (best effort): right-click menu with Show, Disconnect,
    // Open logs, and Quit. Quit is the ONLY full terminate (link banned
    // both sides, supervised child killed, UI-spawned user daemon killed,
    // exit). Disconnect runs the same bilateral hang-up as the Connect
    // tab button (safe with no link: the handler no-ops on empty state).
    // Without a tray the app stays window-only and close still hides
    // nothing — the fallback keeps the old exit-on-close.
    //
    // Building the tray and waiting for its readiness report can block for
    // several seconds (GTK/shell round-trips); it runs on a worker thread so
    // the window paints immediately. `tray_alive` flips only once the tray
    // is actually usable, so closing before then still takes the safe
    // window-only exit path.
    let tray_alive = Arc::new(std::sync::atomic::AtomicBool::new(false));
    {
        let alive = Arc::clone(&tray_alive);
        let watch_weak = ui.as_weak();
        let watch_session = session.clone();
        let spawned = std::thread::Builder::new()
            .name("thekvm-tray-watch".into())
            .spawn(move || {
                let Some(rx) = tray::spawn_tray() else {
                    ui_log("no system tray available; running window-only");
                    return;
                };
                alive.store(true, std::sync::atomic::Ordering::Release);
                for command in rx {
                    match command {
                        tray::TrayCommand::Show => {
                            let weak = watch_weak.clone();
                            let _ = slint::invoke_from_event_loop(move || {
                                if let Some(ui) = weak.upgrade() {
                                    let _ = ui.window().show();
                                    force_full_redraw(&ui);
                                }
                                // Show must also raise + foreground the window:
                                // a minimized or behind-the-scenes app has to
                                // come to the user, exactly like every tray app.
                                tray::focus_main_window();
                            });
                            // Win32 restores the window outside Slint's event
                            // loop, so repaint once more after the window
                            // manager has settled. This is what clears the
                            // "mostly transparent, a few controls opaque"
                            // stale softbuffer after a long hide/minimize.
                            let weak = watch_weak.clone();
                            std::thread::spawn(move || {
                                std::thread::sleep(std::time::Duration::from_millis(150));
                                let _ = slint::invoke_from_event_loop(move || {
                                    if let Some(ui) = weak.upgrade() {
                                        force_full_redraw(&ui);
                                    }
                                });
                            });
                        }
                        tray::TrayCommand::Disconnect => {
                            let weak = watch_weak.clone();
                            let _ = slint::invoke_from_event_loop(move || {
                                if let Some(ui) = weak.upgrade() {
                                    ui.invoke_disconnect();
                                    // Visible feedback even when the user was
                                    // in another app: bring the window forward.
                                    let _ = ui.window().show();
                                    force_full_redraw(&ui);
                                }
                                tray::focus_main_window();
                            });
                        }
                        tray::TrayCommand::OpenLogs => open_log_folder(),
                        tray::TrayCommand::Quit => quit_full_terminate(&watch_session),
                    }
                }
            });
        if let Err(error) = spawned {
            ui_log(&format!(
                "tray: start thread failed to spawn ({error}); running window-only"
            ));
        }
    }

    // Close hides to the tray (the link keeps running); tray Quit is the
    // full terminate. Window-only fallback (no tray): keep the old
    // exit-on-close so a closed window can never orphan a live child.
    {
        let close_session = session.clone();
        let close_tray_alive = Arc::clone(&tray_alive);
        ui.window().on_close_requested(move || {
            if !close_tray_alive.load(std::sync::atomic::Ordering::Acquire) {
                if let Ok(mut slot) = close_session.lock() {
                    if let Some(mut session) = slot.take() {
                        // Bilateral hang-up before the kill, exactly like
                        // Disconnect; the presence lease EOF then hangs up
                        // any inbound-only links on the daemon side.
                        let fingerprint = fingerprint_for_address(&data_dir(), &session.address);
                        disconnect_link(
                            fingerprint.as_deref(),
                            Some(&session.address),
                            session.link_id,
                        );
                        ui_log(&format!(
                            "app closing; stopped supervised child for {}",
                            session.address
                        ));
                        // SIGKILL-equivalent: cannot be ignored, so no orphan
                        // survives this. try_wait reaps if already dead
                        // without ever blocking the exit; init reaps the rest.
                        let _ = session.child.kill();
                        let _ = session.child.try_wait();
                    }
                }
                kill_user_daemon();
                ui_log("app closing");
                std::process::exit(0);
            }
            ui_log(
                "window closed to the tray; the link keeps running (tray Quit stops everything)",
            );
            slint::CloseRequestResponse::HideWindow
        });
    }

    // Not ui.run(): that is show() + run_event_loop() + hide(), and the
    // hide releases Slint's last keepalive, which quits the event loop the
    // moment the window is hidden to the tray — the app (and its supervised
    // link child) then exits, which is exactly the bug where closing the
    // window killed the background app. This variant holds a permanent
    // keepalive, so hiding the window leaves the loop running until the
    // tray Quit path calls process::exit.
    ui.show()?;
    crate::tray::apply_window_theme(dark);
    slint::run_event_loop_until_quit()?;
    Ok(())
}

/// Plain-language edge-discipline names.
fn edge_style_name(style: DoubleEdgeStyle) -> &'static str {
    match style {
        DoubleEdgeStyle::Mirror => "inverse entry",
    }
}

/// Full choice label, e.g. "Double edge (inverse entry)". The style only
/// matters in Double mode.
fn edge_choice_name(mode: EdgeMode, style: DoubleEdgeStyle) -> String {
    match mode {
        EdgeMode::Single => "Single edge".to_owned(),
        EdgeMode::Double => format!("Double edge ({})", edge_style_name(style)),
    }
}

/// Devices-tab button index: 0 Single, 1 Double inverse (the default).
/// Pure for tests.
fn edge_choice_index(mode: EdgeMode, style: DoubleEdgeStyle) -> i32 {
    match (mode, style) {
        (EdgeMode::Single, _) => 0,
        (EdgeMode::Double, DoubleEdgeStyle::Mirror) => 1,
    }
}

/// Inverse of [`edge_choice_index`]: 1.. imply Double. Pure for tests.
fn edge_choice_from_index(index: i32) -> (EdgeMode, DoubleEdgeStyle) {
    match index {
        1 => (EdgeMode::Double, DoubleEdgeStyle::Mirror),
        _ => (EdgeMode::Single, DoubleEdgeStyle::Mirror),
    }
}

/// Show the authoritative edge choice immediately (same rule as the
/// role display: never wait for the next poll).
fn set_edge_mode_display(weak: &slint::Weak<AppWindow>, mode: EdgeMode, style: DoubleEdgeStyle) {
    let _ = slint::invoke_from_event_loop({
        let weak = weak.clone();
        move || {
            if let Some(ui) = weak.upgrade() {
                ui.set_edge_mode_index(edge_choice_index(mode, style));
            }
        }
    });
}

/// Plain-language role names shown in the dropdown and next to "Role".
/// Server = this computer's keyboard and mouse drive the peer (the KVM
/// server/"hardware" machine); Client = the peer drives this computer;
/// Both ways = either direction.
fn role_name(mode: Mode) -> &'static str {
    match mode {
        Mode::Bidirectional => "Both ways",
        Mode::ServerClient => "Server",
        Mode::ClientOnly => "Client",
    }
}

/// Show the authoritative role immediately. The green "Current role" text
/// must reflect an applied change at once — not wait for the next
/// successful status poll, which can be failing for unrelated reasons
/// (and then the display would lie until the poll recovers).
fn set_role_display(weak: &slint::Weak<AppWindow>, mode: Mode) {
    let _ = slint::invoke_from_event_loop({
        let weak = weak.clone();
        move || {
            if let Some(ui) = weak.upgrade() {
                ui.set_mode_index(match mode {
                    Mode::Bidirectional => 0,
                    Mode::ServerClient => 1,
                    Mode::ClientOnly => 2,
                });
                ui.set_role_text(SharedString::from(role_name(mode)));
            }
        }
    });
}

/// Status text for a failed control request. A permission problem names its
/// remedy (including the stale-login-session case) instead of a raw OS
/// error, so the user always knows the next step.
fn control_denied_status(error: &anyhow::Error, prefix: &str) -> String {
    let permission_denied = error.chain().any(|cause| {
        cause
            .downcast_ref::<std::io::Error>()
            .is_some_and(|io| io.kind() == std::io::ErrorKind::PermissionDenied)
    });
    if permission_denied {
        #[cfg(unix)]
        if unix_session_lacks_thekvm_group() {
            return "No permission for the background service: this login started before TheKVM added you to the 'thekvm' group. Log out and back in once (no reinstall needed), then retry.".into();
        }
        return format!(
            "{prefix}: permission denied by the background service. Log out and back in, then relaunch TheKVM."
        );
    }
    format!("{prefix}: {error:#}")
}

/// True when the desktop user is listed in the `thekvm` group in /etc/group
/// (install-time membership) but this process's own login-time groups lack
/// it — proof the session predates the install and a re-login will fix
/// access. No libc dependency: one `id` call, only on permission failures.
#[cfg(unix)]
fn unix_session_lacks_thekvm_group() -> bool {
    let user = std::env::var("USER")
        .or_else(|_| std::env::var("LOGNAME"))
        .unwrap_or_default();
    if user.is_empty() {
        return false;
    }
    let Ok(groups) = std::fs::read_to_string("/etc/group") else {
        return false;
    };
    let listed = groups.lines().any(|line| {
        let mut fields = line.split(':');
        if fields.next() != Some("thekvm") {
            return false;
        }
        fields
            .nth(2)
            .is_some_and(|members| members.split(',').any(|member| member.trim() == user))
    });
    if !listed {
        return false;
    }
    std::process::Command::new("id")
        .arg("-Gn")
        .stdin(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .output()
        .ok()
        .and_then(|output| String::from_utf8(output.stdout).ok())
        .map(|names| !names.split_whitespace().any(|name| name == "thekvm"))
        .unwrap_or(false)
}

fn set_daemon_status(weak: &slint::Weak<AppWindow>, status: DaemonStatus) {
    let active_addrs_changed = replace_active_session_addrs(&status.sessions);
    let previous_fp = session_peer_fp();
    let session_fp = status
        .sessions
        .iter()
        .find(|session| !session.fingerprint_hex.is_empty())
        .map(|session| session.fingerprint_hex.clone());
    let fp_changed = session_fp
        .as_ref()
        .is_some_and(|fp| previous_fp.as_deref() != Some(fp.as_str()));
    if let Some(fp) = session_fp {
        set_session_peer_fp(Some(fp));
    }
    let _ = slint::invoke_from_event_loop({
        let weak = weak.clone();
        move || {
            if let Some(ui) = weak.upgrade() {
                ui.set_connected(true);
                // The banner spinner (if any) is done: the poll loop has
                // a live daemon, so hide it and release the click lock.
                ui.set_service_starting(false);
                ui.set_status_text(SharedString::from(format!(
                    "Daemon online | {} trusted peer(s) | {} active session(s)",
                    status.peer_count, status.active_session_count
                )));
                ui.set_lock_screen_control(status.allow_lock_screen_control);
                ui.set_hotkey_switch_enabled(status.hotkey_switch_enabled);
                ui.set_clipboard_enabled(status.clipboard_enabled);
                ui.set_reverse_scroll(status.reverse_scroll);
                ui.set_auto_discover(status.auto_discover);
                ui.set_manual_control_enabled(status.manual_control_enabled);
                ui.set_clipboard_max_mb(SharedString::from(status.clipboard_max_mb.to_string()));
                ui.set_device_name(SharedString::from(status.node_name));
                ui.set_auto_connect_address(SharedString::from(
                    status.auto_connect_address.clone().unwrap_or_default(),
                ));
                ui.set_auto_connect_on_start(status.auto_connect_enabled);
                ui.set_auto_connect_known(
                    status.auto_connect_enabled
                        || status.auto_connect_address.is_some()
                        || status.peer_count > 0,
                );
                ui.set_mode_index(match status.mode {
                    Mode::Bidirectional => 0,
                    Mode::ServerClient => 1,
                    Mode::ClientOnly => 2,
                });
                ui.set_edge_mode_index(edge_choice_index(
                    status.edge_mode,
                    status.double_edge_style,
                ));
                ui.set_fingerprint(SharedString::from(status.fingerprint_hex));
                ui.set_role_text(SharedString::from(role_name(status.mode)));
                ui.set_pairing_code(SharedString::from(status.pairing_code));
                // The peer is driving THIS machine right now: a live
                // inbound session that has taken the cursor and sent input
                // recently. Drives the "peer is driving this computer" cue
                // and the arrow/edge pulse. A session that has not sent
                // input yet is not proof (a link we cannot time-stamp
                // must not pre-empt either side).
                let inbound = status.sessions.iter().any(|session| {
                    session.driving && session.last_input_age_ms.is_some_and(|age| age < 5000)
                });
                let previous = INBOUND_DRIVING.swap(inbound, std::sync::atomic::Ordering::Relaxed);
                if inbound != previous {
                    ui.set_crossing_pulse(true);
                }
                ui.set_inbound_driving(inbound);
                ui.set_link_live(link_live());
            }
        }
    });
    if active_addrs_changed || fp_changed {
        refresh_roster(weak);
    }
}

/// Force a full-window repaint. Bumping the nonce changes the 1/255-alpha
/// invalidation overlay in AppWindow, which dirties every pixel; the
/// explicit request makes the backend present it. Used after Show/restore,
/// where the software renderer can otherwise keep a stale, mostly
/// transparent softbuffer.
fn force_full_redraw(ui: &AppWindow) {
    ui.set_repaint_tick(ui.get_repaint_tick().wrapping_add(1));
    ui.window().request_redraw();
}

/// Windows-only self-healing repaint guard.
///
/// The winit backend creates Slint windows transparent and its software
/// renderer presents only the damaged bounding box. Winit never sends an
/// `Occluded` event on Windows, so after a minimize or a tray hide the
/// renderer keeps reusing a stale partial-repaint cache: the desktop shows
/// through most of the window and only controls under the cursor repaint.
/// `force_full_redraw` at tray Show helped only that one path; a window
/// minimized/restored by the taskbar still glitched. This guard watches the
/// real Win32 window and forces two full-surface repaints whenever it is
/// restored, shown or resized, plus a slow safety repaint so a stale frame
/// can never persist.
#[cfg(target_os = "windows")]
fn spawn_repaint_guard(weak: slint::Weak<AppWindow>) {
    std::thread::Builder::new()
        .name("thekvm-repaint-guard".into())
        .spawn(move || {
            let mut previous: Option<(bool, bool, i32, i32)> = None;
            let mut safety_ticks = 0u32;
            loop {
                std::thread::sleep(std::time::Duration::from_millis(250));
                let Some(state) = tray::main_window_state() else {
                    continue;
                };
                let changed = previous != Some(state);
                previous = Some(state);
                if !state.1 || state.0 {
                    continue;
                }
                safety_ticks += 1;
                let safety = safety_ticks >= 8;
                if safety {
                    safety_ticks = 0;
                }
                if !changed && !safety {
                    continue;
                }
                if changed {
                    ui_log(&format!(
                        "repaint guard: window restored/shown/resized -> full repaint (iconic={} visible={} {}x{})",
                        state.0, state.1, state.2, state.3
                    ));
                }
                let first = weak.clone();
                let _ = slint::invoke_from_event_loop(move || {
                    if let Some(ui) = first.upgrade() {
                        force_full_redraw(&ui);
                    }
                });
                if changed {
                    // DWM finishes the restore outside our event loop: a
                    // second full present after it settles clears the
                    // transparent/white frame completely.
                    let second = weak.clone();
                    std::thread::spawn(move || {
                        std::thread::sleep(std::time::Duration::from_millis(180));
                        let _ = slint::invoke_from_event_loop(move || {
                            if let Some(ui) = second.upgrade() {
                                force_full_redraw(&ui);
                            }
                        });
                    });
                }
            }
        })
        .ok();
}

fn set_daemon_offline(weak: &slint::Weak<AppWindow>, message: String) {
    let active_addrs_changed = replace_active_session_addrs(&[]);
    let _ = slint::invoke_from_event_loop({
        let weak = weak.clone();
        move || {
            if let Some(ui) = weak.upgrade() {
                SESSION_ACTIVE.store(false, std::sync::atomic::Ordering::Relaxed);
                INBOUND_DRIVING.store(false, std::sync::atomic::Ordering::Relaxed);
                OUTBOUND_DRIVING.store(false, std::sync::atomic::Ordering::Relaxed);
                ui.set_connected(false);
                ui.set_inbound_driving(false);
                ui.set_outbound_driving(false);
                ui.set_driving_fingerprint(SharedString::new());
                ui.set_link_live(false);
                ui.set_status_text(SharedString::from(message));
                ui.set_incoming_pairing(SharedString::new());
                ui.set_incoming_pairing_fingerprint(SharedString::new());
                ui.set_incoming_verification_code(SharedString::new());
            }
        }
    });
    if active_addrs_changed {
        refresh_roster(weak);
    }
}

/// Multi-node grid state (Devices ▸ Multi-node grid). Persisted beside the
/// UI config so placements survive restarts independently of the daemon
/// config, which only learns them via PushMesh (daemon distributes the
/// whole arrangement to every pinned peer).
#[derive(Clone, Default, serde::Serialize, serde::Deserialize)]
struct MeshEntry {
    name: String,
    fingerprint: String,
    col: i32,
    row: i32,
}

#[derive(Clone, Default, serde::Serialize, serde::Deserialize)]
struct MeshStoreFile {
    multi_node: bool,
    mode: String,
    entries: Vec<MeshEntry>,
    /// Spatial axis toggles (default ON when absent, like the daemon).
    #[serde(default = "mesh_default_true")]
    horizontal_edges: bool,
    #[serde(default = "mesh_default_true")]
    vertical_edges: bool,
    #[serde(default = "mesh_default_true")]
    wrap_edges: bool,
}

fn mesh_default_true() -> bool {
    true
}

struct MeshState {
    multi_node: bool,
    mode: String,
    entries: Vec<MeshEntry>,
    horizontal_edges: bool,
    vertical_edges: bool,
    wrap_edges: bool,
    grid_drag: Option<String>,
    grid_pending: String,
}

fn mesh_store_path() -> std::path::PathBuf {
    data_dir().join("mesh-grid.json")
}

fn load_mesh_state() -> MeshState {
    let raw = std::fs::read_to_string(mesh_store_path()).unwrap_or_default();
    let file: MeshStoreFile = serde_json::from_str(&raw).unwrap_or_default();
    MeshState {
        multi_node: file.multi_node,
        mode: if matches!(
            file.mode.as_str(),
            "bidirectional" | "server_client" | "client_only"
        ) {
            file.mode
        } else {
            "bidirectional".to_owned()
        },
        entries: file.entries,
        horizontal_edges: file.horizontal_edges,
        vertical_edges: file.vertical_edges,
        wrap_edges: file.wrap_edges,
        grid_drag: None,
        grid_pending: String::new(),
    }
}

fn save_mesh_state(state: &MeshState) {
    let file = MeshStoreFile {
        multi_node: state.multi_node,
        mode: state.mode.clone(),
        entries: state.entries.clone(),
        horizontal_edges: state.horizontal_edges,
        vertical_edges: state.vertical_edges,
        wrap_edges: state.wrap_edges,
    };
    if let Ok(text) = serde_json::to_string_pretty(&file) {
        let _ = std::fs::write(mesh_store_path(), text);
    }
}

fn ui_theme_path() -> std::path::PathBuf {
    data_dir().join("ui-theme.txt")
}

fn nearby_layout_path() -> std::path::PathBuf {
    data_dir().join("nearby-layout.txt")
}

fn load_nearby_layout() -> i32 {
    std::fs::read_to_string(nearby_layout_path())
        .ok()
        .and_then(|content| content.trim().parse::<i32>().ok())
        .map(|value| value.clamp(0, 2))
        .unwrap_or(0)
}

fn load_dark_mode() -> bool {
    std::fs::read_to_string(ui_theme_path())
        .map(|content| content.trim() != "light")
        .unwrap_or(true)
}

/// Generation of the latest grid-peer refresh. `refresh_grid_peers` runs its
/// ListPeers/Identity/Config I/O on a worker thread so opening the grid (or
/// startup) can never block first paint; a late worker from an older request
/// must not overwrite the rows of a newer one.
static GRID_PEERS_GENERATION: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

/// Publish the grid popup rows: this computer plus every pinned peer, each
/// with its saved cell (or -1 when unplaced). The blocking control/file work
/// runs off the UI thread; the UI is updated asynchronously when it finishes.
fn refresh_grid_peers(weak: &slint::Weak<AppWindow>, state: &Arc<Mutex<MeshState>>) {
    let generation = GRID_PEERS_GENERATION
        .fetch_add(1, std::sync::atomic::Ordering::Relaxed)
        .wrapping_add(1);
    let weak = weak.clone();
    let state = Arc::clone(state);
    let spawned = std::thread::Builder::new()
        .name("thekvm-grid-peers".into())
        .spawn(move || {
            let peers = match control_request(ControlRequest::ListPeers) {
                Ok(ControlResponse::Peers(peers)) => peers,
                _ => Vec::new(),
            };
            let own_fp = Identity::load_or_create(&data_dir())
                .map(|identity| identity.fingerprint_hex())
                .unwrap_or_default();
            let own_name = kvm_core::Config::load(&data_dir().join("config.json"))
                .map(|config| config.device_name)
                .unwrap_or_else(|_| "This computer".to_owned());
            let entries = state
                .lock()
                .ok()
                .map(|guard| guard.entries.clone())
                .unwrap_or_default();
            let cell = |fingerprint: &str| -> (i32, i32) {
                entries
                    .iter()
                    .find(|entry| entry.fingerprint == fingerprint)
                    .map(|entry| (entry.col, entry.row))
                    .unwrap_or((-1, -1))
            };
            let mut rows: Vec<GridPeer> = Vec::new();
            if !own_fp.is_empty() {
                let (col, row) = cell(&own_fp);
                rows.push(GridPeer {
                    name: SharedString::from(own_name),
                    fingerprint: SharedString::from(own_fp.clone()),
                    col,
                    row,
                    is_self: true,
                });
            }
            for peer in peers {
                if peer.fingerprint_hex == own_fp {
                    continue;
                }
                let (col, row) = cell(&peer.fingerprint_hex);
                let name = if peer.name.trim().is_empty() {
                    "Unnamed computer".to_owned()
                } else {
                    peer.name.trim().to_owned()
                };
                rows.push(GridPeer {
                    name: SharedString::from(name),
                    fingerprint: SharedString::from(peer.fingerprint_hex.clone()),
                    col,
                    row,
                    is_self: false,
                });
            }
            if GRID_PEERS_GENERATION.load(std::sync::atomic::Ordering::Relaxed) != generation {
                return;
            }
            let _ = slint::invoke_from_event_loop(move || {
                if let Some(ui) = weak.upgrade() {
                    ui.set_grid_peers(ModelRc::new(VecModel::from(rows)));
                }
            });
        });
    if let Err(error) = spawned {
        ui_log(&format!(
            "grid: peer refresh worker failed to spawn ({error})"
        ));
    }
}

/// Resolve display names/addresses + push the grid to every peer (and
/// save the local layout). Runs the resolve on a worker thread: the
/// peer book round-trip must never block the UI thread. Names come
/// from the daemon's peer book (never fingerprint prefixes), so every
/// receiver sees real device names and handoffs verify by name.
fn spawn_mesh_push(
    weak: &slint::Weak<AppWindow>,
    placed: Vec<MeshEntry>,
    mode: String,
    flags: (bool, bool, bool),
) {
    if placed.len() < 2 {
        set_status(
            weak,
            "Place at least two computers in the grid first".into(),
        );
        return;
    }
    let weak = weak.clone();
    let _ = slint::invoke_from_event_loop({
        let weak = weak.clone();
        move || {
            if let Some(ui) = weak.upgrade() {
                ui.set_mesh_applying(true);
            }
        }
    });
    std::thread::spawn(move || {
        let (horizontal, vertical, wrap) = flags;
        // Resolve real names + dialable addresses from the peer book.
        let book_peers = match control_request(ControlRequest::ListPeers) {
            Ok(ControlResponse::Peers(peers)) => peers,
            _ => Vec::new(),
        };
        let own_fingerprint = Identity::load_or_create(&data_dir())
            .map(|identity| identity.fingerprint_hex().to_ascii_lowercase())
            .unwrap_or_default();
        let own_name = kvm_core::Config::load(&data_dir().join("config.json"))
            .map(|config| config.device_name)
            .unwrap_or_default();
        let mut resolved: Vec<MeshEntry> = Vec::with_capacity(placed.len());
        let mut screens: Vec<kvm_protocol::wire::MeshScreen> = Vec::with_capacity(placed.len());
        for entry in &placed {
            let fingerprint = entry.fingerprint.to_ascii_lowercase();
            let is_me = !own_fingerprint.is_empty() && fingerprint == own_fingerprint;
            let (name, address) = if is_me {
                (
                    if own_name.trim().is_empty() {
                        entry.name.clone()
                    } else {
                        own_name.clone()
                    },
                    None,
                )
            } else if let Some(peer) = book_peers
                .iter()
                .find(|peer| peer.fingerprint_hex.eq_ignore_ascii_case(&fingerprint))
            {
                (
                    if peer.name.trim().is_empty() {
                        entry.name.clone()
                    } else {
                        peer.name.clone()
                    },
                    peer.address.clone(),
                )
            } else {
                (entry.name.clone(), None)
            };
            let mut named = entry.clone();
            named.name = name.clone();
            resolved.push(named);
            screens.push(kvm_protocol::wire::MeshScreen {
                fingerprint_hex: fingerprint,
                node_name: name,
                col: entry.col,
                row: entry.row,
                address,
            });
        }
        save_mesh_layout_local(&resolved, horizontal, vertical, wrap);
        let mesh = kvm_protocol::wire::MeshConfig {
            mode: mode.clone(),
            screens,
            horizontal_edges: horizontal,
            vertical_edges: vertical,
            wrap_edges: wrap,
        };
        let result = control_request(ControlRequest::PushMesh { mesh });
        let message = match result {
            Ok(ControlResponse::Applied { .. }) => format!(
                "Grid applied | {} computers | outer edges wrap around",
                placed.len()
            ),
            Ok(other) => format!("Mesh push unexpected reply: {other:?}"),
            Err(error) => format!("Mesh push failed (saved locally): {error}"),
        };
        ui_log(&format!("mesh: {message}"));
        set_status(&weak, message);
        let _ = slint::invoke_from_event_loop(move || {
            if let Some(ui) = weak.upgrade() {
                ui.set_mesh_applying(false);
            }
        });
    });
}

/// Mirror a RECEIVED mesh layout (daemon config, written by
/// apply_mesh_config on a push) into the user config the link child
/// reads, so this machine's own sender routing uses the grid the
/// pusher arranged. Called periodically from the status poll; a no-op
/// when the layouts already agree.
fn mirror_received_layout() {
    let current = match control_request(ControlRequest::GetConfig) {
        Ok(ControlResponse::Config(config)) => config,
        _ => return,
    };
    if current.layout.screens.is_empty() {
        return;
    }
    let user = kvm_core::Config::load(&data_dir().join("config.json")).unwrap_or_default();
    if user.layout == current.layout {
        return;
    }
    mirror_user_config(
        &current.device_name,
        current.mode,
        current.allow_lock_screen_control,
        current.clipboard_enabled,
        None,
        Some(current.layout.clone()),
        None,
        None,
        None,
        None,
        None,
        None,
    );
    ui_log("mesh: mirrored received grid into user config for the link child");
}

fn save_mesh_layout_local(
    entries: &[MeshEntry],
    horizontal_edges: bool,
    vertical_edges: bool,
    wrap_edges: bool,
) {
    let path = data_dir().join("config.json");
    let Ok(mut config) = kvm_core::Config::load(&path) else {
        return;
    };
    // Self is identified by FINGERPRINT, never by name: a grid entry's
    // display name can be a stale prefix, but the fingerprint is exact.
    let own_fingerprint = Identity::load_or_create(&data_dir())
        .map(|identity| identity.fingerprint_hex().to_ascii_lowercase())
        .unwrap_or_default();
    let mut layout = kvm_core::Layout::default();
    layout.horizontal_edges = horizontal_edges;
    layout.vertical_edges = vertical_edges;
    layout.wrap_edges = wrap_edges;
    let mut self_screen = None;
    for (index, entry) in entries.iter().enumerate() {
        let is_me =
            !own_fingerprint.is_empty() && entry.fingerprint.eq_ignore_ascii_case(&own_fingerprint);
        layout.screens.push(kvm_core::Screen {
            id: kvm_core::ScreenId(index as u32 + 1),
            name: entry.name.clone(),
            x: entry.col,
            y: entry.row,
            width: 1920,
            height: 1080,
            peer_fingerprint: if is_me {
                None
            } else {
                Some(entry.fingerprint.to_ascii_lowercase())
            },
        });
        if is_me {
            self_screen = Some(kvm_core::ScreenId(index as u32 + 1));
        }
    }
    if self_screen.is_none() {
        self_screen = layout.screens.first().map(|screen| screen.id);
    }
    layout.self_screen = self_screen;
    config.layout = layout;
    let _ = config.save(&path);
}

/// Read the pending-delete fingerprint off the Slint side. Runs on the
/// Slint event loop (inside a callback), so a direct upgrade read is
/// exact; empty means nothing was pending.
fn ui_pending_delete(weak: &slint::Weak<AppWindow>) -> Option<String> {
    let fingerprint = weak
        .upgrade()
        .map(|ui| ui.get_pending_delete().to_string())
        .unwrap_or_default();
    (!fingerprint.is_empty()).then_some(fingerprint)
}

/// Delete a peer (Advanced Remove + Settings trash confirmation):
/// unpair at the daemon AND clear the user book, then refresh the
/// peer list (which repopulates Allowed connections too).
fn revoke_peer_now(weak: &slint::Weak<AppWindow>, fingerprint: &str) {
    let weak = weak.clone();
    let fingerprint = fingerprint.to_owned();
    std::thread::spawn(move || {
        match control_request(ControlRequest::Unpair {
            fingerprint_hex: fingerprint.clone(),
        }) {
            Ok(ControlResponse::Unpaired { .. }) => {
                // Revocation must clear BOTH books: the user book would
                // otherwise resurrect the trust at the next automatic
                // setup pass (which mirrors user pins into the daemon).
                if let Ok(mut book) = kvm_protocol::pairing::PeerBook::load_or_create(&data_dir()) {
                    match book.unpin(&fingerprint) {
                        Ok(true) => ui_log("revoke: removed peer from user book too"),
                        Ok(false) => {}
                        Err(error) => {
                            ui_log(&format!("revoke: user book removal failed: {error:#}"))
                        }
                    }
                }
                set_status(&weak, format!("Revoked peer {fingerprint}"));
                if let Ok(ControlResponse::Peers(peers)) =
                    control_request(ControlRequest::ListPeers)
                {
                    set_peer_list(&weak, peers);
                }
            }
            Ok(ControlResponse::Error { message }) => set_status(&weak, message),
            Ok(other) => set_status(&weak, format!("Unexpected revoke response: {other:?}")),
            Err(error) => set_status(&weak, format!("Peer revocation failed: {error}")),
        }
    });
}

/// Fine hundredths (20..=400 = 0.20x..=4.00x) for one peer, upgrading a
/// legacy 1..=10 step-only record if it was not normalized yet.
fn peer_speed_fine(peer: &kvm_protocol::pairing::Peer) -> (u16, u16) {
    let pointer = if peer.pointer_speed_fine == 0 {
        kvm_protocol::pairing::speed_fine_from_step(peer.pointer_speed)
    } else {
        kvm_protocol::pairing::clamped_speed_fine(peer.pointer_speed_fine)
    };
    let scroll = if peer.scroll_speed_fine == 0 {
        kvm_protocol::pairing::speed_fine_from_step(peer.scroll_speed)
    } else {
        kvm_protocol::pairing::clamped_speed_fine(peer.scroll_speed_fine)
    };
    (pointer, scroll)
}

/// Apply the daemon's refreshed peer rows to the cached roster speeds so
/// `refresh_roster` publishes the just-applied values to the Slint models.
fn apply_peer_speeds_from_daemon(peers: &[kvm_protocol::pairing::Peer]) {
    let Ok(mut rows) = roster_peers_slot().lock() else {
        return;
    };
    for row in rows.iter_mut() {
        if let Some(peer) = peers
            .iter()
            .find(|peer| peer.fingerprint_hex.eq_ignore_ascii_case(&row.2))
        {
            let (pointer, scroll) = peer_speed_fine(peer);
            row.4 = pointer;
            row.5 = scroll;
        }
    }
}

#[derive(Clone)]
struct PeerSpeedUpdate {
    fingerprint: String,
    pointer_fine: Option<u16>,
    scroll_fine: Option<u16>,
}

static PEER_SPEED_UPDATE: std::sync::OnceLock<(
    std::sync::Mutex<Option<PeerSpeedUpdate>>,
    std::sync::Condvar,
)> = std::sync::OnceLock::new();
static PEER_SPEED_WORKER_STARTED: std::sync::OnceLock<()> = std::sync::OnceLock::new();

fn peer_speed_channel(
) -> &'static (
    std::sync::Mutex<Option<PeerSpeedUpdate>>,
    std::sync::Condvar,
) {
    PEER_SPEED_UPDATE
        .get_or_init(|| (std::sync::Mutex::new(None), std::sync::Condvar::new()))
}

fn queue_peer_speed_update(update: PeerSpeedUpdate) {
    let (lock, wake) = peer_speed_channel();
    if let Ok(mut slot) = lock.lock() {
        if let Some(pending) = slot.as_mut() {
            if pending.fingerprint.eq_ignore_ascii_case(&update.fingerprint) {
                // Merge fields from successive pointer/scroll drags so one
                // axis can never overwrite the other's newer value.
                if update.pointer_fine.is_some() {
                    pending.pointer_fine = update.pointer_fine;
                }
                if update.scroll_fine.is_some() {
                    pending.scroll_fine = update.scroll_fine;
                }
                wake.notify_one();
                return;
            }
        }
        *slot = Some(update);
        wake.notify_one();
    }
}

fn start_peer_speed_worker(weak: slint::Weak<AppWindow>) {
    if PEER_SPEED_WORKER_STARTED.set(()).is_err() {
        return;
    }
    let _ = std::thread::Builder::new()
        .name("thekvm-speed-sync".into())
        .spawn(move || {
            let (lock, wake) = peer_speed_channel();
            loop {
                let update = {
                    let mut slot = lock.lock().unwrap_or_else(|error| error.into_inner());
                    while slot.is_none() {
                        slot = wake.wait(slot).unwrap_or_else(|error| error.into_inner());
                    }
                    slot.take().expect("pending speed update")
                };
                let short = update.fingerprint[..8.min(update.fingerprint.len())].to_owned();
                match control_request(ControlRequest::SetPeerSpeeds {
                    fingerprint_hex: update.fingerprint.clone(),
                    pointer: None,
                    scroll: None,
                    pointer_fine: update.pointer_fine,
                    scroll_fine: update.scroll_fine,
                    revision: None,
                }) {
                    Ok(ControlResponse::Peers(peers)) => {
                        apply_peer_speeds_from_daemon(&peers);
                        refresh_roster(&weak);
                        ui_log(&format!(
                            "peer speeds {short} pointer={:?} scroll={:?}",
                            update.pointer_fine, update.scroll_fine
                        ));
                    }
                    Ok(ControlResponse::Error { message }) => {
                        set_status(&weak, format!("Cannot set speeds: {message}"))
                    }
                    Ok(other) => set_status(
                        &weak,
                        format!("Cannot set speeds: unexpected daemon response {other:?}"),
                    ),
                    Err(error) => set_status(&weak, format!("Cannot set speeds: {error}")),
                }
                // Small pacing window: coalesces multi-hundred-Hz drag
                // events to latest-wins without delaying the first effect.
                std::thread::sleep(std::time::Duration::from_millis(14));
            }
        });
}

fn set_peer_list(weak: &slint::Weak<AppWindow>, peers: Vec<kvm_protocol::pairing::Peer>) {
    let text = if peers.is_empty() {
        "No trusted peers".to_owned()
    } else {
        // Names and addresses only: the fingerprint is an implementation
        // detail, kept behind Settings > Advanced.
        peers
            .iter()
            .map(|peer| {
                let name = if peer.name.trim().is_empty() {
                    "Unnamed computer"
                } else {
                    peer.name.trim()
                };
                let address = merged_display_address(
                    &peer.fingerprint_hex,
                    peer.address.as_deref().unwrap_or(""),
                );
                match address.as_str() {
                    "" => name.to_owned(),
                    address => format!("{name} | {address}"),
                }
            })
            .collect::<Vec<_>>()
            .join("\n")
    };
    let advanced = peers
        .iter()
        .map(|peer| {
            let name = if peer.name.trim().is_empty() {
                "Unnamed computer"
            } else {
                peer.name.trim()
            };
            format!("{name} | {}", peer.fingerprint_hex)
        })
        .collect::<Vec<_>>()
        .join("\n");
    // Per-computer rows on the details card: the FIRST paired computer
    // (TheKVM is currently a two-machine link) supplies its own address
    // and fingerprint so both machines show an honest one-card tale.
    let first = peers.first();
    let detail_name = first
        .map(|peer| peer.name.trim().to_owned())
        .unwrap_or_default();
    let detail_address = first
        .map(|peer| {
            merged_display_address(
                &peer.fingerprint_hex,
                peer.address.as_deref().unwrap_or(""),
            )
        })
        .unwrap_or_default();
    let detail_fingerprint = first
        .map(|peer| peer.fingerprint_hex.clone())
        .unwrap_or_default();
    let detail_active = if peer_linked_now(&detail_fingerprint, &detail_address) {
        active_address_for_peer(&detail_fingerprint, &detail_address)
    } else {
        None
    };
    let detail_markup = address_styled_text(&detail_address, detail_active.as_deref());
    set_details_peer_selection(&detail_fingerprint, &detail_address);
    let mut roster_cache: RosterRows = Vec::new();
    for peer in &peers {
        let name = if peer.name.trim().is_empty() {
            "Unnamed computer".to_owned()
        } else {
            peer.name.trim().to_owned()
        };
        let (pointer_fine, scroll_fine) = peer_speed_fine(peer);
        roster_cache.push((
            name,
            peer.address.clone().unwrap_or_default(),
            peer.fingerprint_hex.clone(),
            peer.kind == kvm_core::ClientKind::Android,
            pointer_fine,
            scroll_fine,
        ));
    }
    set_roster_peers(&roster_cache);
    refresh_roster(weak);
    let _ = slint::invoke_from_event_loop({
        let weak = weak.clone();
        move || {
            if let Some(ui) = weak.upgrade() {
                ui.set_peer_list(SharedString::from(text));
                // Live connected/active rows come from refresh_roster; do not
                // overwrite them here with a disconnected snapshot.
                ui.set_trusted_peers_advanced(SharedString::from(advanced));
                ui.set_details_peer_name(SharedString::from(detail_name));
                ui.set_details_peer_address(SharedString::from(detail_address));
                ui.set_details_peer_address_markup(detail_markup);
                ui.set_details_peer_fingerprint(SharedString::from(detail_fingerprint));
            }
        }
    });
}

fn set_incoming_pairing(weak: &slint::Weak<AppWindow>, pairings: Vec<PendingPairing>) {
    let (summary, fingerprint, verification_code) = match pairings.first() {
        Some(pairing) => {
            let suffix = if pairings.len() > 1 {
                format!(" (+{} more)", pairings.len() - 1)
            } else {
                String::new()
            };
            (
                format!(
                    "{} | {} | {}{}",
                    pairing.node_name, pairing.address, pairing.fingerprint_hex, suffix
                ),
                pairing.fingerprint_hex.clone(),
                pairing.verification_code.clone(),
            )
        }
        None => (String::new(), String::new(), String::new()),
    };
    let _ = slint::invoke_from_event_loop({
        let weak = weak.clone();
        move || {
            if let Some(ui) = weak.upgrade() {
                // Taskbar/dock visibility: a minimized window must still
                // announce the request. Restored when the request clears.
                if summary.is_empty() {
                    ui.set_title_alert(SharedString::new());
                } else {
                    ui.set_title_alert(SharedString::from(" | incoming pairing!"));
                }
                ui.set_incoming_pairing(SharedString::from(summary));
                ui.set_incoming_pairing_fingerprint(SharedString::from(fingerprint));
                ui.set_incoming_verification_code(SharedString::from(verification_code));
            }
        }
    });
}

/// Persist the link peer as this machine's auto-connect dial target:
/// sets auto_connect_enabled in daemon config with the peer's address (and
/// mirrors to the user config.json), exactly like the Settings switch. This
/// is what the "Auto-connect this computer next time" checkbox in an approval
/// card means: a one-time human decision, silent links from then on.
fn remember_peer_for_auto_connect(weak: &slint::Weak<AppWindow>, address: String) {
    let weak = weak.clone();
    std::thread::spawn(move || {
        let current = match control_request(ControlRequest::GetConfig) {
            Ok(ControlResponse::Config(config)) => config,
            _ => return,
        };
        if let Ok(ControlResponse::Applied { .. }) = control_request(ControlRequest::SetConfig {
            device_name: Some(current.device_name.clone()),
            mode: Some(current.mode),
            allow_lock_screen_control: Some(current.allow_lock_screen_control),
            allow_prelogin_auto_connect: None,
            listen_port: None,
            layout: None,
            auto_connect_address: Some(address.clone()),
            clear_auto_connect: false,
            clipboard_enabled: Some(current.clipboard_enabled),
            clipboard_max_mb: None,
            edge_mode: None,
            transport: None,
            reverse_scroll: None,
            auto_discover: None,
            double_edge_style: None,
            auto_connect_enabled: Some(true),
            manual_control_enabled: None,
            hotkey_switch_enabled: None,
        }) {
            mirror_user_config(
                &current.device_name,
                current.mode,
                current.allow_lock_screen_control,
                current.clipboard_enabled,
                None,
                None,
                None,
                None,
                None,
                None,
                None,
                None,
            );
            let _ = slint::invoke_from_event_loop({
                let weak = weak.clone();
                let addr = address.clone();
                move || {
                    if let Some(ui) = weak.upgrade() {
                        ui.set_auto_connect_on_start(true);
                        ui.set_auto_connect_known(true);
                        ui.set_auto_connect_address(SharedString::from(addr));
                    }
                }
            });
            ui_log(&format!("auto-connect: remembered {address}"));
            set_status(
                &weak,
                format!("Auto-connect armed: reconnects silently to {address} at startup."),
            );
        }
    });
}

fn decide_incoming_pairing(
    weak: &slint::Weak<AppWindow>,
    fingerprint: String,
    approved: bool,
    autoconnect: bool,
) {
    let weak = weak.clone();
    std::thread::spawn(move || {
        // Best-effort address lookup for the auto-connect remember: ask the
        // daemon what it knows about this pending pairing. Empty address ->
        // skip silently; the approval itself still lands.
        let address = if approved && autoconnect {
            match control_request(ControlRequest::ListPendingPairings) {
                Ok(ControlResponse::PendingPairings(pairings)) => pairings
                    .into_iter()
                    .find(|p| p.fingerprint_hex.eq_ignore_ascii_case(&fingerprint))
                    .map(|p| p.address)
                    .unwrap_or_default(),
                _ => String::new(),
            }
        } else {
            String::new()
        };
        let request = if approved {
            ControlRequest::ApprovePairing {
                fingerprint_hex: fingerprint.clone(),
            }
        } else {
            ControlRequest::RejectPairing {
                fingerprint_hex: fingerprint.clone(),
            }
        };
        match control_request(request) {
            Ok(ControlResponse::PairingApproved { .. }) if approved => {
                set_status(&weak, format!("Approved incoming pairing {fingerprint}"));
                set_incoming_pairing(&weak, Vec::new());
                if !address.is_empty() {
                    remember_peer_for_auto_connect(&weak, address);
                }
            }
            Ok(ControlResponse::PairingRejected { .. }) if !approved => {
                set_status(&weak, format!("Rejected incoming pairing {fingerprint}"));
                set_incoming_pairing(&weak, Vec::new());
            }
            Ok(ControlResponse::Error { message }) => set_status(&weak, message),
            Ok(other) => set_status(&weak, format!("Unexpected pairing decision: {other:?}")),
            Err(error) => set_status(&weak, format!("Pairing decision failed: {error}")),
        }
    });
}

/// Show the first queued inbound link (name + address) in the strip and
/// the Connect tab. Empty clears both. Mirrors the pairing strip so a
/// link request is unmissable on any tab.
fn set_incoming_link(weak: &slint::Weak<AppWindow>, links: Vec<PendingLink>) {
    let (summary, fingerprint) = match links.first() {
        Some(link) => {
            let suffix = if links.len() > 1 {
                format!(" (+{} more)", links.len() - 1)
            } else {
                String::new()
            };
            (
                format!("{} | {}{}", link.node_name, link.address, suffix),
                link.fingerprint_hex.clone(),
            )
        }
        None => (String::new(), String::new()),
    };
    let _ = slint::invoke_from_event_loop({
        let weak = weak.clone();
        move || {
            if let Some(ui) = weak.upgrade() {
                if summary.is_empty() {
                    ui.set_title_alert(SharedString::new());
                } else {
                    ui.set_title_alert(SharedString::from(" | incoming link!"));
                }
                ui.set_incoming_link(SharedString::from(summary));
                ui.set_incoming_link_fingerprint(SharedString::from(fingerprint));
            }
        }
    });
}

// The arguments are the app's shared session slots plus the one decision;
// bundling them into a struct would only move the same list into a
// constructor at both call sites.
#[allow(clippy::too_many_arguments)]
fn decide_incoming_link(
    weak: &slint::Weak<AppWindow>,
    pending_links: &Arc<Mutex<Vec<PendingLink>>>,
    session: &Arc<Mutex<Option<Session>>>,
    pending_pair: &Arc<Mutex<Option<PendingPair>>>,
    data_dir: &std::path::Path,
    fingerprint: String,
    approved: bool,
    autoconnect: bool,
) {
    // The daemon keys approvals by (fingerprint, epoch): look the epoch
    // AND the dial-back address up in the last polled queue. A stale click
    // (queue already moved on) reports instead of approving blindly.
    let (link_id, link_address) = pending_links
        .lock()
        .ok()
        .and_then(|slot| {
            slot.iter()
                .find(|link| link.fingerprint_hex == fingerprint)
                .map(|link| (link.link_id, link.address.clone()))
        })
        .unwrap_or((None, String::new()));
    let weak = weak.clone();
    let session = session.clone();
    let pending_pair = pending_pair.clone();
    let data_dir = data_dir.to_path_buf();
    std::thread::spawn(move || {
        let Some(link_id) = link_id else {
            set_status(
                &weak,
                "That link request is gone already | it was answered, timed out, or superseded."
                    .into(),
            );
            return;
        };
        let request = if approved {
            ControlRequest::ApproveLink {
                fingerprint_hex: fingerprint.clone(),
                link_id: Some(link_id),
            }
        } else {
            ControlRequest::RejectLink {
                fingerprint_hex: fingerprint.clone(),
                link_id: Some(link_id),
            }
        };
        match control_request(request) {
            Ok(ControlResponse::LinkApproved { .. }) if approved => {
                ui_log(&format!(
                    "link: approved inbound epoch {link_id} from {fingerprint}"
                ));
                // Arm the reverse half NOW instead of waiting for the next
                // poll tick: until our dial-back child is up, this computer
                // can be driven but cannot drive back — the exact one-way
                // trap. The poll's follow_link would do it a second later;
                // doing it here makes both directions live together.
                // The address dialed MUST be dialable: older daemons queued
                // the socket's ephemeral source port here, and dialling
                // that back times out forever while wedging the session
                // slot (blocking the correct dial-back). Prefer the live
                // session registry (always dialable), then the recent
                // registry, and only then the queued host on the standard
                // daemon port. A Be-controlled-only machine never dials
                // (same gate as follow_link).
                let ceremony_open = pending_pair.lock().ok().is_some_and(|slot| slot.is_some());
                let dial_address = match control_request(ControlRequest::Status) {
                    Ok(ControlResponse::Status(status)) => {
                        if status.mode == kvm_core::Mode::ClientOnly || ceremony_open {
                            None
                        } else {
                            status
                                .sessions
                                .iter()
                                .find(|session| {
                                    session.fingerprint_hex == fingerprint
                                        && session.link_id == Some(link_id)
                                })
                                .map(|session| session.address.clone())
                                .or_else(|| {
                                    status
                                        .recent_inbound
                                        .iter()
                                        .find(|recent| {
                                            recent.fingerprint_hex == fingerprint
                                                && recent.link_id == Some(link_id)
                                        })
                                        .map(|recent| recent.address.clone())
                                })
                                .or_else(|| dialable_host_port(&link_address))
                        }
                    }
                    _ => dialable_host_port(&link_address),
                };
                // The remember is the same dialable address used for the
                // dial-back (never the ephemeral source port). Clone before it
                // is moved into spawn_dial_back.
                let remember_address = dial_address.clone();
                let already_running = session.lock().ok().is_some_and(|slot| slot.is_some());
                if !already_running {
                    match dial_address {
                        Some(address) => {
                            set_status(
                                &weak,
                                format!("Approved {fingerprint} | arming two-way edge…"),
                            );
                            spawn_dial_back(
                                &weak,
                                &session,
                                &pending_pair,
                                &data_dir,
                                address,
                                Some(link_id),
                            );
                        }
                        None => {
                            set_status(&weak, format!("Approved incoming link {fingerprint}"));
                        }
                    }
                } else {
                    set_status(&weak, format!("Approved incoming link {fingerprint}"));
                }
                if autoconnect {
                    // One-time approval, silent links from now on: pin the
                    // peer as this machine's auto-connect target.
                    let address = remember_address.or_else(|| dialable_host_port(&link_address));
                    if let Some(address) = address {
                        remember_peer_for_auto_connect(&weak, address);
                    }
                }
            }
            Ok(ControlResponse::LinkRejected { .. }) if !approved => {
                set_status(&weak, format!("Rejected incoming link {fingerprint}"));
                ui_log(&format!(
                    "link: rejected inbound epoch {link_id} from {fingerprint}"
                ));
            }
            Ok(ControlResponse::Error { message }) => set_status(&weak, message),
            Ok(other) => set_status(&weak, format!("Unexpected link decision: {other:?}")),
            Err(error) => set_status(&weak, format!("Link decision failed: {error}")),
        }
    });
}

/// Re-link right after a mid-session settings change, with visible
/// progress: stops the stale child (which routed and captured under the
/// old values) and immediately re-arms the link instead of leaving a
/// dead "Link stopped — Connect again" behind. The Connect-tab spinner
/// (`set_link_connecting`) shows the reconnection working.
///
/// Dial-back (station) halves re-arm on the SAME live epoch through the
/// poll loop — no new approval, no new epoch. User-dialed halves do the
/// full bilateral hang-up of the stale epoch (ban + peer notify, the
/// Disconnect rule) and then auto-Connect fresh (the peer approves the
/// new epoch once, like any fresh link). When this machine must not
/// dial out (receiver-only), it only stops.
#[allow(clippy::too_many_arguments, clippy::type_complexity)]
fn relink_with_new_settings(
    weak: &slint::Weak<AppWindow>,
    session: &Arc<Mutex<Option<Session>>>,
    pending: &Arc<Mutex<Option<PendingPair>>>,
    data_dir: &std::path::Path,
    last_inbound: &Arc<Mutex<Option<(String, Option<u64>)>>>,
    applied_summary: String,
    may_dial_out: bool,
) {
    let snapshot = session.lock().ok().and_then(|slot| {
        slot.as_ref()
            .map(|session| (session.address.clone(), session.link_id, session.dialback))
    });
    let Some((address, link_id, dialback)) = snapshot else {
        set_status(weak, applied_summary);
        return;
    };
    if dialback {
        // Station half: our outbound dies, but the peer's inbound-to-us
        // is still live on the same approved epoch, so the poll's
        // follow_link redials it back within a tick. Reset the transition
        // latch first: without it the poll sees "same link as before"
        // (no announce, throttled redial, stuck spinner) instead of the
        // fresh-link path that re-arms at once.
        if let Ok(mut slot) = last_inbound.lock() {
            *slot = None;
        }
        ui_log("settings change: stopping station half; it re-arms on the live epoch");
        stop_session(weak, session, "Link stopped");
        set_link_connecting(weak, true);
        set_status(weak, format!("{applied_summary}. Re-arming the link…"));
        return;
    }
    if !may_dial_out {
        stop_session(weak, session, "Link stopped");
        set_status(weak, format!("{applied_summary}. Link stopped."));
        return;
    }
    // User-dialed half: bilateral hang-up first (stale redials must
    // never resurrect the old epoch mid-reconnect), then a fresh
    // auto-Connect with progress.
    if let Some(link_id) = link_id {
        end_link(link_id);
    }
    stop_session(weak, session, "Link stopped");
    let data_dir_notify = data_dir.to_path_buf();
    let address_notify = address.clone();
    std::thread::spawn(move || {
        if let Some(fingerprint) = fingerprint_for_address(&data_dir_notify, &address_notify) {
            notify_peer_ended(&fingerprint, Some(&address_notify), link_id);
        }
    });
    ui_log(&format!(
        "{applied_summary} | auto re-dialing {address} with the new settings"
    ));
    set_link_connecting(weak, true);
    start_session_flow(weak, pending, data_dir, session, address, None);
}

/// Deskflow-simple connect flow: type (or scan) the other computer's
/// address, press Connect. A trusted peer connects immediately; a new peer
/// runs the six-digit ceremony first, then connects. The controller session
/// dials with the daemon identity (the same fingerprint the ceremony pins),
/// so no privileged state is ever needed on the controller side and
/// reconnects never re-run the ceremony.
///
/// NODE side of the station/node contract: this computer dials out to a
/// waiting station. "Connected" is reported only after the session child
/// confirms a live connection; until then the status says connecting.
fn start_session_flow(
    weak: &slint::Weak<AppWindow>,
    pending: &Arc<Mutex<Option<PendingPair>>>,
    data_dir: &std::path::Path,
    session: &Arc<Mutex<Option<Session>>>,
    address: String,
    pairing_code: Option<String>,
) {
    // A manual Connect is explicit intent: lift any Disconnect tombstone
    // for this peer before the automatic-dial-back suppression is consulted.
    clear_dialback_tombstone(&address);
    clear_autoconnect_ban(&address);
    // Lift the daemon's inbound Disconnect latch for this peer. Without
    // this, a manual Connect would be one-way: we could drive out but the
    // peer's dial-back would be refused as "locally disconnected".
    if let Some(fingerprint) = fingerprint_for_address(data_dir, &address) {
        let _ = control_request(ControlRequest::ClearDisconnect {
            fingerprint_hex: fingerprint,
        });
    }
    // Reap a dead previous session first so a stale slot can never wedge
    // reconnect behind a permanent "Already connected".
    if let Ok(mut slot) = session.lock() {
        let dead = slot
            .as_mut()
            .is_some_and(|session| matches!(session.child.try_wait(), Ok(Some(_)) | Err(_)));
        if dead {
            *slot = None;
            set_session(weak, None);
        }
        // A user Connect always supersedes the automatic station
        // dial-back; anything else already running blocks with guidance.
        let dialback_active = slot.as_ref().is_some_and(|session| session.dialback);
        let any_active = slot.is_some();
        drop(slot);
        if dialback_active {
            ui_log("pairing: user Connect supersedes the automatic dial-back");
            stop_session(weak, session, "Previous session stopped");
        } else if any_active {
            set_status(weak, "Already connected | Disconnect first".into());
            return;
        }
    }
    let weak = weak.clone();
    let pending = pending.clone();
    let session = session.clone();
    let data_dir = data_dir.to_owned();
    std::thread::spawn(move || {
        // A fresh Connect supersedes any lingering code check: dropping the
        // old pairing channel tells the station to withdraw its popup, so
        // retries never stack duplicate requests there.
        if pending
            .lock()
            .ok()
            .and_then(|mut slot| slot.take())
            .is_some()
        {
            ui_log("pairing: previous code check superseded by a new Connect");
            set_pending(&weak, String::new(), String::new(), String::new());
        }
        // A receiver-only machine must not initiate sessions; the daemon
        // would refuse them. Refuse early with guidance instead of a
        // cryptic failure. When the daemon is unreachable the mode cannot
        // be checked, so the session is attempted anyway and the daemon
        // reports the real error. This check runs here (not on the UI
        // thread) so a wedged control endpoint can never freeze the app.
        if let Ok(ControlResponse::Status(status)) = control_request(ControlRequest::Status) {
            if status.mode == kvm_core::Mode::ClientOnly {
                set_status(
                    &weak,
                    "This computer is set to 'Client', so it cannot dial out. Press 'Server' or 'Both ways' above, then Connect again.".into(),
                );
                return;
            }
        }
        let node_name = kvm_core::Config::load(&data_dir.join("config.json"))
            .map(|config| config.device_name)
            .unwrap_or_else(|_| fallback_node_name());
        set_peer_address_field(&weak, &address);
        // Fast path for already-pinned peers when no pairing code was typed:
        // skip the 10s `PairRequest` round-trip and launch `kvm-daemon connect`
        // directly (which verifies TLS pinning, heals changed LAN IPs, and
        // retries across reboots). If the peer was reset on the other side,
        // `relay_session_progress` catches 3x "peer is not paired", unpins
        // locally, and re-runs this flow into `pair_prepare`.
        if pairing_code.is_none() && fingerprint_for_address(&data_dir, &address).is_some() {
            set_status(&weak, format!("Connecting to {address}…"));
            remember_auto_connect_peer(&data_dir, &address);
            spawn_session(&weak, &session, &pending, &data_dir, address);
            return;
        }
        set_status(&weak, format!("Contacting {address}…"));
        let mut dial_address = address.clone();
        let mut healed_address: Option<String> = None;
        let pair = match pair_prepare(&dial_address, &data_dir, &node_name, pairing_code.clone()) {
            Ok(pair) => pair,
            Err(error) => {
                // A trusted peer's stored LAN address goes stale when DHCP
                // hands it a new IP. Discovery never grants trust: the retry
                // address must advertise the fingerprint this address's
                // pinned peer already has, and the QUIC dial still verifies
                // that certificate before anything is trusted or saved.
                match healed_address_for(&data_dir, &address) {
                    Some(fresh) if fresh != address => {
                        ui_log(&format!(
                            "pairing: {address} did not answer ({error:#}); retrying the pinned peer at discovered {fresh}"
                        ));
                        dial_address = fresh.clone();
                        healed_address = Some(fresh);
                        set_peer_address_field(&weak, &dial_address);
                        set_status(
                            &weak,
                            format!("{address} did not answer | trying the same computer at {dial_address}…"),
                        );
                        match pair_prepare(&dial_address, &data_dir, &node_name, pairing_code) {
                            Ok(pair) => pair,
                            Err(second) => {
                                set_status(
                                    &weak,
                                    format!(
                                        "Cannot reach {address} (the pinned peer at {dial_address} also failed): {second}"
                                    ),
                                );
                                return;
                            }
                        }
                    }
                    _ => {
                        set_status(&weak, format!("Cannot reach {address}: {error}"));
                        return;
                    }
                }
            }
        };
        if healed_address.is_some() {
            persist_healed_address(
                &data_dir,
                &pair.peer_fingerprint,
                &pair.peer_node_name,
                &pair.address,
            );
        }
        // Already trusted: skip the ceremony entirely.
        if is_controller_peer_pinned(&data_dir, &pair.peer_fingerprint) {
            set_status(&weak, format!("Connecting to {}…", pair.peer_node_name));
            spawn_session(&weak, &session, &pending, &data_dir, pair.address);
            return;
        }
        let fingerprint = pair.peer_fingerprint.clone();
        let peer_name = pair.peer_node_name.clone();
        let code = pair.verification_code.clone();
        // Typed-code pairing, approved by the station itself: finish
        // immediately on the held-open channel. No compare screen
        // ever shows (there is nothing left for either human to
        // approve), and the misleading "approve it there too" text
        // must never appear for this path.
        if pair.station_pre_approved {
            ui_log(&format!(
                "pairing: station {peer_name} approved via typed code; finishing without a code screen"
            ));
            set_status(
                &weak,
                format!("{peer_name} approved automatically | finishing pairing…"),
            );
            run_pair_confirm(&weak, data_dir, &session, &pending, pair);
            return;
        }
        let generation = pair.generation;
        let typed_code_sent = pair.typed_code_sent;
        // Hold the pairing channel open (stored in the slot) and
        // watch it: if the station ends the request (expiry,
        // restart, denial-by-closure), the code screen must die
        // with it instead of showing stale digits forever. Only
        // this generation may clear the screen.
        let watch_connection = pair
            .pairing
            .as_ref()
            .map(|channel| channel.connection.clone());
        if let Ok(mut slot) = pending.lock() {
            *slot = Some(pair);
        }
        if let Some(watch_connection) = watch_connection {
            let watch_weak = weak.clone();
            let watch_pending = pending.clone();
            let watch_address = address.clone();
            std::thread::spawn(move || {
                runtime().block_on(async move {
                    watch_connection.closed().await;
                });
                let live = watch_pending.lock().ok().is_some_and(|slot| {
                    slot.as_ref()
                        .is_some_and(|current| current.generation == generation)
                });
                if live {
                    if let Ok(mut slot) = watch_pending.lock() {
                        *slot = None;
                    }
                    ui_log("pairing: station ended the request; code screen cleared");
                    set_pending(&watch_weak, String::new(), String::new(), String::new());
                    set_status(
                        &watch_weak,
                        format!(
                            "The request on {watch_address} ended before approval | press Connect again for a fresh code."
                        ),
                    );
                }
            });
        }
        set_status(&weak, pair_status_text(&peer_name, &code, typed_code_sent));
        set_pending(&weak, fingerprint, code, peer_name);
    });
}

/// Finish a pairing on the held-open channel: send PairConfirm, wait for the
/// station's answer, pin on Accepted and start the session. Shared by the
/// manual Confirm click (compare-codes path) and the automatic finish
/// (typed-code path: the station already approved, so no code screen ever
/// shows and this runs immediately).
fn run_pair_confirm(
    weak: &slint::Weak<AppWindow>,
    data_dir: std::path::PathBuf,
    session: &Arc<Mutex<Option<Session>>>,
    pending_arc: &Arc<Mutex<Option<PendingPair>>>,
    pending: PendingPair,
) {
    let weak = weak.clone();
    let confirm_data_dir = data_dir;
    let confirm_session = session.clone();
    let confirm_pending = pending_arc.clone();
    std::thread::spawn(move || {
        // The user compared the six-digit code on both screens and
        // approved (or the station pre-approved via the typed code):
        // confirm on the pairing channel we held open, then wait for the
        // station's answer. It may have approved already (answer is
        // instant) or still be deciding (we wait, saying so). Only an
        // Accepted pins the peer locally and starts the session — a
        // one-sided local pin is exactly the trap that used to wedge
        // reconnects forever.
        let mut pending = pending;
        let Some(mut channel) = pending.pairing.take() else {
            ui_log("pairing: confirm without an open channel");
            set_status(
                &weak,
                "Pairing channel is gone | press Connect again.".into(),
            );
            return;
        };
        let peer_name = pending.peer_node_name.clone();
        set_status(&weak, format!("Waiting for approval on {peer_name}…"));
        ui_log(&format!(
            "pairing: codes approved locally, awaiting {peer_name}"
        ));
        let answer = runtime().block_on(async {
            write_frame(
                &mut channel.send,
                &WireMessage::PairConfirm {
                    server_fingerprint_hex: pending.peer_fingerprint.clone(),
                },
            )
            .await?;
            tokio::time::timeout(
                std::time::Duration::from_secs(150),
                read_frame(&mut channel.recv),
            )
            .await
            .map_err(|_| anyhow::anyhow!("timed out waiting for {peer_name} to approve (150s)"))?
            .context("peer closed pairing without answering")?
            .context("peer closed pairing without answering")
        });
        match answer {
            Ok(WireMessage::Accepted { .. }) => {
                match pin_controller_peer(&confirm_data_dir, &pending) {
                    Ok(()) => {
                        set_pending(&weak, String::new(), String::new(), String::new());
                        set_status(&weak, format!("Paired with {peer_name}"));
                        ui_log(&format!("pairing: accepted by {peer_name}"));
                        // Mirror the trust into the daemon book (reverse
                        // sessions must open too) and take the Machine-1
                        // default arrangement when none is saved yet.
                        pin_daemon_peer(
                            &pending.peer_fingerprint,
                            &peer_name,
                            Some(&pending.address),
                        );
                        remember_auto_connect_peer(&confirm_data_dir, &pending.address);
                        ensure_default_arrangement(&peer_name, &pending.peer_fingerprint);
                        spawn_session(
                            &weak,
                            &confirm_session,
                            &confirm_pending,
                            &confirm_data_dir,
                            pending.address,
                        );
                    }
                    Err(error) => {
                        ui_log(&format!("pairing: accepted but pin failed: {error:#}"));
                        set_status(&weak, format!("Pairing failed: {error}"))
                    }
                }
            }
            Ok(WireMessage::Reject { reason }) => {
                ui_log(&format!("pairing: declined by {peer_name}: {reason}"));
                set_status(&weak, format!("{peer_name} declined pairing: {reason}"))
            }
            Ok(other) => {
                ui_log(&format!("pairing: unexpected completion: {other:?}"));
                channel.connection.close(0u32.into(), b"pairing done");
                set_status(&weak, format!("Unexpected pairing answer: {other:?}"))
            }
            Err(error) => {
                ui_log(&format!("pairing: confirm failed: {error:#}"));
                channel.connection.close(0u32.into(), b"pairing done");
                set_status(&weak, format!("{peer_name} did not answer: {error:#}"))
            }
        }
    });
}

/// Status sentence for the compare-code screen. It must never imply the
/// station is showing a popup "for us" when we know it isn't: a typed code
/// that the station rejected (wrong/stale digits) falls back to comparison,
/// and the user must hear that the typed code failed — not wait for an
/// approval that will never come.
fn pair_status_text(peer_name: &str, code: &str, typed_code_sent: bool) -> String {
    if typed_code_sent {
        format!(
            "The typed code was not accepted on {peer_name} (wrong or expired digits) | compare instead: does {peer_name} show the code {code}? Approve it there too, then confirm here."
        )
    } else {
        format!("Does {peer_name} show the code {code}? Approve it there too, then confirm here.")
    }
}

fn is_controller_peer_pinned(data_dir: &std::path::Path, fingerprint: &str) -> bool {
    kvm_protocol::pairing::PeerBook::load_or_create(data_dir)
        .map(|book| book.is_pinned(fingerprint))
        .unwrap_or(false)
}

/// Remove the locally pinned peer(s) for an address — full or host-part
/// match, so `192.168.1.7` and `192.168.1.7:42110` find each other — forcing
/// the next Connect to run the full code ceremony again. Returns true when
/// anything was removed.
fn unpin_peer_by_address(data_dir: &std::path::Path, address: &str) -> bool {
    let mut removed = false;
    if let Ok(mut book) = kvm_protocol::pairing::PeerBook::load_or_create(data_dir) {
        let host = address.split(':').next().unwrap_or(address);
        let fingerprints: Vec<String> = book
            .peers
            .iter()
            .filter(|peer| {
                peer.address.as_deref().is_some_and(|stored| {
                    stored == address || stored.split(':').next() == Some(host)
                })
            })
            .map(|peer| peer.fingerprint_hex.clone())
            .collect();
        for fingerprint in fingerprints {
            match book.unpin(&fingerprint) {
                Ok(true) => {
                    ui_log(&format!("session: removed stale local pin for {address}"));
                    removed = true;
                }
                Ok(false) => {}
                Err(error) => {
                    ui_log(&format!("session: cannot remove stale pin: {error}"));
                }
            }
        }
    }
    removed
}

/// Record the approved peer in the controller (user) book. Mirrors the
/// daemon-side pin: name, lowercase fingerprint, and canonical address so
/// later sessions take the TLS-pinned fast path.
fn pin_controller_peer(data_dir: &std::path::Path, pending: &PendingPair) -> Result<()> {
    let mut book = kvm_protocol::pairing::PeerBook::load_or_create(data_dir)
        .with_context(|| format!("open peer book in {}", data_dir.display()))?;
    let name = if pending.peer_node_name.trim().is_empty() {
        pending.address.clone()
    } else {
        pending.peer_node_name.clone()
    };
    book.pin_with_address(
        name,
        pending.peer_fingerprint.clone(),
        Some(pending.address.clone()),
    )
    .with_context(|| format!("pin peer {}", pending.peer_fingerprint))?;
    Ok(())
}

/// Pin a peer into the USER book (the supervised edge child resolves peers
/// from here). Upsert: re-pinning refreshes name/address, never duplicates.
fn ensure_user_pin(fingerprint: &str, name: &str, address: Option<&str>) {
    match kvm_protocol::pairing::PeerBook::load_or_create(&data_dir()) {
        Ok(mut book) => {
            let label = if name.trim().is_empty() {
                address.unwrap_or(fingerprint)
            } else {
                name
            };
            if let Err(error) =
                book.pin_with_address(label, fingerprint.to_owned(), address.map(str::to_owned))
            {
                ui_log(&format!("arrange: user pin failed: {error:#}"));
            }
        }
        Err(error) => ui_log(&format!("arrange: cannot open user peer book: {error:#}")),
    }
}

/// Adopt the live linked peer into the saved arrangement: heal a screen
/// whose name matches but whose fingerprint differs, replace a stale
/// two-machine peer slot in place, or append a missing linked screen to a
/// larger mesh on the fingerprint-reciprocal side. Ghost pins (an older
/// identity of the same machine, kept by re-pairing) misroute every
/// handoff, so the arrangement must follow the identity that actually
/// verifies — never the other way round. Existing screen ids, positions
/// and geometry are preserved.
fn adopt_layout_fingerprint(peer_name: &str, fingerprint_hex: &str) {
    let config = match control_request(ControlRequest::GetConfig) {
        Ok(ControlResponse::Config(config)) => config,
        _ => return,
    };
    let my_fingerprint = match control_request(ControlRequest::Status) {
        Ok(ControlResponse::Status(status)) => status.fingerprint_hex,
        _ => return,
    };
    let side = reciprocal_peer_side(&my_fingerprint, fingerprint_hex);
    let mut layout = config.layout.clone();
    let before = layout.screens.len();
    let had_fingerprint = layout.screens.iter().any(|screen| {
        screen
            .peer_fingerprint
            .as_deref()
            .is_some_and(|fp| fp.eq_ignore_ascii_case(fingerprint_hex))
    });
    match layout.adopt_linked_peer(peer_name, fingerprint_hex, side) {
        Ok(true) => {
            let added = layout.screens.len() > before;
            match write_arrangement(layout) {
                Ok(_) => {
                    if added {
                        ui_log(&format!(
                            "arrange: adopted linked screen {peer_name} on the {}",
                            edge_name(side)
                        ));
                    } else if had_fingerprint {
                        ui_log(&format!(
                            "arrange: refreshed live name for {peer_name}; ghost pins healed"
                        ));
                    } else {
                        ui_log(&format!(
                            "arrange: adopted live fingerprint for {peer_name}; ghost pins healed"
                        ));
                    }
                }
                Err(error) => ui_log(&format!("arrange: fingerprint adopt failed: {error:#}")),
            }
        }
        Ok(false) => {}
        Err(error) => ui_log(&format!("arrange: linked screen adopt failed: {error:#}")),
    }
}

/// Adopt by dial address: resolve the live (name, fingerprint) from the
/// peer-book entry carrying this address, then adopt by name. Matches the
/// full address first, then the host part, so a DHCP move (same host, new
/// lease recorded under the fresh dial address) still heals the layout
/// instead of leaving a ghost pin that vetoes every handoff in both
/// directions after a reconnect.
fn adopt_link_fingerprint(data_dir: &std::path::Path, address: &str) {
    let Ok(book) = kvm_protocol::pairing::PeerBook::load_or_create(data_dir) else {
        return;
    };
    let host = address.split(':').next().unwrap_or(address);
    let peer = book
        .peers
        .iter()
        .find(|peer| peer.address.as_deref() == Some(address))
        .or_else(|| {
            book.peers.iter().find(|peer| {
                peer.address
                    .as_deref()
                    .is_some_and(|stored| stored.split(':').next() == Some(host))
            })
        });
    let Some(peer) = peer else {
        return;
    };
    // Heal the stored dial address to the fresh one so the next
    // Disconnect-notify and the next dial-back knock on the live IP.
    if peer.address.as_deref() != Some(address) {
        let (name, fingerprint) = (peer.name.clone(), peer.fingerprint_hex.clone());
        drop(book);
        if let Ok(mut book) = kvm_protocol::pairing::PeerBook::load_or_create(data_dir) {
            let _ =
                book.pin_with_address(name.clone(), fingerprint.clone(), Some(address.to_owned()));
        }
        adopt_layout_fingerprint(&name, &fingerprint);
        return;
    }
    adopt_layout_fingerprint(&peer.name.clone(), &peer.fingerprint_hex.clone());
}

/// Persist a verified peer address as the startup auto-connect target in both
/// the user config and the running daemon config when `auto_connect_enabled`
/// is on (the default).
fn remember_auto_connect_peer(data_dir: &std::path::Path, address: &str) {
    let trimmed = address.trim();
    if trimmed.is_empty() || trimmed.starts_with("0.0.0.0:") {
        return;
    }
    let user_path = data_dir.join("config.json");
    if let Ok(mut cfg) = kvm_core::Config::load(&user_path) {
        if cfg.auto_connect_enabled
            && cfg.mode != kvm_core::Mode::ClientOnly
            && cfg.auto_connect_address.as_deref() != Some(trimmed)
        {
            cfg.auto_connect_address = Some(trimmed.to_owned());
            let _ = cfg.save(&user_path);
        }
    }
    if let Ok(ControlResponse::Config(current)) = control_request(ControlRequest::GetConfig) {
        if current.auto_connect_enabled
            && current.mode != kvm_core::Mode::ClientOnly
            && current.auto_connect_address.as_deref() != Some(trimmed)
        {
            let _ = control_request(ControlRequest::SetConfig {
                device_name: None,
                mode: None,
                allow_lock_screen_control: None,
                allow_prelogin_auto_connect: None,
                listen_port: None,
                layout: None,
                auto_connect_address: Some(trimmed.to_owned()),
                clear_auto_connect: false,
                clipboard_enabled: None,
                clipboard_max_mb: None,
                edge_mode: None,
                transport: None,
                reverse_scroll: None,
                auto_discover: None,
                double_edge_style: None,
                auto_connect_enabled: None,
                manual_control_enabled: None,
                hotkey_switch_enabled: None,
            });
        }
    }
}

/// Fingerprint for a dial address from the user or daemon peer book
/// (Disconnect and fast-connect paths): matches exact address first, then host.
fn fingerprint_for_address(data_dir: &std::path::Path, address: &str) -> Option<String> {
    let host = address.split(':').next().unwrap_or(address);
    if let Ok(book) = kvm_protocol::pairing::PeerBook::load_or_create(data_dir) {
        if let Some(fp) = book
            .peers
            .iter()
            .find(|peer| peer.address.as_deref() == Some(address))
            .or_else(|| {
                book.peers.iter().find(|peer| {
                    peer.address
                        .as_deref()
                        .is_some_and(|stored| stored.split(':').next() == Some(host))
                })
            })
            .map(|peer| peer.fingerprint_hex.clone())
        {
            return Some(fp);
        }
    }
    if let Ok(ControlResponse::Peers(peers)) = control_request(ControlRequest::ListPeers) {
        if let Some(peer) = peers
            .iter()
            .find(|peer| peer.address.as_deref() == Some(address))
            .or_else(|| {
                peers.iter().find(|peer| {
                    peer.address
                        .as_deref()
                        .is_some_and(|stored| stored.split(':').next() == Some(host))
                })
            })
        {
            ensure_user_pin(&peer.fingerprint_hex, &peer.name, peer.address.as_deref());
            return Some(peer.fingerprint_hex.clone());
        }
    }
    None
}

/// A trusted peer's stored LAN address goes stale when DHCP hands it a new
/// IP, so an unresolvable dial falls back to a fresh discovery scan. Trust
/// is never granted here: the retry address must advertise the fingerprint
/// this address's pinned peer already has, and the caller's QUIC dial still
/// verifies that certificate before anything is trusted or saved.
fn healed_address_for(data_dir: &std::path::Path, stale_address: &str) -> Option<String> {
    let fingerprint = fingerprint_for_address(data_dir, stale_address)?;
    let found = runtime()
        .block_on(kvm_protocol::discovery::scan(
            std::time::Duration::from_secs(1),
        ))
        .unwrap_or_default();
    found
        .into_iter()
        .map(|(address, advertised)| (address.to_string(), advertised))
        .find(|(address, advertised)| {
            advertised
                .fingerprint_hex
                .eq_ignore_ascii_case(&fingerprint)
                && address != stale_address
        })
        .map(|(address, _)| address)
}

/// Remember a freshly discovered address for a pinned peer so the next
/// Connect dials it directly. Called only after the new address answered
/// with the pinned certificate, so this can never plant an unverified
/// address in either book.
fn persist_healed_address(
    data_dir: &std::path::Path,
    fingerprint: &str,
    name: &str,
    address: &str,
) {
    if let Ok(mut book) = kvm_protocol::pairing::PeerBook::load_or_create(data_dir) {
        match book.pin_with_address(
            name.to_owned(),
            fingerprint.to_owned(),
            Some(address.to_owned()),
        ) {
            Ok(()) => ui_log(&format!(
                "pairing: stored discovered address {address} for pinned peer {name}"
            )),
            Err(error) => ui_log(&format!(
                "pairing: storing discovered address {address} failed: {error}"
            )),
        }
    }
    pin_daemon_peer(fingerprint, name, Some(address));
}

/// Mirror ceremony trust into the DAEMON book so the reverse direction can
/// open sessions too (edge control drives both ways). Best effort and
/// logged: a mirror failure never fails the pairing itself.
fn pin_daemon_peer(fingerprint: &str, name: &str, address: Option<&str>) {
    match control_request(ControlRequest::PinPeer {
        fingerprint_hex: fingerprint.to_owned(),
        node_name: Some(name.to_owned()),
        address: address.map(str::to_owned),
    }) {
        Ok(ControlResponse::Pinned { .. }) => {
            ui_log("pairing: mirrored trust into daemon peer book")
        }
        Ok(ControlResponse::Error { message }) => {
            ui_log(&format!("pairing: daemon pin refused: {message}"))
        }
        Ok(other) => ui_log(&format!("pairing: daemon pin unexpected: {other:?}")),
        Err(error) => ui_log(&format!("pairing: daemon pin failed: {error:#}")),
    }
}

/// Persist a screen arrangement to BOTH configs the edge child and the
/// daemon read (user config for the supervised child, daemon config for
/// serving and display). Read-modify-write so arranging screens never
/// clobbers any other setting. Saved arrangements are permanent: nothing
/// here ever overwrites one except an explicit arrange action.
fn write_arrangement(layout: kvm_core::Layout) -> Result<kvm_core::Layout> {
    layout.validate().map_err(anyhow::Error::msg)?;
    let current = match control_request(ControlRequest::GetConfig) {
        Ok(ControlResponse::Config(config)) => config,
        Ok(other) => anyhow::bail!("cannot read settings: {other:?}"),
        Err(error) => anyhow::bail!("settings unreadable: {error:#}"),
    };
    match control_request(ControlRequest::SetConfig {
        device_name: Some(current.device_name.clone()),
        mode: Some(current.mode),
        allow_lock_screen_control: Some(current.allow_lock_screen_control),
        allow_prelogin_auto_connect: None,
        listen_port: None,
        layout: Some(layout.clone()),
        auto_connect_address: current.auto_connect_address.clone(),
        clear_auto_connect: current.auto_connect_address.is_none(),
        clipboard_enabled: Some(current.clipboard_enabled),
        clipboard_max_mb: None,
        edge_mode: None,
        transport: None,
        reverse_scroll: None,
        auto_discover: None,
        double_edge_style: None,
        auto_connect_enabled: None,
        manual_control_enabled: None,
        hotkey_switch_enabled: None,
    }) {
        Ok(ControlResponse::Applied { .. }) => {}
        Ok(ControlResponse::Error { message }) => anyhow::bail!("{message}"),
        Ok(other) => anyhow::bail!("unexpected daemon response: {other:?}"),
        Err(error) => anyhow::bail!("{error:#}"),
    }
    mirror_user_config(
        &current.device_name,
        current.mode,
        current.allow_lock_screen_control,
        current.clipboard_enabled,
        None,
        Some(layout.clone()),
        None,
        None,
        None,
        None,
        None,
        None,
    );
    ui_log("arrange: screen arrangement saved");
    Ok(layout)
}

/// Machine-1 default arrangement at pairing time: this machine left, the
/// new peer right (one exit edge). Writes ONLY when no arrangement exists
/// yet — a saved arrangement is never overwritten.
fn ensure_default_arrangement(peer_name: &str, peer_fingerprint: &str) {
    let current = match control_request(ControlRequest::GetConfig) {
        Ok(ControlResponse::Config(config)) => config,
        _ => return,
    };
    if !current.layout.screens.is_empty() {
        return;
    }
    let layout = kvm_core::Layout::pair_default(&current.device_name, peer_name, peer_fingerprint);
    match write_arrangement(layout) {
        Ok(_) => ui_log("arrange: default Machine-1 arrangement saved (peer on the right)"),
        Err(error) => ui_log(&format!("arrange: default arrangement failed: {error:#}")),
    }
}

/// Station-side mirror of the dialer's Machine-1 default: on the FIRST
/// inbound link, with no arrangement saved yet, put the peer on the LEFT
/// (the dialer put us on its right). Writes ONLY when no arrangement
/// exists yet — a saved arrangement (including Swap sides) is never
/// overwritten.
fn ensure_station_arrangement(peer_name: &str, fingerprint: &str) {
    let current = match control_request(ControlRequest::GetConfig) {
        Ok(ControlResponse::Config(config)) => config,
        _ => return,
    };
    if !current.layout.screens.is_empty() {
        return;
    }
    let fingerprint = fingerprint.to_ascii_lowercase();
    let mut layout = kvm_core::Layout::pair_default(&current.device_name, peer_name, &fingerprint);
    if layout
        .place_peer(&fingerprint, kvm_core::Edge::Left)
        .is_err()
    {
        return;
    }
    match write_arrangement(layout) {
        Ok(_) => {
            ensure_user_pin(&fingerprint, peer_name, None);
            pin_daemon_peer(&fingerprint, peer_name, None);
            ui_log("arrange: station default saved (peer on the left), both books linked");
        }
        Err(error) => ui_log(&format!("arrange: station default failed: {error:#}")),
    }
}

/// Throttle for the automatic arrangement/trust setup check (seconds).
static LAST_ARRANGE_CHECK_SECS: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

/// Automatic first-time setup (at most once a minute, never overwriting an
/// existing arrangement): when a peer is known (either book) but no screens
/// are arranged yet, write the single canonical default — self=1 at the
/// origin, first peer=2 placed on a side derived from BOTH fingerprints
/// (see reciprocal_peer_side) — and link both peer books so sessions open
/// in both directions.
///
/// The peer side must be reciprocal, never the same on both machines: the
/// old code raced the two peer books and dealt a mirrored layout to the
/// dialing machine, and a later era wrote "peer on the right" everywhere.
/// With both machines claiming the right, each layout only describes its
/// OWN edges, so Double+Mirror still closed the loop, but Single/Fixed
/// crossings ran on the wrong physical edge on one machine and felt
/// different from the other direction. Fingerprint order makes the two
/// sides converge without coordination. Numbers are local-only (handoffs
/// travel by device name), so both sides numbering themselves 1 is the
/// deterministic convention.
fn ensure_link_arrangement() {
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs();
    if LAST_ARRANGE_CHECK_SECS.swap(now, std::sync::atomic::Ordering::Relaxed) + 60 > now {
        return;
    }
    let config = match control_request(ControlRequest::GetConfig) {
        Ok(ControlResponse::Config(config)) => config,
        _ => return,
    };
    if !config.layout.screens.is_empty() {
        // A saved arrangement exists. The one shape older builds could
        // auto-write WRONGLY is healed here (never a custom layout).
        heal_legacy_arrangement(&config);
        return;
    }
    // First known peer wins: daemon book, else user book. Either proves a
    // pairing happened; the arrangement just never got written.
    let peer = match control_request(ControlRequest::ListPeers) {
        Ok(ControlResponse::Peers(peers)) => peers.into_iter().next(),
        _ => None,
    }
    .or_else(|| {
        kvm_protocol::pairing::PeerBook::load_or_create(&data_dir())
            .ok()
            .and_then(|book| book.peers.into_iter().next())
    });
    let Some(peer) = peer else {
        return;
    };
    let mut layout =
        kvm_core::Layout::pair_default(&config.device_name, &peer.name, &peer.fingerprint_hex);
    if let Ok(ControlResponse::Status(status)) = control_request(ControlRequest::Status) {
        let side = reciprocal_peer_side(&status.fingerprint_hex, &peer.fingerprint_hex);
        if side != kvm_core::Edge::Right {
            let _ = layout.place_peer(&peer.fingerprint_hex, side);
        }
    }
    match write_arrangement(layout) {
        Ok(_) => {
            ensure_user_pin(&peer.fingerprint_hex, &peer.name, peer.address.as_deref());
            pin_daemon_peer(&peer.fingerprint_hex, &peer.name, peer.address.as_deref());
            ui_log("arrange: default arrangement saved (peer on the right), both books linked");
        }
        Err(error) => ui_log(&format!("arrange: default arrangement failed: {error:#}")),
    }
}

/// Deterministic side for a peer: a pure function of BOTH fingerprints,
/// so whichever machine runs its auto-arrangement first, the two always
/// place each other on OPPOSITE sides — the only physically consistent
/// arrangement.
fn reciprocal_peer_side(my_fingerprint: &str, peer_fingerprint: &str) -> kvm_core::Edge {
    kvm_core::reciprocal_peer_side(my_fingerprint, peer_fingerprint)
}

/// The peer fingerprint when the saved layout is exactly the legacy
/// both-on-the-right auto pattern: two screens, self at the origin, one
/// linked peer at x = +1. Anything else (three screens, moved self, peer
/// placed by hand anywhere else) is user truth and returns None.
fn legacy_auto_peer(layout: &kvm_core::Layout) -> Option<&str> {
    if layout.screens.len() != 2 {
        return None;
    }
    let me = layout.self_screen()?;
    if me.x != 0 || me.y != 0 {
        return None;
    }
    let peer = layout
        .screens
        .iter()
        .find(|screen| screen.peer_fingerprint.is_some())?;
    if peer.x != 1 || peer.y != 0 {
        return None;
    }
    peer.peer_fingerprint.as_deref()
}

/// Heal the ONE contradictory arrangement older builds could auto-write:
/// both computers placing the peer on their right (x = +1). With both
/// saying right, one machine's facing edge leads to a peer that does not
/// face back, and that machine pays the wrong-side path on every
/// crossing. Only the exact legacy auto shape is touched — see
/// legacy_auto_peer — so any arrangement the user built stays
/// untouched. The healed side comes from fingerprint order, so both
/// machines converge to reciprocal sides without coordinating.
fn heal_legacy_arrangement(config: &kvm_core::Config) {
    let Some(fingerprint) = legacy_auto_peer(&config.layout).map(str::to_owned) else {
        return;
    };
    let my_fingerprint = match control_request(ControlRequest::Status) {
        Ok(ControlResponse::Status(status)) => status.fingerprint_hex,
        _ => return,
    };
    let side = reciprocal_peer_side(&my_fingerprint, &fingerprint);
    if side == kvm_core::Edge::Right {
        return;
    }
    let mut layout = config.layout.clone();
    if layout.place_peer(&fingerprint, side).is_err() {
        return;
    }
    match write_arrangement(layout) {
        Ok(_) => ui_log(
            "arrange: healed the legacy both-on-the-right arrangement | peer placed left by fingerprint order (sides now reciprocal)",
        ),
        Err(error) => ui_log(&format!("arrange: legacy arrangement heal failed: {error:#}")),
    }
}

/// One linked screen for the Devices arrangement section: the union of the
/// daemon book (both sides pin there after 0.2.0 ceremonies) and the user
/// book (initiator ceremonies pin there), with the arranged side from the
/// daemon layout when present.
struct LinkedPeer {
    name: String,
    fingerprint: String,
    address: Option<String>,
    side: Option<kvm_core::Edge>,
}

fn linked_peers_and_edge() -> (Vec<LinkedPeer>, EdgeMode) {
    let mut ordered: Vec<(String, String, Option<String>)> = Vec::new();
    let mut seen = std::collections::HashSet::new();
    if let Ok(ControlResponse::Peers(peers)) = control_request(ControlRequest::ListPeers) {
        for peer in peers {
            if seen.insert(peer.fingerprint_hex.clone()) {
                ordered.push((peer.name, peer.fingerprint_hex, peer.address));
            }
        }
    }
    if let Ok(book) = kvm_protocol::pairing::PeerBook::load_or_create(&data_dir()) {
        for peer in &book.peers {
            if seen.insert(peer.fingerprint_hex.clone()) {
                ordered.push((
                    peer.name.clone(),
                    peer.fingerprint_hex.clone(),
                    peer.address.clone(),
                ));
            }
        }
    }
    let (layout, edge_mode) = match control_request(ControlRequest::GetConfig) {
        Ok(ControlResponse::Config(config)) => (config.layout, config.edge_mode),
        _ => (kvm_core::Layout::default(), EdgeMode::Double),
    };
    let peers = ordered
        .into_iter()
        .map(|(name, fingerprint, address)| {
            let side = layout.side_of_peer(&fingerprint);
            LinkedPeer {
                name,
                fingerprint,
                address,
                side,
            }
        })
        .collect();
    (peers, edge_mode)
}

fn linked_peers() -> Vec<LinkedPeer> {
    linked_peers_and_edge().0
}

fn side_name(side: kvm_core::Edge) -> &'static str {
    match side {
        kvm_core::Edge::Left => "LEFT",
        kvm_core::Edge::Right => "RIGHT",
        kvm_core::Edge::Top => "TOP",
        kvm_core::Edge::Bottom => "BOTTOM",
    }
}

/// Refresh the Devices arrangement display from live state. Runs on the
/// poll worker; all blocking calls are fine there.
fn refresh_arrangement(weak: &slint::Weak<AppWindow>, edge_active: bool) {
    let (peers, edge_mode) = linked_peers_and_edge();
    let (peer_name, text, peer_on_right) = match peers.first() {
        None => (
            String::new(),
            "No linked screens yet | pair a computer first, then place its screen here.".to_owned(),
            true,
        ),
        Some(peer) => {
            let label = if peer.name.trim().is_empty() {
                peer.fingerprint.chars().take(8).collect()
            } else {
                peer.name.clone()
            };
            match peer.side {
                Some(side) => (
                    label.clone(),
                    if edge_mode == EdgeMode::Double {
                        format!(
                            "{label} is on your {} | double edge is on: push past the left or right edge to drive it. Push back past the edge to return.",
                            side_name(side),
                        )
                    } else {
                        format!(
                            "{label} is on your {} | push past the {} edge to drive it. Push back past the edge to return.",
                            side_name(side),
                            edge_name(side)
                        )
                    },
                    !matches!(side, kvm_core::Edge::Left),
                ),
                None => (
                    label.clone(),
                    format!(
                        "{label} is linked but has no screen yet | press Put on left or Put on right to place it."
                    ),
                    true,
                ),
            }
        }
    };
    set_arrangement(weak, peer_name, text, peer_on_right, edge_active);
}

fn set_arrangement(
    weak: &slint::Weak<AppWindow>,
    peer_name: String,
    text: String,
    peer_on_right: bool,
    edge_active: bool,
) {
    let _ = slint::invoke_from_event_loop({
        let weak = weak.clone();
        move || {
            if let Some(ui) = weak.upgrade() {
                ui.set_linked_peer_name(SharedString::from(peer_name));
                ui.set_arrangement_text(SharedString::from(text));
                ui.set_peer_on_right(peer_on_right);
                ui.set_edge_active(edge_active);
            }
        }
    });
}

/// Push this computer's role and the linked computer's role into the
/// arrangement mesh so the crossing arrows match what both machines allow.
fn set_arrangement_modes(weak: &slint::Weak<AppWindow>, our_mode: Mode, peer_mode: Mode) {
    let our_index = match our_mode {
        Mode::ServerClient => 1,
        Mode::ClientOnly => 2,
        _ => 0,
    };
    let peer_index = match peer_mode {
        Mode::ServerClient => 1,
        Mode::ClientOnly => 2,
        _ => 0,
    };
    let _ = slint::invoke_from_event_loop({
        let weak = weak.clone();
        move || {
            if let Some(ui) = weak.upgrade() {
                ui.set_our_mode(our_index);
                ui.set_peer_mode(peer_index);
            }
        }
    });
}

/// Resolve a peer's display name and address from either book.
fn resolve_peer(fingerprint: &str) -> Option<(String, Option<String>)> {
    for peer in linked_peers() {
        if peer.fingerprint == fingerprint {
            return Some((peer.name, peer.address));
        }
    }
    None
}

/// Place one linked peer on the given side of this machine (the arrangement
/// UI): pins both books (edge child reads the user book, the daemon serves
/// the daemon book) and persists the layout to both configs. Saved
/// arrangements survive restarts; this overwrites only the peer position.
fn arrange_place_peer(weak: &slint::Weak<AppWindow>, fingerprint: &str, side: kvm_core::Edge) {
    let Some((name, address)) = resolve_peer(fingerprint) else {
        set_status(weak, "Linked computer not found | pair it first.".into());
        return;
    };
    let current = match control_request(ControlRequest::GetConfig) {
        Ok(ControlResponse::Config(config)) => config,
        Ok(other) => {
            set_status(weak, format!("Cannot read settings: {other:?}"));
            return;
        }
        Err(error) => {
            set_status(weak, format!("Settings unreadable: {error:#}"));
            return;
        }
    };
    let mut layout = if current.layout.screens.is_empty() {
        kvm_core::Layout::pair_default(&current.device_name, &name, fingerprint)
    } else {
        current.layout.clone()
    };
    // The layout may predate the peer screen (paired before arrangement
    // existed): add it before placing.
    if !layout
        .screens
        .iter()
        .any(|screen| screen.peer_fingerprint.as_deref() == Some(fingerprint))
    {
        let id = layout.next_screen_id();
        layout.screens.push(kvm_core::Screen {
            id,
            name: name.clone(),
            x: 0,
            y: 0,
            width: 1920,
            height: 1080,
            peer_fingerprint: Some(fingerprint.to_ascii_lowercase()),
        });
    }
    // Repair imports that never named a local screen: prefer a non-peer
    // screen, else the first screen, so placement always has a "me".
    let self_missing = layout
        .self_screen
        .is_none_or(|id| layout.screen(id).is_none());
    if self_missing {
        layout.self_screen = layout
            .screens
            .iter()
            .find(|screen| screen.peer_fingerprint.is_none())
            .or_else(|| layout.screens.first())
            .map(|screen| screen.id);
    }
    if let Err(error) = layout.place_peer(fingerprint, side) {
        set_status(weak, format!("Cannot place the screen there: {error}"));
        return;
    }
    match write_arrangement(layout) {
        Ok(_) => {
            ensure_user_pin(fingerprint, &name, address.as_deref());
            pin_daemon_peer(fingerprint, &name, address.as_deref());
            ui_log(&format!(
                "arrange: {name} placed on the {}",
                edge_name(side)
            ));
            refresh_arrangement(weak, false);
            set_status(
                weak,
                format!(
                    "{} is on your {} | start edge control and push past the {} edge.",
                    name,
                    side_name(side),
                    edge_name(side)
                ),
            );
        }
        Err(error) => set_status(weak, format!("Arrangement failed: {error:#}")),
    }
}

/// Place the first linked peer on an explicitly chosen side (the
/// arrangement buttons). Explicit choice replaced the old toggle: a
/// mirrored arrangement makes pushes toward the other computer die
/// silently on the wrong outer edge, and a toggle invites guessing.
/// With no placed side yet, this places the peer on the requested side.
fn arrange_place_first_peer(weak: &slint::Weak<AppWindow>, side: kvm_core::Edge) {
    let peers = linked_peers();
    let Some(peer) = peers.first() else {
        set_status(weak, "No linked computer to place | pair one first.".into());
        return;
    };
    arrange_place_peer(weak, &peer.fingerprint.clone(), side);
}

/// Start the supervised `connect` session.
///
/// Identity contract (this was the connection bug): the pairing ceremony
/// and the peer book live in THIS UI's user data directory, so the child
/// is pinned to the same directory via THEKVM_DATA_DIR. Inheriting the
/// environment is NOT enough — the daemon defaults to the privileged
/// system directory, which would make the child dial with a different
/// identity than the ceremony approved (and read an empty system peer
/// book), leaving the other side waiting for an approval that never
/// matches, stuck on "Connecting…" forever.
///
/// Honesty contract: spawning the child is NOT connecting. The status stays
/// at "Connecting…" until the child reports THEKVM_STATUS established on
/// its stderr; only then does the UI say "Connected". A child that exits
/// before that is reported as a failed connection, never a live one.
fn spawn_session(
    weak: &slint::Weak<AppWindow>,
    session: &Arc<Mutex<Option<Session>>>,
    pending: &Arc<Mutex<Option<PendingPair>>>,
    data_dir: &std::path::Path,
    address: String,
) {
    // Every user Connect mints a FRESH epoch: a previous Disconnect banned
    // the old one, so reusing it would be rejected as a stale redial.
    let link_id = mint_link_id();
    ui_log(&format!("link: minted fresh link epoch {link_id}"));
    launch_child(
        weak,
        session,
        pending,
        data_dir,
        address.clone(),
        address,
        false,
        Some(link_id),
    );
}

/// Link-following dial-back predicate: arm the station half of a live
/// inbound link exactly when this computer may drive (anything but
/// receiver-only) and no pairing ceremony is open. The caller additionally
/// requires a live inbound session and no running child. Pure so the
/// determinism is unit-tested, not hoped for.
fn should_dial_back(mode: kvm_core::Mode, ceremony_open: bool) -> bool {
    mode != kvm_core::Mode::ClientOnly && !ceremony_open
}

/// Concurrent-dial tie-break for re-epoch adoption: both stations dialed
/// at once, so our supervised child is still alive on our epoch while an
/// inbound session already carries the peer's fresh one. The LOWER epoch
/// wins on BOTH sides (both polls compare the same pair), so exactly one
/// side keeps its child and the other adopts — the link converges on one
/// epoch instead of both sides killing each other's session forever.
/// Pure so the determinism is unit-tested, not hoped for.
fn keep_live_epoch(live_epoch: u64, inbound_epoch: u64) -> bool {
    live_epoch < inbound_epoch
}

/// Seconds after a session ends during which its memory still arms the
/// dial-back (see follow_link): covers late UI starts and slow polls
/// without ever resurrecting ancient links (banned epochs are already
/// daemon-filtered out).
const RECENT_FALLBACK_MAX_SECS: u64 = 300;

/// Link-following (MWB arming), run on every healthy poll tick: this UI
/// runs a child ONLY inside a live link — never at boot, never unprompted.
/// Outbound links (user pressed Connect) are owned by the session flow and
/// the reaper; this owns the station side:
/// - an inbound link appears and nothing runs: adopt its live fingerprint,
///   announce it, and dial our half back with the SAME link epoch over the
///   verified trust (no button, no code) so edge works both ways at once;
/// - the dial-back child then STAYS running even when no episode is open
///   (the peer sitting idle is not a dead link): its own capture is what
///   lets this computer drive back, and its redial is what auto-restores
///   the link after an outage. It ends on user Disconnect, on a banned
///   epoch (the peer disconnected on purpose), or when its process dies
///   (the reaper reports that).
///
/// Display is touched on transitions only, so the relay owns the status
/// line the rest of the time. Dial-back attempts are throttled (30s) so a
/// peer that accepts but never answers our dial cannot fork-bomb us.
#[allow(clippy::too_many_arguments, clippy::type_complexity)]
fn follow_link(
    weak: &slint::Weak<AppWindow>,
    status: &kvm_protocol::control::DaemonStatus,
    session: &Arc<Mutex<Option<Session>>>,
    pending: &Arc<Mutex<Option<PendingPair>>>,
    data_dir: &std::path::Path,
    last_inbound: &Arc<Mutex<Option<(String, Option<u64>)>>>,
    last_attempt: &Arc<Mutex<Option<std::time::Instant>>>,
    last_link_seen: &Arc<Mutex<Option<std::time::Instant>>>,
    last_epoch_hold: &Arc<Mutex<Option<(String, Option<u64>)>>>,
) {
    let outbound_running = session.lock().ok().is_some_and(|slot| slot.is_some());
    let ceremony_open = pending.lock().ok().is_some_and(|slot| slot.is_some());
    // Live inbound wins; otherwise the freshest recently seen inbound
    // (session since ended — late UI start, slow poll, missed verify
    // blip) arms the dial-back identically. Banned epochs never arrive
    // here (daemon-filtered), so a deliberate Disconnect stays dead.
    // Android controllers are inbound-only: they never listen, so they
    // must never be arranged into the grid, adopted as the dial-back
    // target, or stamped as the linked peer address. Desktop-kind
    // sessions drive every action below; an Android session only keeps
    // the link-seen stamp (and the roster's Android-live row) fresh.
    let android_live = status
        .sessions
        .iter()
        .any(|link| link.kind == kvm_core::ClientKind::Android);
    let inbound = status
        .sessions
        .iter()
        .find(|link| link.kind != kvm_core::ClientKind::Android)
        .cloned()
        .or_else(|| {
            status
                .recent_inbound
                .iter()
                .find(|recent| {
                    recent.kind != kvm_core::ClientKind::Android
                        && recent.last_seen_secs_ago <= RECENT_FALLBACK_MAX_SECS
                })
                .map(|recent| kvm_protocol::control::ActiveSession {
                    fingerprint_hex: recent.fingerprint_hex.clone(),
                    node_name: recent.node_name.clone(),
                    address: recent.address.clone(),
                    link_id: recent.link_id,
                    kind: recent.kind,
                    input_events: 0,
                    driving: false,
                    // The session is over, so there is no fresh input to
                    // vouch for a sticky `driving`; `None` makes the
                    // arbiter treat it as idle.
                    last_input_age_ms: None,
                })
        });
    let inbound_id = inbound
        .as_ref()
        .map(|link| (link.fingerprint_hex.clone(), link.link_id));
    let previous = last_inbound.lock().ok().and_then(|mut slot| {
        let prev = slot.clone();
        *slot = inbound_id.clone();
        prev
    });
    // The link is alive while the peer holds a session OR our child runs:
    // stamp it, so the display grace latch below can tell a breathing
    // link from a dead one.
    if inbound.is_some() || outbound_running || android_live {
        if let Ok(mut seen) = last_link_seen.lock() {
            *seen = Some(std::time::Instant::now());
        }
    }
    // Idle reset: with no link in either direction the next inbound is a
    // fresh link, never a retry — clear the dial-back throttle now so a
    // quick Disconnect -> Connect re-arms both directions immediately
    // instead of stalling the reverse half for up to 30s (one side showed
    // Connected while the other stayed dark and neither direction crossed).
    if inbound.is_none() && !outbound_running {
        if let Ok(mut slot) = last_attempt.lock() {
            *slot = None;
        }
    }
    if !outbound_running {
        match (&previous, &inbound) {
            (old, Some(link))
                if old.as_ref() != Some(&(link.fingerprint_hex.clone(), link.link_id)) =>
            {
                ensure_station_arrangement(&link.node_name, &link.fingerprint_hex);
                adopt_layout_fingerprint(&link.node_name, &link.fingerprint_hex);
                set_session(weak, Some(link.address.clone()));
                // One-way honesty: a Be-controlled-only station never dials
                // back, so the status must say one-way HERE (not just in
                // ui.log) or the user pushes an edge that can never drive.
                if status.mode == kvm_core::Mode::ClientOnly {
                    set_status(
                        weak,
                        format!(
                            "{} is linked one-way (this computer is Be-controlled-only and cannot drive back). Set Both ways to cross either direction; Disconnect ends the link.",
                            link.node_name
                        ),
                    );
                } else {
                    set_status(
                        weak,
                        format!(
                            "{} is linked | push past the arranged edge to take control. Both computers stay usable; Disconnect ends the link.",
                            link.node_name
                        ),
                    );
                }
                // Reverse-path honesty: if this computer will NOT dial its
                // half back, say why ONCE per new link instead of silently
                // staying one-way (the top user trap: this side set to
                // "Client" can never drive back).
                if status.mode == kvm_core::Mode::ClientOnly {
                    ui_log(&format!(
                        "link: {} is one-way while this computer is Client; set Both ways to drive back",
                        link.node_name
                    ));
                } else if ceremony_open {
                    ui_log(&format!(
                        "link: reverse dial-back to {} waits for the open pairing window",
                        link.node_name
                    ));
                }
            }
            // Grace latch: a live link breathes (verify ends, episodes go
            // idle, the dial-back respawns) — blank the display only after
            // 45s of true silence, never on a gap between sessions.
            (Some(_), None) if !child_running(session) => {
                let stale = last_link_seen.lock().ok().is_none_or(|seen| {
                    seen.is_none_or(|when| when.elapsed() > std::time::Duration::from_secs(45))
                });
                if stale {
                    set_session(weak, None);
                    set_status(weak, "Not connected".into());
                }
            }
            _ => {}
        }
    }
    // Peer re-epoch adoption: our supervised child still speaks the epoch
    // the peer just banned, while the peer's fresh dial is already inbound
    // with the new one. Kill the zombie and redial on the peer's epoch —
    // symmetric bans, no manual step. Bypasses the dial-back throttle:
    // this is the peer's action, not a retry loop. Honors mode (a
    // Be-controlled-only station never dials) and never hijacks an open
    // pairing ceremony via the shared should_dial_back gate.
    if should_dial_back(status.mode, ceremony_open) {
        if let Some(link) = inbound.as_ref() {
            if let Some(new_id) = link.link_id {
                // Our supervised child's liveness and epoch: a child that
                // already exited (ban rejection, failed dial) must never
                // block adoption of the peer's live epoch.
                let current = session.lock().ok().and_then(|mut slot| {
                    slot.as_mut().map(|child_session| {
                        let alive = matches!(child_session.child.try_wait(), Ok(None));
                        (child_session.link_id, alive)
                    })
                });
                // Adopt unless our child is alive on a LOWER epoch than the
                // inbound one (see keep_live_epoch): the lower epoch wins
                // on both sides, so a double-Connect converges on the
                // original link instead of churning epochs forever. A dead,
                // missing, or epoch-less child always takes the adopt path
                // below (which no-ops when there is nothing stale).
                let ours_lower = match current {
                    Some((Some(old), true)) if old == new_id => None,
                    Some((Some(old), true)) if keep_live_epoch(old, new_id) => Some(old),
                    _ => None,
                };
                // Same epoch both sides: nothing stale, nothing to do.
                let same = matches!(current, Some((Some(old), _)) if old == new_id);
                // Steady state (our live child already holds the winning
                // epoch, or holds the only epoch): log once per link, never
                // every poll second.
                let holding = same || ours_lower.is_some();
                let hold_key: Option<(String, Option<u64>)> = holding.then(|| {
                    (
                        link.fingerprint_hex.clone(),
                        current.and_then(|(id, _)| id).or(Some(new_id)),
                    )
                });
                let already_logged = match last_epoch_hold.lock().ok().and_then(|slot| slot.clone())
                {
                    Some((fp, id)) => hold_key
                        .as_ref()
                        .is_some_and(|(fingerprint, epoch)| *fingerprint == fp && *epoch == id),
                    None => false,
                };
                if hold_key.is_some() {
                    if !already_logged {
                        if let Ok(mut slot) = last_epoch_hold.lock() {
                            *slot = hold_key;
                        }
                        if let Some(old) = ours_lower {
                            ui_log(&format!(
                                "link: keeping live epoch {old} over inbound {new_id} (double-Connect tie-break); peer adopts ours"
                            ));
                        }
                    }
                } else {
                    if let Ok(mut slot) = last_epoch_hold.lock() {
                        *slot = None;
                    }
                    let stale = match current {
                        Some((Some(old), _)) if old != new_id => Some(Some(old)),
                        Some((None, _)) => Some(None),
                        _ => None,
                    };
                    if let Some(old) = stale {
                        if let Some(old_id) = old {
                            ui_log(&format!(
                                "link: peer re-epoch {old_id} -> {new_id}; adopting the fresh epoch"
                            ));
                            end_link(old_id);
                        } else {
                            ui_log(&format!(
                                "link: adopting peer epoch {new_id} for an epoch-less child"
                            ));
                        }
                        stop_session(weak, session, "Peer started a fresh link");
                        set_status(
                            weak,
                            "Peer started a fresh link | redialling automatically…".into(),
                        );
                        spawn_dial_back(
                            weak,
                            session,
                            pending,
                            data_dir,
                            link.address.clone(),
                            Some(new_id),
                        );
                        if let Ok(mut slot) = last_attempt.lock() {
                            *slot = Some(std::time::Instant::now());
                        }
                    }
                }
            }
        }
    }
    if inbound.is_some() && !outbound_running && should_dial_back(status.mode, ceremony_open) {
        // Fresh links (new fingerprint, or same peer with a fresh epoch
        // after their Disconnect -> Connect) bypass the 30s retry throttle:
        // the throttle only paces retries of the SAME link, never the first
        // dial of a new one. Without this, a quick reconnect left the
        // dialer Connected while the station waited out the old throttle
        // with no reverse half — and neither direction crossed.
        let is_fresh_link = match (&previous, &inbound) {
            (None, Some(_)) => true,
            (Some((old_fp, old_id)), Some(link)) => {
                old_fp != &link.fingerprint_hex || *old_id != link.link_id
            }
            _ => false,
        };
        let mut attempt = is_fresh_link;
        if let Ok(mut slot) = last_attempt.lock() {
            if is_fresh_link {
                *slot = Some(std::time::Instant::now());
                attempt = true;
            } else {
                let due = slot
                    .map(|last| last.elapsed() >= std::time::Duration::from_secs(30))
                    .unwrap_or(true);
                if due {
                    *slot = Some(std::time::Instant::now());
                    attempt = true;
                }
            }
        }
        if attempt {
            if let Some(link) = inbound {
                // A live pre-login child already owns the link. Dial back
                // on ITS epoch (when it is this peer) so the daemon lease
                // is replaced in place; the daemon can then stop the
                // child without tearing the link down. Without this the
                // app's own epoch opens a second link and the child's
                // teardown is delayed to the fallback. A missing
                // fingerprint means the child's lease has not registered
                // yet; trust the inbound peer.
                let dial_epoch = status
                    .prelogin_link_id
                    .filter(|_| match status.prelogin_peer_fingerprint.as_deref() {
                        Some(fp) => fp == link.fingerprint_hex,
                        None => true,
                    })
                    .or(link.link_id);
                if autoconnect_banned(&link.address) {
                    ui_log(&format!(
                        "link: not dialling back {} at {} | this app run banned auto-connect for this peer (relaunch to re-arm)",
                        link.node_name, link.address
                    ));
                } else if dialback_suppressed(&link.address) {
                    ui_log(&format!(
                        "link: not dialling back {} at {} | this computer just disconnected (waiting for a fresh Connect)",
                        link.node_name, link.address
                    ));
                } else {
                    ui_log(&format!(
                        "link: dialling back {} at {} for two-way edge{}",
                        link.node_name,
                        link.address,
                        if status.prelogin_link_id.is_some()
                            && dial_epoch == status.prelogin_link_id
                        {
                            " (pre-login epoch)"
                        } else {
                            ""
                        }
                    ));
                    spawn_dial_back(weak, session, pending, data_dir, link.address, dial_epoch);
                }
            }
        }
    }
}

/// True while any supervised child (outbound or dial-back) is alive.
/// Probes the process instead of trusting slot occupancy: a dead child
/// whose slot has not been reaped yet used to block follow_link
/// transitions and dial-backs (the zombie-slot asymmetry). The slot is
/// deliberately left in place on death — the poll reaper still owns
/// exit reporting and cleanup.
fn child_running(session: &Arc<Mutex<Option<Session>>>) -> bool {
    let Ok(mut slot) = session.lock() else {
        return false;
    };
    match slot.as_mut() {
        Some(current) => matches!(current.child.try_wait(), Ok(None)),
        None => false,
    }
}

/// Start the supervised station dial-back: the daemon accepted an inbound
/// link we never dialed, so arm our half automatically over the verified
/// trust — no button, no code — with the SAME link epoch, so either side's
/// Disconnect bans us both instead of resurrecting a zombie. A user
/// Connect supersedes it.
fn spawn_dial_back(
    weak: &slint::Weak<AppWindow>,
    session: &Arc<Mutex<Option<Session>>>,
    pending: &Arc<Mutex<Option<PendingPair>>>,
    data_dir: &std::path::Path,
    address: String,
    link_id: Option<u64>,
) {
    launch_child(
        weak,
        session,
        pending,
        data_dir,
        address.clone(),
        address,
        true,
        link_id,
    );
}

/// Shared supervised-child launcher: every child dials one link address,
/// then routes topologically (shared cursor both directions, nothing
/// freezes). The child reports THEKVM_STATUS progress on stderr; the relay
/// turns it into truthful status. Exactly one supervised child runs at a
/// time: starting one stops the other with a log line, so retries can never
/// stack.
// Eight parameters, deliberately: they mirror the two call sites
// (user Connect and automatic dial-back) exactly, so neither has to
// invent placeholder values to satisfy the other. Grouping them behind a
// struct would only move the same data one level down.
static LAUNCH_CHILD_LOCK: std::sync::OnceLock<std::sync::Mutex<()>> = std::sync::OnceLock::new();

#[allow(clippy::too_many_arguments)]
fn launch_child(
    weak: &slint::Weak<AppWindow>,
    session: &Arc<Mutex<Option<Session>>>,
    pending: &Arc<Mutex<Option<PendingPair>>>,
    data_dir: &std::path::Path,
    connect_address: String,
    label: String,
    dialback: bool,
    link_id: Option<u64>,
) {
    let _launch_guard = LAUNCH_CHILD_LOCK
        .get_or_init(|| std::sync::Mutex::new(()))
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    if session
        .lock()
        .ok()
        .is_some_and(|slot| slot.as_ref().is_some())
    {
        ui_log(&format!(
            "session: stopping the running link before starting {label}"
        ));
        stop_session(weak, session, "Previous session stopped");
    }
    let binary = match daemon_binary() {
        Ok(binary) => binary,
        Err(error) => {
            set_status(weak, format!("Cannot start connection: {error}"));
            return;
        }
    };
    let mut command = std::process::Command::new(&binary);
    command.arg("connect");
    command.arg(&connect_address);
    // The shared administrative epoch (fresh per user Connect, learned per
    // dial-back): the child offers it in every Hello, and a rejection
    // naming a banned epoch ends the child instead of retrying.
    if let Some(link_id) = link_id {
        command.arg("--link-id");
        command.arg(link_id.to_string());
    }
    // One face per machine: hand the daemon-owned identity to the child on
    // stdin so it presents the SAME fingerprint as the service. Without
    // this the child loads the interactive user's files — a second face
    // for the same machine that flaps the link (ghost adopt churn,
    // sibling-address redials, input-permit races). An older daemon that
    // does not know ExportIdentity falls back to the local files.
    let inherited_identity: Option<(String, String)> =
        match control_request(ControlRequest::ExportIdentity) {
            Ok(ControlResponse::Identity {
                cert_der_hex,
                key_der_hex,
            }) if !cert_der_hex.trim().is_empty() && !key_der_hex.trim().is_empty() => {
                ui_log("session: child inherits the daemon identity (one face per machine)");
                Some((cert_der_hex, key_der_hex))
            }
            Ok(other) => {
                ui_log(&format!(
                    "session: daemon identity unavailable ({other:?}); child uses local files"
                ));
                None
            }
            Err(error) => {
                ui_log(&format!(
                    "session: daemon identity unavailable ({error:#}); child uses local files"
                ));
                None
            }
        };
    if inherited_identity.is_some() {
        command.arg("--identity-stdin");
    }
    command.env("THEKVM_DATA_DIR", data_dir);
    // Where the supervised child publishes session-measured screen
    // geometry for the (possibly headless) daemon to advertise.
    // Unix-only: the Windows daemon measures its own screen directly.
    #[cfg(unix)]
    command.env("THEKVM_DAEMON_DIR", control_data_dir());
    command.stdin(if inherited_identity.is_some() {
        std::process::Stdio::piped()
    } else {
        std::process::Stdio::null()
    });
    command.stdout(std::process::Stdio::null());
    // Piped (not nulled): the child reports dialing/established/waiting
    // progress here and the relay below turns it into truthful status.
    command.stderr(std::process::Stdio::piped());
    #[cfg(target_os = "windows")]
    {
        use std::os::windows::process::CommandExt;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        command.creation_flags(CREATE_NO_WINDOW);
    }
    // Parent-death guard: this child must die with the app even when the
    // app is killed without running any cleanup (Task Manager).
    child_guard::configure(&mut command);
    match command.spawn() {
        Ok(mut child) => {
            if let Some(error) = child_guard::adopt(&child) {
                ui_log(&format!(
                    "session: parent-death guard failed ({error}); child teardown relies on the daemon lease"
                ));
            }
            let stderr = child.stderr.take();
            // Deliver the inherited identity, then close the pipe: the child
            // reads two hex lines and proceeds. A failed handoff is logged,
            // and the child fails loudly on its own (never silently weird).
            if let (Some((cert_hex, key_hex)), Some(mut stdin)) =
                (inherited_identity, child.stdin.take())
            {
                use std::io::Write as _;
                let payload = format!("{cert_hex}\n{key_hex}\n");
                if let Err(error) = stdin
                    .write_all(payload.as_bytes())
                    .and_then(|()| stdin.flush())
                {
                    ui_log(&format!(
                        "session: daemon identity handoff failed: {error:#}"
                    ));
                }
            }
            let verified = Arc::new(std::sync::atomic::AtomicBool::new(false));
            if let Ok(mut slot) = session.lock() {
                if let Some(mut stale) = slot.replace(Session {
                    child,
                    address: label.clone(),
                    verified: verified.clone(),
                    dialback,
                    link_id,
                }) {
                    let _ = stale.child.kill();
                    let _ = stale.child.wait();
                }
            }
            set_session_connecting(weak, &label);
            set_status(
                weak,
                format!(
                    "Connecting to {label}… verifying the other side (a few seconds). Press Disconnect to stop."
                ),
            );
            if let Some(stderr) = stderr {
                let weak = weak.clone();
                let session = session.clone();
                let pending = pending.clone();
                let data_dir = data_dir.to_owned();
                std::thread::spawn(move || {
                    relay_session_progress(
                        &weak, stderr, &label, &verified, &session, &pending, data_dir, dialback,
                    )
                });
            } else {
                ui_log("session: child stderr unavailable; connection cannot be verified");
            }
        }
        Err(error) => set_status(weak, format!("Cannot start connection: {error}")),
    }
}

/// Actionable text for mode-mismatch rejections. The daemon rejects with
/// terse reasons ("controller-only", "receiver-only"); the user needs to
/// know WHICH side to change and that the role buttons on the Connect tab
/// (or Disconnect to stop retrying) are the fix — right here, no docs
/// hunt. Pure for tests. Returns None for non-mode rejections.
fn mode_mismatch_guidance(detail: &str, address: &str) -> Option<String> {
    if detail.contains("controller-only") {
        Some(format!(
            "{address} is set to 'Server', so it accepts no incoming control. On {address}, press 'Both ways' (or 'Client'), then Connect again here | or press Disconnect to stop retrying."
        ))
    } else if detail.contains("receiver-only") {
        Some(format!(
            "The roles do not match ({detail}). A computer set to 'Client' cannot dial out: set THIS computer to 'Both ways' (or 'Server') with the role buttons above, then Connect again | or press Disconnect to stop retrying."
        ))
    } else {
        None
    }
}

/// Parse the shared ban-exit detail `ban <epoch> (...)`: outer None means
/// not a ban line at all; inner None means a ban without a usable epoch
/// (legacy builds print `ban none`). Pure for tests — the wording is a
/// cross-process contract with the daemon's `ban_ended_status`.
fn parse_ban_epoch(detail: &str) -> Option<Option<u64>> {
    let rest = detail.strip_prefix("ban")?;
    // Reject lookalikes (`bandwidth …`): the epoch follows a space or the
    // string ends right after `ban`.
    if let Some(tail) = rest.strip_prefix(' ') {
        let token = tail.split([' ', '(']).next().unwrap_or("");
        if token.is_empty() || token == "none" {
            return Some(None);
        }
        return token.parse::<u64>().ok().map(Some);
    }
    if rest.trim().is_empty() {
        return Some(None);
    }
    None
}

/// Relay the `connect` child's THEKVM_STATUS progress lines into the UI
/// status line. Only `established` flips the session to Connected; anything
/// else is shown as still-connecting. Identical consecutive lines are
/// coalesced so retry loops don't churn the event loop.
///
/// Self-healing trust: when the peer reports "not paired" three times in a
/// row, the local pin is provably one-sided (the ceremony completed here
/// but never there). A user-dialed child restarts the full code ceremony
/// automatically; a station dial-back just stops honestly (its inbound link
/// persists, so the poll re-arms it once trust is repaired) — it must never
/// hijack the ceremony with an unprompted outbound dial.
/// Per-peer sender-side log path: `link-<address>.log` in the user state
/// directory. Address characters outside `[0-9A-Za-z]` become underscores so
/// the file name is always safe.
fn link_log_path(data_dir: &std::path::Path, address: &str) -> std::path::PathBuf {
    let mut safe: String = address
        .chars()
        .map(|c| if c.is_ascii_alphanumeric() { c } else { '_' })
        .collect();
    safe.truncate(64);
    data_dir.join(format!("link-{safe}.log"))
}

/// Open (or rotate) the per-peer link log. Rotates past 512KB so a flapping
/// link cannot fill the disk; best effort, never fatal.
fn open_link_log(path: &std::path::Path) -> Option<std::fs::File> {
    if let Ok(meta) = std::fs::metadata(path) {
        if meta.len() > 512 * 1024 {
            let _ = std::fs::remove_file(path);
        }
    }
    std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(path)
        .ok()
}

// Same shape as `launch_child`: one parameter per field the child's
// progress relay needs to label what it is reporting on, rather than a
// struct built solely to satisfy the argument limit.
#[allow(clippy::too_many_arguments)]
fn relay_session_progress(
    weak: &slint::Weak<AppWindow>,
    stderr: std::process::ChildStderr,
    address: &str,
    verified: &Arc<std::sync::atomic::AtomicBool>,
    session: &Arc<Mutex<Option<Session>>>,
    pending: &Arc<Mutex<Option<PendingPair>>>,
    data_dir: std::path::PathBuf,
    dialback: bool,
) {
    use std::io::BufRead as _;
    let reader = std::io::BufReader::new(stderr);
    // Mirror the child's raw stderr into a per-peer link log (capped): the
    // sender-side half of every link, persisted for diagnosis. The status
    // relay below still only reacts to THEKVM_STATUS lines.
    let mut link_log = open_link_log(&link_log_path(&data_dir, address));
    let mut last_shown = String::new();
    let mut not_paired_streak: u32 = 0;
    for line in reader.lines().map_while(Result::ok) {
        if let Some(file) = link_log.as_mut() {
            use std::io::Write as _;
            let _ = writeln!(file, "{line}");
        }
        let Some(progress) = line.strip_prefix("THEKVM_STATUS ") else {
            continue;
        };
        let (kind, detail) = match progress.find(' ') {
            Some(index) => (&progress[..index], progress[index + 1..].trim()),
            None => (progress, ""),
        };
        // Count refusals before dedup: identical repeats carry no new text
        // but each one is fresh evidence of one-sided trust.
        if kind == "waiting" && detail.contains("peer is not paired") {
            not_paired_streak += 1;
            if not_paired_streak == 3 {
                // A station dial-back drives whatever the books trust, so a
                // refusal means the trust itself is one-sided. Stop honestly
                // instead of looping or hijacking the ceremony with an
                // unprompted outbound dial; the poll re-arms the dial-back
                // once trust is repaired.
                if dialback {
                    ui_log(
                        "link: dial-back peer reports us unknown 3x; stopping for a fresh pairing",
                    );
                    stop_session(weak, session, "Link stopped");
                    set_status(
                        weak,
                        format!("{address} doesn't recognize this computer | repeat the code check under Connect."),
                    );
                    return;
                }
                if unpin_peer_by_address(&data_dir, address) {
                    ui_log("session: peer reports us unknown 3x; restarting pairing automatically");
                    set_status(
                        weak,
                        format!(
                            "{address} didn't recognize us | restarting the code check automatically…"
                        ),
                    );
                    stop_session(weak, session, "Restarting the code check…");
                    start_session_flow(weak, pending, &data_dir, session, address.to_owned(), None);
                    return;
                }
                // Nothing pinned locally under that address: fall through to
                // the manual recovery text below instead of looping.
            }
        } else if kind == "established" {
            not_paired_streak = 0;
        }
        let text = match kind {
            "edge-applied" => {
                // The child hot-applied the discipline from config.json:
                // end the tile donut on this truth instead of a timer.
                set_edge_applying(weak, false);
                ui_log(&format!("link: edge crossing live ({detail})"));
                continue;
            }
            "established" => {
                let effective_addr = if detail.is_empty() { address } else { detail };
                set_session_connected(weak, session, verified, effective_addr);
                if !effective_addr.starts_with("0.0.0.0:") {
                    set_peer_address_field(weak, effective_addr);
                    remember_auto_connect_peer(&data_dir, effective_addr);
                }
                // Adopt the live fingerprint for this address: the peer may
                // have re-paired under a new identity since the screens were
                // arranged (ghost pins misroute every handoff).
                adopt_link_fingerprint(&data_dir, effective_addr);
                "Shared cursor is live both ways: push past the arranged edge to drive the other screen, push back past the edge to return. Both computers stay usable. Disconnect ends the link.".to_string()
            }
            "edge-ready" => {
                set_session_connected(weak, session, verified, address);
                set_driving(weak, String::new());
                edge_ready_text()
            }
            "driving" => {
                set_driving(weak, detail.to_owned());
                format!("Driving {detail} | push back past the edge to return here. Tap ScrollLock to release instantly.")
            }
            "clipboard-over-limit" => {
                // CB-05: detail is "<total_bytes> <limit_bytes>". One
                // auto-dismissing toast on THIS machine; the status line
                // keeps the same sentence for the log/a11y trail.
                let (total, limit) = detail
                    .split_once(' ')
                    .map(|(total, limit)| {
                        (
                            total.parse::<u64>().unwrap_or(0),
                            limit.parse::<u64>().unwrap_or(0),
                        )
                    })
                    .unwrap_or((0, 0));
                let message = if limit > 0 {
                    format!(
                        "The file is too big for copying in TheKVM ({:.1} MB is over the {} MB limit)",
                        total as f64 / 1_048_576.0,
                        limit.div_ceil(1_048_576)
                    )
                } else {
                    "The file is too big for copying in TheKVM".to_owned()
                };
                set_clipboard_toast(weak, message.clone());
                message
            }
            "local" => {
                set_driving(weak, String::new());
                "Edge control is on | this computer. Push past the arranged edge to drive the other screen.".into()
            }
            "locked" => {
                set_driving(weak, String::new());
                "Edge control locked to this computer | press ScrollLock to unlock.".into()
            }
            "waiting" => {
                // Peer vanished AFTER we were established (powered off,
                // app quit, link dropped): the child process stays alive
                // in reconnect backoff forever, so nothing else ever
                // cleared the verified flag — the roster kept showing
                // this peer "Live" against a dead machine, and the two
                // sides disagreed about who was connected. Honest state:
                // not verified anymore; the retrying child keeps
                // session-active, so the button reads "Connecting…"
                // and re-verifies by itself when the peer returns.
                if verified.load(std::sync::atomic::Ordering::Relaxed) {
                    verified.store(false, std::sync::atomic::Ordering::Relaxed);
                    SESSION_VERIFIED.store(false, std::sync::atomic::Ordering::Relaxed);
                    refresh_roster(weak);
                    let _ = slint::invoke_from_event_loop({
                        let weak = weak.clone();
                        move || {
                            if let Some(ui) = weak.upgrade() {
                                ui.set_session_verified(false);
                                ui.set_session_text(SharedString::from("Connecting…"));
                            }
                        }
                    });
                }
                if detail.contains("peer is not paired") {
                    // Half-finished pairing: this computer pinned the peer
                    // locally, but the peer never approved us, so every dial
                    // skips the ceremony and runs into a refusal. The only
                    // way forward is a fresh code check, which needs the
                    // stale local pin removed first.
                    #[cfg(target_os = "windows")]
                    let fix = "close the app, delete %APPDATA%\\TheKVM\\peers.json, reopen it";
                    #[cfg(not(target_os = "windows"))]
                    let fix = "close the app, delete ~/.config/thekvm/peers.json, reopen it";
                    format!(
                        "{address} does not recognize this computer (pairing was left half-finished). Press Disconnect, {fix}, then Connect again to repeat the code check."
                    )
                } else if let Some(guidance) = mode_mismatch_guidance(detail, address) {
                    guidance
                } else if detail.contains("declined the link") {
                    format!("{address} declined the link | nothing changed on either side and both stay usable. Press Disconnect to stop retrying, or ask them to Allow next time.")
                } else {
                    format!("Still reaching {address}… ({detail})")
                }
            }
            "dialing" => {
                if detail == "edge" {
                    "Starting edge control…".into()
                } else {
                    format!("Contacting {address}…")
                }
            }
            "ended" => {
                // Peer re-epoch: the child names the banned epoch it died
                // on. Clear our zombie state loudly; the poll loop adopts
                // the peer's fresh inbound epoch below. The link_id equality
                // keeps a lagging relay from killing a NEWER child that was
                // started since this one died.
                if let Some(banned) = parse_ban_epoch(detail) {
                    let ours = session
                        .lock()
                        .ok()
                        .and_then(|slot| slot.as_ref().and_then(|current| current.link_id));
                    if ours == banned {
                        stop_session(weak, session, "Peer started a fresh link");
                        // Honest status: "redialling automatically" is only
                        // true when the peer's fresh epoch is already
                        // inbound (the poll loop adopts it). With no fresh
                        // inbound nothing redials on its own — saying so
                        // left both computers dark with no next step.
                        let fresh_inbound = matches!(
                            control_request(ControlRequest::Status),
                            Ok(ControlResponse::Status(status)) if status.sessions.iter().any(|link| link.link_id != banned)
                        );
                        if fresh_inbound {
                            ui_log(&format!(
                                "link: peer ended epoch {} | redialling on their fresh link automatically",
                                banned.map(|id| id.to_string()).unwrap_or_else(|| "none".into())
                            ));
                            set_status(
                                weak,
                                "Peer ended this link (fresh link on their side) | redialling automatically…".into(),
                            );
                            "Peer ended this link (fresh link on their side) | redialling automatically…".into()
                        } else {
                            ui_log(&format!(
                                "link: peer ended epoch {} | waiting for a fresh Connect (either side connects, the other dials back on its own)",
                                banned.map(|id| id.to_string()).unwrap_or_else(|| "none".into())
                            ));
                            set_status(
                                weak,
                                "Peer ended this link | press Connect for a fresh link, or wait for their Connect (this side dials back on its own).".into(),
                            );
                            "Peer ended this link | press Connect for a fresh link, or wait for their Connect (this side dials back on its own).".into()
                        }
                    } else {
                        format!("Connection to {address} ended ({detail})")
                    }
                } else if detail.starts_with("peer disconnected") {
                    // The peer's Disconnect arrived on the live association
                    // (fast path): end our child now and say so honestly.
                    // Guarded by address+epoch so a lagging relay can never
                    // kill a newer link.
                    let ended_id = detail
                        .trim_start_matches("peer disconnected")
                        .trim()
                        .parse::<u64>()
                        .ok();
                    let ours = session.lock().ok().and_then(|slot| {
                        slot.as_ref()
                            .map(|current| (current.address.clone(), current.link_id))
                    });
                    if ours.is_some_and(|(current_address, current_id)| {
                        current_address == address && current_id == ended_id
                    }) {
                        stop_session(weak, session, "Peer disconnected");
                    }
                    set_status(weak, "Peer disconnected | link down on both sides.".into());
                    "Peer disconnected | link down on both sides.".into()
                } else if let Some(guidance) = mode_mismatch_guidance(detail, address) {
                    guidance
                } else if detail.contains("declined the link") {
                    format!("{address} declined the link | nothing changed on either side and both stay usable.")
                } else {
                    format!("Connection to {address} ended ({detail})")
                }
            }
            _ => continue,
        };
        if text != last_shown {
            last_shown = text.clone();
            set_status(weak, text);
        }
    }
    // Reap a silently-dead child: SIGTERM/SIGKILL (or any exit without a
    // final THEKVM_STATUS line) ends stderr with EOF, which ends the loop
    // above — but the session slot still holds the dead Child, so the poll
    // loop believes a link is running and never redials (the wedged
    // "connected" that only an app restart fixed). Reap here: if the child
    // in the slot has exited, clear the slot so the poll re-arms the
    // dial-back on the still-live inbound link. A newer supervised child
    // that is still running is never touched: try_wait reports None.
    let reaped = session.lock().ok().and_then(|mut slot| {
        let ended = slot.as_mut().and_then(|current| {
            current.child.try_wait().ok().flatten().map(|status| {
                (
                    current.address.clone(),
                    current.verified.load(std::sync::atomic::Ordering::Relaxed),
                    status,
                )
            })
        });
        if ended.is_some() {
            slot.take();
        }
        ended
    });
    if let Some((address, verified, status)) = reaped {
        ui_log(&format!(
            "session: child for {address} exited silently ({status}); clearing for redial"
        ));
        // A newer supervised child may already own the slot; never clear
        // its display from this stale relay.
        let superseded = session.lock().ok().is_some_and(|slot| slot.is_some());
        if !superseded {
            report_session_exit(weak, &address, verified, &status);
        }
    }
}

/// One honest exit report for every reaper path (relay, poll loop): a child
/// that never reported `established` was never connected, so never imply a
/// live session dropped.
fn report_session_exit(
    weak: &slint::Weak<AppWindow>,
    address: &str,
    verified: bool,
    status: &std::process::ExitStatus,
) {
    set_session(weak, None);
    set_driving(weak, String::new());
    set_status(
        weak,
        if verified {
            format!("Connection to {address} ended ({status})")
        } else {
            format!(
                "Could not establish a connection to {address} ({status}). Check the address and that the other side is waiting, then Connect again."
            )
        },
    );
}

fn stop_session(
    weak: &slint::Weak<AppWindow>,
    session: &Arc<Mutex<Option<Session>>>,
    message: &str,
) {
    let child = session.lock().ok().and_then(|mut slot| slot.take());
    let message = match child {
        Some(mut session) => {
            let address = session.address.clone();
            let _ = session.child.kill();
            // Wait reaps the child; the piped stderr then hits EOF so the
            // relay thread ends on its own. Report what actually happened.
            match session.child.wait() {
                Ok(status) => format!("Disconnected from {address} ({status})"),
                Err(error) => format!("Disconnected from {address} (stop failed: {error})"),
            }
        }
        None => message.to_owned(),
    };
    set_session(weak, None);
    set_driving(weak, String::new());
    set_status(weak, message);
}

fn set_peer_address_field(weak: &slint::Weak<AppWindow>, address: &str) {
    let address = SharedString::from(address);
    let _ = slint::invoke_from_event_loop({
        let weak = weak.clone();
        move || {
            if let Some(ui) = weak.upgrade() {
                ui.set_peer_address(address.clone());
            }
        }
    });
}

/// Give the native window the canonical product icon (title bar, taskbar,
/// Alt-Tab, X11 `_NET_WM_ICON`) from the same embedded logo the tray uses.
///
/// Slint's own `Window.icon` property is not used: its winit backend only
/// re-applies the icon when the image's cache key changes, programmatic
/// images have no cache key (and `@image-url` data only decodes with an
/// optional image-crate feature), so the update is skipped and winit clears
/// the window's icons — on Windows that leaves the generic placeholder and on
/// X11 an empty `_NET_WM_ICON`. Setting the icon directly on the native
/// window once it exists works identically on both platforms.
fn apply_window_icon() {
    let _ = std::thread::Builder::new()
        .name("thekvm-window-icon".into())
        .spawn(move || {
            // PNG decode is CPU work: keep it off the UI thread even though
            // the native window install already runs on this worker.
            let Some((rgba, width, height)) = crate::tray::logo_rgba() else {
                return;
            };
            #[cfg(target_os = "linux")]
            linux_window_icon::install(&rgba, width, height);
            #[cfg(target_os = "windows")]
            windows_window_icon::install(&rgba, width, height);
            #[cfg(not(any(target_os = "linux", target_os = "windows")))]
            let _ = (rgba, width, height);
        });
}

/// Box-filter downscale of an opaque RGBA8 image by an integer factor
/// (256 -> 128 / 32 keeps the icon crisp at taskbar sizes without exceeding
/// the core X11 ChangeProperty request size on servers without BIG-REQUESTS).
#[allow(dead_code)]
fn downscale_rgba(rgba: &[u8], width: u32, height: u32, factor: u32) -> (Vec<u8>, u32, u32) {
    let dw = width / factor;
    let dh = height / factor;
    let f = factor as usize;
    let mut out = vec![0u8; (dw * dh * 4) as usize];
    for y in 0..dh as usize {
        for x in 0..dw as usize {
            let mut sum = [0u32; 4];
            for sy in 0..f {
                let row = ((y * f + sy) * width as usize + x * f) * 4;
                for sx in 0..f {
                    let p = row + sx * 4;
                    for c in 0..4 {
                        sum[c] += rgba[p + c] as u32;
                    }
                }
            }
            let o = (y * dw as usize + x) * 4;
            let n = (f * f) as u32;
            for c in 0..4 {
                out[o + c] = (sum[c] / n) as u8;
            }
        }
    }
    (out, dw, dh)
}

#[cfg(target_os = "linux")]
mod linux_window_icon {
    use x11rb::connection::Connection;
    use x11rb::protocol::xproto::{self, ConnectionExt as XprotoConnectionExt};
    // change_property32 lives on the wrapper extension trait.
    use x11rb::wrapper::ConnectionExt as _;

    enum Outcome {
        /// No X11 display (Wayland): the .desktop app_id supplies the icon.
        NoDisplay,
        /// Window not mapped yet or the request failed this round.
        Pending,
        Set(u32),
        AlreadySet(u32),
    }

    pub fn install(rgba: &[u8], width: u32, height: u32) {
        // 128x128 is plenty for a window/taskbar icon and keeps the
        // ChangeProperty request well under the core X11 256 KB limit.
        let (icon, iw, ih) = if width >= 256 && width % 128 == 0 {
            super::downscale_rgba(rgba, width, height, width / 128)
        } else {
            (rgba.to_vec(), width, height)
        };
        let target_pid = std::process::id();
        let mut logged = false;
        // Keep watching for the whole process lifetime: the icon can only be
        // set once the native window exists, and Slint/winit re-asserts its
        // own (empty) window icon whenever window properties change, which
        // would wipe a one-shot set. A single cheap property check every
        // 1.5 s re-applies ours whenever it goes missing or changes.
        loop {
            match try_set(&icon, iw, ih, target_pid) {
                Outcome::NoDisplay => return,
                Outcome::Set(win) => {
                    if !logged {
                        logged = true;
                        super::ui_log(&format!(
                            "window icon: _NET_WM_ICON set on X11 window 0x{win:x}"
                        ));
                    }
                }
                Outcome::AlreadySet(win) => {
                    if !logged {
                        logged = true;
                        super::ui_log(&format!(
                            "window icon: _NET_WM_ICON present on X11 window 0x{win:x}"
                        ));
                    }
                }
                Outcome::Pending => {}
            }
            std::thread::sleep(std::time::Duration::from_millis(1500));
        }
    }

    fn try_set(icon: &[u8], iw: u32, ih: u32, target_pid: u32) -> Outcome {
        let Ok((conn, screen_num)) = x11rb::connect(None) else {
            return Outcome::NoDisplay;
        };
        let Some(root) = conn
            .setup()
            .roots
            .get(screen_num)
            .map(|screen| screen.root)
        else {
            return Outcome::NoDisplay;
        };
        let intern = |name: &[u8]| -> Option<xproto::Atom> {
            conn.intern_atom(false, name)
                .ok()?
                .reply()
                .ok()
                .map(|reply| reply.atom)
        };
        let (
            Some(atom_client_list),
            Some(atom_wm_name),
            Some(atom_wm_pid),
            Some(atom_icon),
            Some(atom_utf8),
        ) = (
            intern(b"_NET_CLIENT_LIST"),
            intern(b"_NET_WM_NAME"),
            intern(b"_NET_WM_PID"),
            intern(b"_NET_WM_ICON"),
            intern(b"UTF8_STRING"),
        )
        else {
            return Outcome::Pending;
        };
        let mut candidates: Vec<xproto::Window> = Vec::new();
        if let Some(reply) = conn
            .get_property(
                false,
                root,
                atom_client_list,
                xproto::AtomEnum::WINDOW,
                0,
                4096,
            )
            .ok()
            .and_then(|cookie| cookie.reply().ok())
        {
            for chunk in reply.value.chunks_exact(4) {
                candidates.push(u32::from_le_bytes([chunk[0], chunk[1], chunk[2], chunk[3]]));
            }
        }
        if candidates.is_empty() {
            // No window manager (or _NET_CLIENT_LIST not published yet):
            // the client windows are direct children of the root.
            if let Some(reply) = conn
                .query_tree(root)
                .ok()
                .and_then(|cookie| cookie.reply().ok())
            {
                candidates.extend(reply.children);
            }
        }
        for win in candidates {
            let Some(name) = conn
                .get_property(false, win, atom_wm_name, atom_utf8, 0, 64)
                .ok()
                .and_then(|cookie| cookie.reply().ok())
                .map(|reply| reply.value)
            else {
                continue;
            };
            if !name.starts_with(b"TheKVM") {
                continue;
            }
            if let Some(pid) = conn
                .get_property(false, win, atom_wm_pid, xproto::AtomEnum::CARDINAL, 0, 1)
                .ok()
                .and_then(|cookie| cookie.reply().ok())
                .filter(|reply| reply.value.len() >= 4)
                .map(|reply| {
                    u32::from_le_bytes([
                        reply.value[0],
                        reply.value[1],
                        reply.value[2],
                        reply.value[3],
                    ])
                })
            {
                if pid != target_pid {
                    continue;
                }
            }
            // Already the icon we want? Ask for just the first two 32-bit
            // values (width, height) and let bytes_after tell the length.
            let want_bytes = (2 + iw * ih) * 4;
            if let Some(reply) = conn
                .get_property(false, win, atom_icon, xproto::AtomEnum::CARDINAL, 0, 2)
                .ok()
                .and_then(|cookie| cookie.reply().ok())
            {
                if reply.format == 32 && reply.value.len() >= 8 {
                    let w = u32::from_le_bytes([
                        reply.value[0],
                        reply.value[1],
                        reply.value[2],
                        reply.value[3],
                    ]);
                    let h = u32::from_le_bytes([
                        reply.value[4],
                        reply.value[5],
                        reply.value[6],
                        reply.value[7],
                    ]);
                    let total = reply.value.len() as u32 + reply.bytes_after;
                    if w == iw && h == ih && total == want_bytes {
                        return Outcome::AlreadySet(win);
                    }
                }
            }
            let mut data: Vec<u32> = Vec::with_capacity(2 + (iw * ih) as usize);
            data.push(iw);
            data.push(ih);
            for px in icon.chunks_exact(4) {
                data.push(
                    0xFF00_0000
                        | ((px[0] as u32) << 16)
                        | ((px[1] as u32) << 8)
                        | px[2] as u32,
                );
            }
            let Ok(cookie) = conn.change_property32(
                xproto::PropMode::REPLACE,
                win,
                atom_icon,
                xproto::AtomEnum::CARDINAL,
                &data,
            ) else {
                return Outcome::Pending;
            };
            // Round-trip so the write is confirmed (and not lost when this
            // short-lived connection closes) before reporting success.
            let _ = cookie.check();
            return Outcome::Set(win);
        }
        Outcome::Pending
    }
}

#[cfg(target_os = "windows")]
mod windows_window_icon {
    use windows::Win32::Foundation::{BOOL, HINSTANCE, HWND, LPARAM, WPARAM};
    use windows::Win32::UI::WindowsAndMessaging::{
        CreateIcon, EnumWindows, GetWindowTextLengthW, GetWindowThreadProcessId, HICON,
        IsWindowVisible, SendMessageW, ICON_BIG, ICON_SMALL, WM_GETICON, WM_SETICON,
    };

    struct Search {
        pid: u32,
        found: HWND,
    }

    unsafe extern "system" fn enum_proc(hwnd: HWND, param: LPARAM) -> BOOL {
        let search = &mut *(param.0 as *mut Search);
        let mut window_pid = 0u32;
        GetWindowThreadProcessId(hwnd, Some(&mut window_pid));
        if window_pid != search.pid
            || !IsWindowVisible(hwnd).as_bool()
            || GetWindowTextLengthW(hwnd) == 0
        {
            return true.into();
        }
        search.found = hwnd;
        false.into()
    }

    fn make_icon(rgba: &[u8], w: u32, h: u32) -> Option<HICON> {
        let mut color = Vec::with_capacity(rgba.len());
        for px in rgba.chunks_exact(4) {
            // CreateIcon wants 32bpp BGRA.
            color.push(px[2]);
            color.push(px[1]);
            color.push(px[0]);
            color.push(px[3]);
        }
        // AND mask: 1 bit per pixel, rows padded to 16 bits. Windows ignores
        // it for 32bpp icons with alpha, but CreateIcon requires the pointer.
        let stride = ((w + 15) / 16 * 2) as usize;
        let and_mask = vec![0u8; stride * h as usize];
        unsafe {
            CreateIcon(
                HINSTANCE::default(),
                w as i32,
                h as i32,
                1,
                32,
                and_mask.as_ptr(),
                color.as_ptr(),
            )
            .ok()
        }
    }

    pub fn install(rgba: &[u8], width: u32, height: u32) {
        let (big, bw, bh) = if width >= 256 && width % 128 == 0 {
            super::downscale_rgba(rgba, width, height, width / 128)
        } else {
            (rgba.to_vec(), width, height)
        };
        let (small, sw, sh) = if width >= 256 && width % 32 == 0 {
            super::downscale_rgba(rgba, width, height, width / 32)
        } else {
            (rgba.to_vec(), width, height)
        };
        let Some(big_icon) = make_icon(&big, bw, bh) else {
            return;
        };
        let Some(small_icon) = make_icon(&small, sw, sh) else {
            return;
        };
        let want_small = small_icon.0 as isize;
        let want_big = big_icon.0 as isize;
        let target_pid = std::process::id();
        let mut logged = false;
        // Keep watching for the process lifetime: winit clears the window and
        // taskbar icons when it creates the window with no icon, and any later
        // Slint window-property update can re-assert that empty icon. One
        // cheap WM_GETICON round-trip every 1.5 s re-applies ours if needed.
        loop {
            let mut search = Search {
                pid: target_pid,
                found: HWND::default(),
            };
            unsafe {
                let _ = EnumWindows(
                    Some(enum_proc),
                    LPARAM(&mut search as *mut Search as isize),
                );
            }
            if !search.found.0.is_null() {
                let cur_small = unsafe {
                    SendMessageW(
                        search.found,
                        WM_GETICON,
                        WPARAM(ICON_SMALL as usize),
                        LPARAM(0),
                    )
                }
                .0;
                let cur_big = unsafe {
                    SendMessageW(search.found, WM_GETICON, WPARAM(ICON_BIG as usize), LPARAM(0))
                }
                .0;
                if cur_small != want_small || cur_big != want_big {
                    unsafe {
                        if cur_small != want_small {
                            SendMessageW(
                                search.found,
                                WM_SETICON,
                                WPARAM(ICON_SMALL as usize),
                                LPARAM(want_small),
                            );
                        }
                        if cur_big != want_big {
                            SendMessageW(
                                search.found,
                                WM_SETICON,
                                WPARAM(ICON_BIG as usize),
                                LPARAM(want_big),
                            );
                        }
                    }
                    if !logged {
                        logged = true;
                        super::ui_log("window icon: WM_SETICON applied (small 32px + big 128px)");
                    }
                }
            }
            std::thread::sleep(std::time::Duration::from_millis(1500));
        }
    }
}

fn render_invite_qr(invite: &str) -> Result<slint::Image> {
    let code = qrcode::QrCode::new(invite.as_bytes())
        .map_err(|error| anyhow::anyhow!("QR encode failed: {error}"))?;
    let modules = code.width() as u32;
    let quiet = 4u32;
    let scale = 6u32;
    let size = (modules + quiet * 2) * scale;
    let mut buffer = slint::SharedPixelBuffer::<slint::Rgba8Pixel>::new(size, size);
    let dark = slint::Rgba8Pixel {
        r: 10,
        g: 10,
        b: 10,
        a: 255,
    };
    {
        let pixels = buffer.make_mut_slice();
        pixels.fill(slint::Rgba8Pixel {
            r: 255,
            g: 255,
            b: 255,
            a: 255,
        });
        for (index, color) in code.to_colors().iter().enumerate() {
            if matches!(color, qrcode::Color::Dark) {
                let module_x = index as u32 % modules;
                let module_y = index as u32 / modules;
                for dy in 0..scale {
                    for dx in 0..scale {
                        let x = (module_x + quiet) * scale + dx;
                        let y = (module_y + quiet) * scale + dy;
                        pixels[(y * size + x) as usize] = dark;
                    }
                }
            }
        }
    }
    Ok(slint::Image::from_rgba8(buffer))
}

/// Rebuild this machine's invite (and its QR) whenever the daemon identity,
/// port, or LAN address changes. Runs on the status-poll thread; rendering
/// is skipped while the displayed invite is still current.
fn refresh_invite(
    weak: &slint::Weak<AppWindow>,
    last_invite: &Arc<Mutex<String>>,
    listen_port: u16,
    fingerprint_hex: &str,
) {
    // Display every local address (LAN first, then Tailscale/CGNAT)
    // joined with " | "; the invite/QR itself carries the primary dial
    // address only. The stamp covers both so a newly-appeared second IP
    // refreshes the label even when the invite string is unchanged.
    let (local_display, address) = local_display_addresses(listen_port);
    let Ok(invite) = kvm_protocol::invite::build(&address, fingerprint_hex) else {
        return;
    };
    let local_address = if local_display.is_empty() {
        "address unknown".to_owned()
    } else {
        local_display
    };
    let stamp = format!("{invite}\n{local_address}");
    match last_invite.lock() {
        Ok(mut slot) => {
            if *slot == stamp {
                return;
            }
            *slot = stamp;
        }
        Err(_) => return,
    }
    // The invite string is Send; the QR image is rendered on the UI thread
    // because `slint::Image` must not cross thread boundaries.
    let weak = weak.clone();
    let _ = slint::invoke_from_event_loop(move || {
        if let Some(ui) = weak.upgrade() {
            ui.set_invite_text(SharedString::from(invite.clone()));
            ui.set_local_address(SharedString::from(local_address));
            ui.set_invite_ready(true);
            if let Ok(qr) = render_invite_qr(&invite) {
                ui.set_invite_qr(qr);
            }
        }
    });
}

fn clear_invite(weak: &slint::Weak<AppWindow>, last_invite: &Arc<Mutex<String>>) {
    if let Ok(mut slot) = last_invite.lock() {
        slot.clear();
    }
    let _ = slint::invoke_from_event_loop({
        let weak = weak.clone();
        move || {
            if let Some(ui) = weak.upgrade() {
                ui.set_invite_text(SharedString::new());
                ui.set_local_address(SharedString::new());
                ui.set_invite_ready(false);
            }
        }
    });
}

/// Why a control request failed, so the UI can respond professionally
/// instead of printing a raw OS error: start a missing daemon, or explain a
/// permissions problem without spawning a conflicting second daemon.
enum ControlFailure {
    Missing,
    AccessDenied,
    /// ERROR_PIPE_BUSY (231): the daemon process is alive but its pipe
    /// instance pool is momentarily saturated. NOT "daemon not started":
    /// treating it as offline cleared live session state and told the
    /// user to start a service that was already running.
    Busy,
    Other(String),
}

/// Consecutive poll failures required before the GUI declares the daemon
/// offline. One transient failure (a busy control pipe during a clipboard
/// long-poll overlap, a daemon mid-restart, a 3s open timeout while the
/// endpoint is between accepts) used to flip the banner to "Start
/// service" and clear live session state on the first miss — after long
/// uptimes that read as "the daemon turned itself off" while the service
/// process was healthy throughout. Three misses at the 1s poll cadence
/// (then 15s backoff) is the sustained-failure line; a single success
/// resets the count and re-marks connected immediately. Pure for tests.
const POLL_OFFLINE_AFTER_FAILURES: u32 = 3;

fn poll_should_mark_offline(consecutive_failures: u32) -> bool {
    consecutive_failures >= POLL_OFFLINE_AFTER_FAILURES
}

fn classify_control_error(error: &anyhow::Error) -> ControlFailure {
    for cause in error.chain() {
        if let Some(io) = cause.downcast_ref::<std::io::Error>() {
            if io.raw_os_error() == Some(231) {
                return ControlFailure::Busy;
            }
            return match io.kind() {
                std::io::ErrorKind::PermissionDenied => ControlFailure::AccessDenied,
                std::io::ErrorKind::NotFound
                | std::io::ErrorKind::ConnectionRefused
                | std::io::ErrorKind::ConnectionReset
                | std::io::ErrorKind::BrokenPipe
                | std::io::ErrorKind::UnexpectedEof => ControlFailure::Missing,
                _ => ControlFailure::Other(io.to_string()),
            };
        }
    }
    ControlFailure::Other(error.to_string())
}

/// Locate the daemon binary shipped next to this UI executable, falling back
/// to THEKVM_DAEMON_PATH for development layouts.
fn daemon_binary() -> Result<PathBuf> {
    if let Ok(path) = std::env::var("THEKVM_DAEMON_PATH") {
        let path = PathBuf::from(&path);
        if path.is_file() {
            return Ok(path);
        }
    }
    if let Ok(exe) = std::env::current_exe() {
        if let Some(dir) = exe.parent() {
            let name = if cfg!(target_os = "windows") {
                "kvm-daemon.exe"
            } else {
                "kvm-daemon"
            };
            let candidate = dir.join(name);
            if candidate.is_file() {
                return Ok(candidate);
            }
        }
    }
    anyhow::bail!("no daemon binary found next to this app; reinstall TheKVM")
}

/// Start the packaged Windows machine service (`TheKVM`) if it is
/// installed. Returns true only once SCM reports it RUNNING. A direct
/// `sc start` succeeds when this process is already elevated; otherwise
/// one UAC prompt is raised, the same contract as the Linux pkexec path.
/// Machines without the service return false immediately so the caller
/// falls through to a user-session daemon.
#[cfg(target_os = "windows")]
fn start_machine_service() -> bool {
    use std::process::{Command, Stdio};

    fn query_running() -> Option<bool> {
        let output = Command::new("sc.exe")
            .args(["query", "TheKVM"])
            .stdin(Stdio::null())
            .stderr(Stdio::null())
            .output()
            .ok()?;
        if !output.status.success() {
            // 1060 = service does not exist; any other failure is treated
            // the same: there is nothing safe to start here.
            return None;
        }
        let text = String::from_utf8_lossy(&output.stdout).to_ascii_uppercase();
        Some(text.contains("RUNNING"))
    }

    fn wait_running() -> bool {
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(15);
        while std::time::Instant::now() < deadline {
            if query_running() == Some(true) {
                return true;
            }
            std::thread::sleep(std::time::Duration::from_millis(250));
        }
        query_running() == Some(true)
    }
    fn sc_ok(args: &[&str]) -> bool {
        Command::new("sc.exe")
            .args(args)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .map(|status| status.success())
            .unwrap_or(false)
    }

    let Some(running) = query_running() else {
        return false;
    };
    if running {
        return true;
    }
    // Enable first: a service left `start= disabled` (an old build's Quit
    // path did this) can never be started by `sc start` (error 1058) —
    // one of the exact reasons the Start-service button "did nothing".
    let _ = sc_ok(&["config", "TheKVM", "start=", "auto"]);
    let _ = sc_ok(&["start", "TheKVM"]);
    if wait_running() {
        return true;
    }
    let elevated = Command::new("powershell.exe")
        .args([
            "-NoProfile",
            "-NonInteractive",
            "-WindowStyle",
            "Hidden",
            "-Command",
            "Start-Process -FilePath powershell.exe -ArgumentList '-NoProfile','-Command','sc.exe config TheKVM start= auto; sc.exe start TheKVM' -Verb RunAs -WindowStyle Hidden -Wait",
        ])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .map(|status| status.success())
        .unwrap_or(false);
    elevated && wait_running()
}

/// Restart the packaged Windows machine service through SCM (one UAC
/// prompt when not elevated). For the wedged-but-RUNNING state: SCM
/// reports the service up, `sc start` is then a no-op, yet the control
/// endpoint never answers — the user pressed Start service precisely
/// because the daemon is unreachable, so Stop+Start is the recovery.
#[cfg(target_os = "windows")]
fn restart_machine_service() -> bool {
    use std::process::{Command, Stdio};

    fn sc(args: &[&str]) -> bool {
        Command::new("sc.exe")
            .args(args)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .map(|status| status.success())
            .unwrap_or(false)
    }
    fn query_running() -> bool {
        Command::new("sc.exe")
            .args(["query", "TheKVM"])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .output()
            .map(|output| {
                output.status.success()
                    && String::from_utf8_lossy(&output.stdout)
                        .to_ascii_uppercase()
                        .contains("RUNNING")
            })
            .unwrap_or(false)
    }
    if !query_running() {
        return start_machine_service();
    }
    fn wait_state(running: bool) -> bool {
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(15);
        while std::time::Instant::now() < deadline {
            if query_running() == running {
                return true;
            }
            std::thread::sleep(std::time::Duration::from_millis(250));
        }
        query_running() == running
    }
    // Direct stop/start first (already elevated); the elevated fallback
    // runs both in one UAC-approved shell so the pair cannot split.
    // Poll for STOPPED instead of a fixed sleep: a slow stop used to make
    // the following start fail and the one-shot check read START_PENDING
    // as failure.
    if sc(&["stop", "TheKVM"]) && wait_state(false) {
        let _ = sc(&["config", "TheKVM", "start=", "auto"]);
        if sc(&["start", "TheKVM"]) && wait_state(true) {
            return true;
        }
    }
    let elevated = Command::new("powershell.exe")
        .args([
            "-NoProfile",
            "-NonInteractive",
            "-WindowStyle",
            "Hidden",
            "-Command",
            "Start-Process -FilePath powershell.exe -ArgumentList '-NoProfile','-Command','sc.exe stop TheKVM; $t=0; while(((sc.exe query TheKVM | Out-String) -match \"RUNNING\") -and $t -lt 40){ Start-Sleep 0.25; $t++ }; sc.exe config TheKVM start= auto; sc.exe start TheKVM' -Verb RunAs -WindowStyle Hidden -Wait",
        ])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .map(|status| status.success())
        .unwrap_or(false);
    elevated && wait_state(true)
}

/// Start a user-session daemon so opening TheKVM always yields a working app,
/// even when no system service is installed or running. Refuses when the
/// privileged system daemon already owns this machine (Linux control socket
/// present) so two daemons never fight over port 42110. When the system
/// service is installed but stopped, says exactly how to start it instead
/// of spawning a conflicting user daemon.
/// Whether a UI-spawned user daemon from an earlier attempt is still
/// alive. Spawning blindly on every retry stacked duplicate daemons
/// (each with its own pipe-instance pool) until the machine-wide pipe
/// cap wedged the endpoint — the long-uptime "daemon off" storm.
fn user_daemon_alive() -> bool {
    let Some(slot) = USER_DAEMON.get() else {
        return false;
    };
    let Ok(mut guard) = slot.lock() else {
        return false;
    };
    match guard.as_mut() {
        Some(child) => match child.try_wait() {
            Ok(None) => true,
            _ => {
                *guard = None;
                false
            }
        },
        None => false,
    }
}

fn ensure_user_daemon() -> Result<()> {
    if user_daemon_alive() {
        return Ok(());
    }
    #[cfg(target_os = "linux")]
    {
        if std::path::Path::new("/var/lib/thekvm/control.sock").exists() {
            anyhow::bail!(
                "the system service owns this machine but is unreachable; log out and back in, then relaunch"
            );
        }
        if systemctl_ok("is-active", "thekvmd") {
            anyhow::bail!("the system service is starting; retry in a few seconds");
        }
        if systemctl_ok("is-enabled", "thekvmd") {
            anyhow::bail!(
                "the system service is installed but stopped; start it once with: sudo systemctl start thekvmd (it then starts automatically on later boots)"
            );
        }
        // No system service: fall through and run our own user daemon below.
        // The UI's control path tries the user socket as a fallback, so this
        // daemon is reachable the moment it is up.
    }
    #[cfg(target_os = "windows")]
    {
        // Windows twin of the Linux guard: when the packaged machine
        // service is INSTALLED, never spawn a user-session daemon — it
        // would split identity/book, fight over port 42110, and stack
        // pipe pools (the 231 storm). On installed machines the app runs
        // only with the real service; the banner's Start service (SCM
        // enable + start) is the recovery path. Dev machines without the
        // service (`sc query` fails 1060) fall through and spawn below.
        let installed = std::process::Command::new("sc.exe")
            .args(["query", "TheKVM"])
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .status()
            .map(|status| status.success())
            .unwrap_or(false);
        if installed {
            // The app must never run without the background service, so a
            // stopped-but-installed service gets an automatic, prompt-free
            // second chance here: ask SCM to re-enable and start it. A
            // non-elevated session usually cannot start a LocalSystem
            // service, in which case this is a no-op and the banner's
            // Start service button stays the one-click (UAC) recovery.
            // The command is fire-and-forget; the poll re-checks within
            // seconds and adopts the service as soon as it answers.
            let _ = std::process::Command::new("sc.exe")
                .args(["config", "TheKVM", "start=", "auto"])
                .stdin(std::process::Stdio::null())
                .stdout(std::process::Stdio::null())
                .stderr(std::process::Stdio::null())
                .status();
            let _ = std::process::Command::new("sc.exe")
                .args(["start", "TheKVM"])
                .stdin(std::process::Stdio::null())
                .stdout(std::process::Stdio::null())
                .stderr(std::process::Stdio::null())
                .status();
            anyhow::bail!(
                "the packaged background service is installed but not answering; press Start service in the banner (or run elevated: sc config TheKVM start= auto && sc start TheKVM)"
            );
        }
    }
    let binary = daemon_binary()?;
    // Pin the child to THIS UI's data directory: without this a user-session
    // daemon would resolve the privileged system directory, fail on
    // permissions, and serve a socket the UI never queries.
    let mut command = std::process::Command::new(&binary);
    command.arg("serve");
    command.env("THEKVM_DATA_DIR", data_dir());
    command.stdin(std::process::Stdio::null());
    command.stdout(std::process::Stdio::null());
    command.stderr(std::process::Stdio::null());
    #[cfg(target_os = "windows")]
    {
        // A user-session daemon must never flash a console window.
        use std::os::windows::process::CommandExt;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        command.creation_flags(CREATE_NO_WINDOW);
    }
    // The UI-spawned daemon must die with the app too: an orphaned user
    // daemon would keep answering as this machine with no window to stop it.
    child_guard::configure(&mut command);
    let child = command
        .spawn()
        .with_context(|| format!("start {}", binary.display()))?;
    if let Some(error) = child_guard::adopt(&child) {
        ui_log(&format!(
            "daemon: parent-death guard failed ({error}); quit kills it explicitly"
        ));
    }
    track_user_daemon(child);
    Ok(())
}

/// Unprivileged systemd state probe (is-active / is-enabled). Read-only, so
/// it never prompts and is safe to call from the poll path.
#[cfg(target_os = "linux")]
fn systemctl_ok(verb: &str, unit: &str) -> bool {
    std::process::Command::new("systemctl")
        .arg(verb)
        .arg(unit)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .status()
        .map(|status| status.success())
        .unwrap_or(false)
}

/// True when the packaged unit file exists at all (enabled, disabled, or
/// failed — anything but absent). Read-only; gates the pkexec path so the
/// Start button never prompts for a password on machines without the
/// package installed.
#[cfg(target_os = "linux")]
fn systemctl_unit_present(unit: &str) -> bool {
    std::process::Command::new("systemctl")
        .arg("cat")
        .arg(format!("{unit}.service"))
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .status()
        .map(|status| status.success())
        .unwrap_or(false)
}

/// First-run guide marker (UI-local, next to ui.log).
fn guide_seen_path() -> PathBuf {
    data_dir().join("guide-seen.txt")
}

fn guide_seen() -> bool {
    guide_seen_path().exists()
}

fn mark_guide_seen() {
    let path = guide_seen_path();
    if let Some(parent) = path.parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    let _ = std::fs::write(&path, "seen\n");
}

/// Log level rank of one journal line (tracing's default format carries
/// the level token). Lines without a token (continuations) rank INFO so
/// multi-line messages stay attached to their first line.
fn log_line_rank(line: &str) -> i32 {
    let upper = line.to_ascii_uppercase();
    if upper.contains("ERROR") {
        3
    } else if upper.contains("WARN") {
        2
    } else if upper.contains("DEBUG") || upper.contains("TRACE") {
        0
    } else {
        1
    }
}

/// Concise-feed filter, Deskflow-style: the canvas shows only lines a
/// user needs to diagnose a connection — session/link lifecycle,
/// crossings, pairing, errors and warnings. Routine heartbeat chatter
/// (clipboard relay offers, poll ticks, presence leases, repaint
/// guards, scan summaries) is stripped at INFO rank; WARN/ERROR lines
/// always pass, whatever they say.
fn log_line_is_noise(rank: i32, line: &str) -> bool {
    if rank >= 2 {
        return false;
    }
    const NOISE: &[&str] = &[
        "clipboard relay",
        "poll:",
        "poll thread",
        "presence:",
        "presence lease",
        "repaint guard",
        "discovery:",
        "discovery sheet",
        "startup scan",
        "session: child inherits",
        "clipboard: watching",
    ];
    NOISE.iter().any(|needle| line.contains(needle))
}

/// Tail reader behind Settings > General > Logs (Deskflow-style): the
/// daemon journal, this UI's journal and the newest link journal,
/// concisely filtered (see `log_line_is_noise`), level-filtered
/// (0 all, 1 info+, 2 warn+, 3 error). Returns (canvas text, source
/// list for the caption).
fn read_log_tail(min_level: i32) -> (String, String) {
    fn tail_lines(path: &std::path::Path, keep: usize, min_level: i32, out: &mut String) {
        let Ok(text) = std::fs::read_to_string(path) else {
            return;
        };
        let lines: Vec<&str> = text.lines().collect();
        let from = lines.len().saturating_sub(keep);
        out.push_str(&format!("===== {} =====\n", path.display()));
        let mut shown = 0usize;
        for line in &lines[from..] {
            let rank = log_line_rank(line);
            if rank < min_level || log_line_is_noise(rank, line) {
                continue;
            }
            out.push_str(line);
            out.push('\n');
            shown += 1;
        }
        if shown == 0 {
            out.push_str("(no lines at this level)\n");
        }
        out.push('\n');
    }

    let data = data_dir();
    let mut text = String::new();
    let mut sources: Vec<String> = Vec::new();

    // Daemon journal: the machine service log on Windows; the systemd
    // journal on Linux (the service has no log file there).
    #[cfg(target_os = "windows")]
    {
        let daemon_log = PathBuf::from(r"C:\ProgramData\TheKVM\Logs\daemon.log");
        if daemon_log.exists() {
            sources.push(daemon_log.display().to_string());
            tail_lines(&daemon_log, 80, min_level, &mut text);
        }
    }
    #[cfg(target_os = "linux")]
    {
        sources.push("systemd journal | thekvmd.service".to_string());
        text.push_str("===== systemd journal | thekvmd.service (latest 300) =====\n");
        match std::process::Command::new("journalctl")
            .args([
                "-u",
                "thekvmd",
                "-n",
                "300",
                "--no-pager",
                "-o",
                "short-iso",
            ])
            .output()
        {
            Ok(output) if output.status.success() => {
                let body = String::from_utf8_lossy(&output.stdout);
                let mut shown = 0usize;
                for line in body.lines() {
                    let rank = log_line_rank(line);
                    if rank >= min_level && !log_line_is_noise(rank, line) {
                        text.push_str(line);
                        text.push('\n');
                        shown += 1;
                    }
                }
                if shown == 0 {
                    text.push_str("(no lines at this level)\n");
                }
            }
            Ok(output) => {
                text.push_str(&format!(
                    "(journalctl unavailable: {})\n",
                    String::from_utf8_lossy(&output.stderr).trim()
                ));
            }
            Err(error) => {
                text.push_str(&format!("(journalctl unavailable: {error})\n"));
            }
        }
        text.push('\n');
    }

    let ui_log = data.join("ui.log");
    if ui_log.exists() {
        sources.push(ui_log.display().to_string());
        tail_lines(&ui_log, 60, min_level, &mut text);
    }

    // Newest link journal (the supervised child's crossing records).
    let mut newest: Option<(std::time::SystemTime, PathBuf)> = None;
    if let Ok(entries) = std::fs::read_dir(&data) {
        for entry in entries.flatten() {
            let name = entry.file_name();
            let name = name.to_string_lossy();
            if name.starts_with("link-") && name.ends_with(".log") {
                let modified = entry
                    .metadata()
                    .and_then(|m| m.modified())
                    .unwrap_or(std::time::UNIX_EPOCH);
                let replace = newest.as_ref().is_none_or(|(at, _)| modified > *at);
                if replace {
                    newest = Some((modified, entry.path()));
                }
            }
        }
    }
    if let Some((_, link_log)) = &newest {
        sources.push(link_log.display().to_string());
        tail_lines(link_log, 120, min_level, &mut text);
    }

    if text.trim().is_empty() {
        text.push_str("No log files found yet. Start a connection and try Refresh.");
    }
    (text, sources.join("  |  "))
}

/// Open the user state dir (ui.log lives here) in the OS file manager.
/// Shared by the Settings button and the tray menu so both paths behave
/// identically.
fn open_log_folder() {
    let dir = data_dir();
    ui_log("log folder opened");
    #[cfg(target_os = "windows")]
    {
        let _ = std::process::Command::new("explorer.exe")
            .arg(dir)
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .spawn();
    }
    #[cfg(target_os = "linux")]
    {
        let _ = std::process::Command::new("xdg-open")
            .arg(dir)
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .spawn();
    }
}

/// UI-spawned user-session daemon, tracked so tray Quit can kill the whole
/// tree. The installed system service (thekvmd / TheKVM) is deliberately
/// NOT tracked here: Quit stops everything the APP started, never the
/// machine's service.
// Live-link state, tracked outside the UI thread so both the poll loop and
// the child-relay paths can publish it. link_live = any side verifiably
// carrying the link: our dial-back child verified, or a live inbound
// session with input, or our outbound drive active.
static SESSION_ACTIVE: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
static INBOUND_DRIVING: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
static OUTBOUND_DRIVING: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

fn link_live() -> bool {
    SESSION_ACTIVE.load(std::sync::atomic::Ordering::Relaxed)
        || INBOUND_DRIVING.load(std::sync::atomic::Ordering::Relaxed)
        || OUTBOUND_DRIVING.load(std::sync::atomic::Ordering::Relaxed)
}

// Complete-roster state (CON-03 / DEV-03): cached peer books + live link
// facts so the Connect roster and the Devices tab always render the one
// DEV-10 vocabulary (Live / Connecting / Idle / Discovered / Error) with
// Android peers marked for the yellow dot.
static SESSION_VERIFIED: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
static LINK_CONNECTING_UI: std::sync::atomic::AtomicBool =
    std::sync::atomic::AtomicBool::new(false);
static SESSION_PEER_ADDR: std::sync::OnceLock<std::sync::Mutex<Option<String>>> =
    std::sync::OnceLock::new();
/// One roster row: (display name, address, fingerprint, is-Android).
/// (name, address, fingerprint, is-android, pointer-speed fine, scroll-speed fine)
/// Speed values are hundredths: 20..=400 = 0.20x..=4.00x, 100 = 1.00x.
type RosterRows = Vec<(String, String, String, bool, u16, u16)>;
static ROSTER_PEERS: std::sync::OnceLock<std::sync::Mutex<RosterRows>> = std::sync::OnceLock::new();
static ROSTER_DISCOVERED: std::sync::OnceLock<std::sync::Mutex<RosterRows>> =
    std::sync::OnceLock::new();

fn roster_peers_slot() -> &'static std::sync::Mutex<RosterRows> {
    ROSTER_PEERS.get_or_init(|| std::sync::Mutex::new(Vec::new()))
}
fn roster_discovered_slot() -> &'static std::sync::Mutex<RosterRows> {
    ROSTER_DISCOVERED.get_or_init(|| std::sync::Mutex::new(Vec::new()))
}
fn set_session_peer_addr(addr: Option<String>) {
    let slot = SESSION_PEER_ADDR.get_or_init(|| std::sync::Mutex::new(None));
    if let Ok(mut guard) = slot.lock() {
        *guard = addr;
    }
}
fn session_peer_addr() -> Option<String> {
    let slot = SESSION_PEER_ADDR.get()?;
    let guard = slot.lock().ok()?;
    guard.clone()
}
/// Fingerprint of the currently linked peer, learned from the daemon's
/// Status sessions. The roster matches on this FIRST (identity is the
/// fingerprint; addresses heal and change under DHCP), falling back to
/// the dialed address string only when no fingerprint is known yet —
/// address-string equality alone flapped the roster to Idle mid-link
/// whenever the book address and the dialed address disagreed.
static SESSION_PEER_FP: std::sync::OnceLock<std::sync::Mutex<Option<String>>> =
    std::sync::OnceLock::new();
fn set_session_peer_fp(fp: Option<String>) {
    let slot = SESSION_PEER_FP.get_or_init(|| std::sync::Mutex::new(None));
    if let Ok(mut guard) = slot.lock() {
        *guard = fp;
    }
}
fn session_peer_fp() -> Option<String> {
    let slot = SESSION_PEER_FP.get()?;
    let guard = slot.lock().ok()?;
    guard.clone()
}

/// Active inbound-session endpoint addresses keyed by lowercase peer
/// fingerprint. The daemon's `Status.sessions` carries every live inbound
/// link (including the station-side half of a two-way link); each row needs
/// its own active address so multiple simultaneous peers never steal one
/// another's underline. Replaced as a whole on each status poll and cleared
/// on daemon offline / empty sessions.
static ACTIVE_SESSION_ADDRS: std::sync::OnceLock<
    Mutex<std::collections::HashMap<String, String>>,
> = std::sync::OnceLock::new();

fn active_session_addrs_slot() -> &'static Mutex<std::collections::HashMap<String, String>> {
    ACTIVE_SESSION_ADDRS.get_or_init(|| Mutex::new(std::collections::HashMap::new()))
}

/// Replace the active-session address map from one status snapshot. Returns
/// true when the map actually changed so callers can refresh models only on
/// real link/endpoint transitions.
fn replace_active_session_addrs(sessions: &[kvm_protocol::control::ActiveSession]) -> bool {
    let mut next = std::collections::HashMap::new();
    for session in sessions {
        let key = session.fingerprint_hex.trim().to_ascii_lowercase();
        let address = session.address.trim();
        if !key.is_empty() && !address.is_empty() {
            next.entry(key).or_insert_with(|| address.to_owned());
        }
    }
    if let Ok(mut slot) = active_session_addrs_slot().lock() {
        if *slot == next {
            return false;
        }
        *slot = next;
        true
    } else {
        false
    }
}

/// The address currently carrying the link for `fingerprint`, if known.
/// Status sessions are authoritative and handle multiple peers; the legacy
/// single-session fingerprint match remains as the fallback for outbound
/// children whose peer fingerprint was learned from the active session.
fn active_session_addr_for(fingerprint: &str) -> Option<String> {
    let key = fingerprint.trim().to_ascii_lowercase();
    if key.is_empty() {
        return None;
    }
    if let Some(address) = active_session_addrs_slot()
        .lock()
        .ok()
        .and_then(|slot| slot.get(&key).cloned())
    {
        if !address.trim().is_empty() {
            return Some(address);
        }
    }
    let session_fp = session_peer_fp()?;
    if session_fp.trim().is_empty() || !session_fp.trim().eq_ignore_ascii_case(&key) {
        return None;
    }
    session_peer_addr().filter(|address| !address.trim().is_empty())
}

/// Row-facing active endpoint lookup: the status-session map / legacy
/// fingerprint match first, then the dialed address when the peer is linked
/// by address alone (before any session fingerprint is known).
fn active_address_for_peer(fingerprint: &str, address: &str) -> Option<String> {
    if let Some(address) = active_session_addr_for(fingerprint) {
        return Some(address);
    }
    let linked_fp = session_peer_fp().unwrap_or_default();
    if !linked_fp.trim().is_empty() {
        return None;
    }
    let linked_addr = session_peer_addr()?;
    let linked_addr = linked_addr.trim();
    if linked_addr.is_empty() {
        return None;
    }
    address
        .split(" | ")
        .map(str::trim)
        .find(|part| part.eq_ignore_ascii_case(linked_addr))
        .map(str::to_owned)
}

/// Selection currently shown on the details card: (lowercase fingerprint,
/// merged display address). Refreshed on roster/link transitions so the
/// fallback row's active-address underline cannot go stale on disconnect.
static DETAILS_PEER_SELECTION: std::sync::OnceLock<Mutex<Option<(String, String)>>> =
    std::sync::OnceLock::new();

fn details_peer_selection_slot() -> &'static Mutex<Option<(String, String)>> {
    DETAILS_PEER_SELECTION.get_or_init(|| Mutex::new(None))
}

fn set_details_peer_selection(fingerprint: &str, address: &str) {
    if let Ok(mut slot) = details_peer_selection_slot().lock() {
        let key = fingerprint.trim().to_ascii_lowercase();
        if key.is_empty() && address.trim().is_empty() {
            *slot = None;
        } else {
            *slot = Some((key, address.trim().to_owned()));
        }
    }
}
fn set_roster_discovered(found: &[(String, String, String, bool, u16, u16)]) {
    if let Ok(mut guard) = roster_discovered_slot().lock() {
        *guard = found.to_vec();
    }
}
fn set_roster_peers(peers: &[(String, String, String, bool, u16, u16)]) {
    if let Ok(mut guard) = roster_peers_slot().lock() {
        *guard = peers.to_vec();
    }
}

/// Discovered addresses per peer fingerprint (lowercase fp -> ordered
/// `ip:port` strings), replaced as a whole by every LAN scan. One device
/// answering on LAN and Tailscale yields both addresses here; the roster
/// merges them with the book/session address into one `" | "` row.
static DISCOVERED_ADDRS: std::sync::OnceLock<
    std::sync::Mutex<std::collections::HashMap<String, Vec<String>>>,
> = std::sync::OnceLock::new();

fn discovered_addrs_slot(
) -> &'static std::sync::Mutex<std::collections::HashMap<String, Vec<String>>> {
    DISCOVERED_ADDRS.get_or_init(|| std::sync::Mutex::new(std::collections::HashMap::new()))
}

fn replace_discovered_addrs(map: std::collections::HashMap<String, Vec<String>>) {
    if let Ok(mut slot) = discovered_addrs_slot().lock() {
        *slot = map;
    }
}

fn discovered_addrs_for(fingerprint: &str) -> Vec<String> {
    let key = fingerprint.trim().to_ascii_lowercase();
    if key.is_empty() {
        return Vec::new();
    }
    discovered_addrs_slot()
        .lock()
        .ok()
        .and_then(|slot| slot.get(&key).cloned())
        .unwrap_or_default()
}

/// Merge a row's base address (book/session/dial string, possibly already
/// `" | "` joined) with discovered addresses for the same fingerprint,
/// ordered LAN first then Tailscale/CGNAT, deduped by host. Pure helper
/// for tests; `merged_display_address` adds the discovered map.
fn merge_addresses_for_display(base: &str, extra: &[String]) -> String {
    let mut all: Vec<String> = base
        .split(" | ")
        .map(str::trim)
        .filter(|part| !part.is_empty())
        .map(str::to_owned)
        .collect();
    all.extend(extra.iter().cloned());
    kvm_protocol::discovery::ordered_unique_addresses(all).join(" | ")
}

fn merged_display_address(fingerprint: &str, base: &str) -> String {
    let mut extra = discovered_addrs_for(fingerprint);
    // The live session's dialed/dial-back address can be the other network
    // (e.g. book says LAN, link came up over Tailscale): show both.
    if let Some(addr) = active_session_addr_for(fingerprint) {
        if !addr.trim().is_empty() {
            extra.push(addr);
        }
    }
    let merged = merge_addresses_for_display(base, &extra);
    if merged.is_empty() {
        base.to_owned()
    } else {
        merged
    }
}

/// Host part of a `host:port` address for active-address matching. Handles
/// bracketed IPv6 (`[fe80::1]:42110` -> `[fe80::1]`), keeps a bare IPv6
/// literal intact (more than one colon, no port), and strips the port from
/// one-colon IPv4/hostname endpoints.
fn address_host(address: &str) -> &str {
    let address = address.trim();
    if let Some(rest) = address.strip_prefix('[') {
        if let Some(end) = rest.find(']') {
            return &address[..end + 2];
        }
        return address;
    }
    if address.matches(':').count() == 1 {
        if let Some((host, _port)) = address.rsplit_once(':') {
            return host;
        }
    }
    address
}

/// Escape text so Slint's markdown parser renders it verbatim. CommonMark
/// lets a backslash escape every ASCII punctuation character; escaping all
/// of them also neutralises accidental emphasis, links, HTML tags, list
/// markers and entity references in hostnames/addresses.
fn escape_markdown_text(text: &str) -> String {
    let mut escaped = String::with_capacity(text.len());
    for ch in text.chars() {
        if ch.is_ascii_punctuation() {
            escaped.push('\\');
        }
        escaped.push(ch);
    }
    escaped
}

/// Markdown with the active endpoint underlined, or None when there is
/// nothing to highlight (no active endpoint, or the active endpoint does
/// not match any listed address; disconnected/unknown rows stay plain).
/// Connected single-address rows also underline their live endpoint so
/// every connected device shows the exact address in use. Matching prefers
/// an exact case-insensitive address match, then falls back to the host
/// part so a DHCP/port variation still underlines the endpoint the link
/// actually uses.
fn underlined_address_markup(joined: &str, active: Option<&str>) -> Option<String> {
    let active = active?.trim();
    if active.is_empty() {
        return None;
    }
    let parts: Vec<&str> = joined
        .split(" | ")
        .map(str::trim)
        .filter(|part| !part.is_empty())
        .collect();
    if parts.is_empty() {
        return None;
    }
    let active_host = address_host(active);
    let matched = parts
        .iter()
        .position(|part| part.eq_ignore_ascii_case(active))
        .or_else(|| {
            parts
                .iter()
                .position(|part| address_host(part).eq_ignore_ascii_case(active_host))
        })?;
    let mut markup = String::new();
    for (index, part) in parts.iter().enumerate() {
        if index > 0 {
            // Escaped pipe renders as the literal " | " separator.
            markup.push_str(" \\| ");
        }
        let escaped = escape_markdown_text(part);
        if index == matched {
            markup.push_str("<u>");
            markup.push_str(&escaped);
            markup.push_str("</u>");
        } else {
            markup.push_str(&escaped);
        }
    }
    Some(markup)
}

/// Build the styled-text property for one address row. Plain text when there
/// is no active endpoint to underline (including every disconnected row and
/// every malformed-markdown fallback); markdown only when a real highlight
/// was produced. An empty address keeps the historical em-dash placeholder.
fn address_styled_text(joined: &str, active: Option<&str>) -> slint::StyledText {
    if joined.trim().is_empty() {
        return slint::StyledText::from_plain_text("—");
    }
    match underlined_address_markup(joined, active) {
        Some(markup) => slint::StyledText::from_markdown(&markup)
            .unwrap_or_else(|_| slint::StyledText::from_plain_text(joined)),
        None => slint::StyledText::from_plain_text(joined),
    }
}

/// True when `fingerprint` (or, before any session fingerprint is known, the
/// exact endpoint) matches the linked peer described by the live globals.
/// Reused by the details fallback row so its underline follows link state.
fn peer_linked_now(fingerprint: &str, address: &str) -> bool {
    if !SESSION_VERIFIED.load(std::sync::atomic::Ordering::Relaxed) {
        return false;
    }
    let linked_fp = session_peer_fp().unwrap_or_default();
    let linked_addr = session_peer_addr().unwrap_or_default();
    if !linked_fp.trim().is_empty() {
        if fingerprint.trim().eq_ignore_ascii_case(linked_fp.trim()) {
            return true;
        }
    } else if !linked_addr.trim().is_empty()
        && address
            .split(" | ")
            .any(|part| part.trim().eq_ignore_ascii_case(linked_addr.trim()))
    {
        return true;
    }
    active_session_addrs_slot()
        .lock()
        .ok()
        .is_some_and(|slot| slot.contains_key(&fingerprint.trim().to_ascii_lowercase()))
}

/// Details-card address markup for the selection stored above, recomputed
/// whenever the roster refreshes so disconnects remove the underline and a
/// newly-live link adds it without requiring another details click.
fn details_peer_markup() -> Option<slint::StyledText> {
    let (fingerprint, address) = details_peer_selection_slot().lock().ok()?.clone()?;
    let active = if peer_linked_now(&fingerprint, &address) {
        active_address_for_peer(&fingerprint, &address)
    } else {
        None
    };
    Some(address_styled_text(&address, active.as_deref()))
}

/// This computer's display addresses `(joined "ip:port | ip:port",
/// primary "ip:port")`, ordered LAN first then Tailscale/CGNAT. The
/// default-route address (what `lan_address()` resolves) is pinned first
/// so the invite/QR keeps dialling the physical LAN even when the host
/// also has another private overlay interface.
fn local_display_addresses(port: u16) -> (String, String) {
    let route_primary = match kvm_protocol::invite::lan_address() {
        Some(std::net::IpAddr::V4(v4)) => Some(v4),
        _ => None,
    };
    let v4 = kvm_protocol::discovery::local_ipv4_addresses();
    let ips: Vec<std::net::IpAddr> = if v4.is_empty() {
        route_primary.iter().copied().map(std::net::IpAddr::V4).collect()
    } else {
        order_local_addresses(route_primary, v4)
            .into_iter()
            .map(std::net::IpAddr::V4)
            .collect()
    };
    let Some(first) = ips.first() else {
        return (String::new(), String::new());
    };
    let joined = ips
        .iter()
        .map(|ip| format!("{ip}:{port}"))
        .collect::<Vec<_>>()
        .join(" | ");
    (joined, format!("{first}:{port}"))
}

/// Pin the default-route address first (when it is one of ours), keeping
/// the discovery ordering (LAN, then Tailscale/CGNAT) for the rest. Pure
/// for tests.
fn order_local_addresses(
    primary: Option<std::net::Ipv4Addr>,
    addresses: Vec<std::net::Ipv4Addr>,
) -> Vec<std::net::Ipv4Addr> {
    let mut ordered = addresses;
    if let Some(primary) = primary {
        if let Some(index) = ordered.iter().position(|ip| *ip == primary) {
            let ip = ordered.remove(index);
            ordered.insert(0, ip);
        }
    }
    ordered
}

/// One DEV-10 state label for a roster row.
fn roster_state(
    linked: bool,
    verified: bool,
    connecting: bool,
    trusted: bool,
    android: bool,
) -> String {
    if android {
        if linked && verified {
            return "Android | Live".to_owned();
        }
        return "Android".to_owned();
    }
    if linked {
        if verified {
            "Live".to_owned()
        } else if connecting {
            "Connecting".to_owned()
        } else {
            "Idle".to_owned()
        }
    } else if connecting && !trusted {
        "Connecting".to_owned()
    } else if trusted {
        "Idle".to_owned()
    } else {
        "Discovered".to_owned()
    }
}

/// Rebuild the complete roster from the cached books + live link facts and
/// publish it to both the Connect overlay and the Devices tab.
fn refresh_roster(weak: &slint::Weak<AppWindow>) {
    let trusted = roster_peers_slot()
        .lock()
        .map(|g| g.clone())
        .unwrap_or_default();
    let discovered = roster_discovered_slot()
        .lock()
        .map(|g| g.clone())
        .unwrap_or_default();
    let linked_addr = session_peer_addr().unwrap_or_default();
    let linked_fp = session_peer_fp().unwrap_or_default();
    // Fingerprint-first identity: a peer is "the linked one" when its
    // fingerprint matches the session's, or (fallback, before any
    // daemon session has been seen) when its book address is the exact
    // string this conversation dialed/healed to.
    let is_linked = |addr: &String, fp: &String| -> bool {
        (!linked_fp.is_empty() && *fp == linked_fp)
            || (linked_fp.is_empty() && !linked_addr.is_empty() && *addr == linked_addr)
    };
    let verified = SESSION_VERIFIED.load(std::sync::atomic::Ordering::Relaxed);
    let connecting = LINK_CONNECTING_UI.load(std::sync::atomic::Ordering::Relaxed)
        || (SESSION_ACTIVE.load(std::sync::atomic::Ordering::Relaxed) && !verified);
    let mut names: Vec<String> = Vec::new();
    let mut addresses: Vec<String> = Vec::new();
    let mut states: Vec<String> = Vec::new();
    let mut fps: Vec<String> = Vec::new();
    for (name, addr, fp, android, ..) in &trusted {
        let linked = is_linked(addr, fp);
        names.push(name.clone());
        addresses.push(merged_display_address(fp, addr));
        states.push(roster_state(linked, verified, connecting, true, *android));
        fps.push(fp.clone());
    }
    for (label, addr, fp, android, ..) in &discovered {
        if trusted.iter().any(|(_, a, f, ..)| a == addr || f == fp) {
            continue;
        }
        let name = label.split(" | ").next().unwrap_or(label).trim().to_owned();
        let linked = is_linked(addr, fp);
        names.push(name);
        addresses.push(merged_display_address(fp, addr));
        states.push(roster_state(linked, verified, connecting, false, *android));
        fps.push(fp.clone());
    }
    let android_live = states.iter().filter(|s| *s == "Android | Live").count() as i32;
    // Connect lists ONLY connected devices: live desktop peers (with
    // their Ctrl+Shift number: This computer = 0, peers = 1, 2, … in
    // trusted order) and live Android controllers, computed here
    // where trust + link state meet.
    let connected_peers: Vec<ConnectedPeer> = trusted
        .iter()
        .enumerate()
        .filter(|(_, (_, addr, fp, android, ..))| !*android && verified && is_linked(addr, fp))
        .map(|(index, (name, addr, fp, ..))| {
            let joined = merged_display_address(fp, addr);
            let active = active_address_for_peer(fp, &joined);
            ConnectedPeer {
                name: SharedString::from(name.clone()),
                address: SharedString::from(joined.clone()),
                address_markup: address_styled_text(&joined, active.as_deref()),
                number: (index + 1) as i32,
                fingerprint: SharedString::from(fp.clone()),
                driving: OUTBOUND_DRIVING.load(std::sync::atomic::Ordering::Relaxed)
                    && is_linked(addr, fp),
            }
        })
        .collect();
    // Android controllers: unnumbered dash rows of "name – address"
    // (the Slint row appends the "Android controller" label).
    let connected_androids: Vec<SharedString> = names
        .iter()
        .zip(addresses.iter())
        .zip(states.iter())
        .filter(|(_, state)| *state == "Android | Live")
        .map(|((name, addr), _)| SharedString::from(format!("{name} – {addr}")))
        .collect();
    // Same rows as the Settings list, but with the live-link flag the
    // allowed-connection green dot reads. Rebuilt only on roster/link
    // changes (see the call sites), never per frame.
    let trusted_models: Vec<TrustedPeer> = trusted
        .iter()
        .map(|(name, addr, fp, android, pointer, scroll)| {
            let joined = merged_display_address(fp, addr);
            let connected = verified && is_linked(addr, fp);
            // Underline only on a live verified row; disconnected rows stay
            // plain text no matter which address was last dialed.
            let active = if connected {
                active_address_for_peer(fp, &joined)
            } else {
                None
            };
            TrustedPeer {
                name: SharedString::from(name.clone()),
                address: SharedString::from(joined.clone()),
                address_markup: address_styled_text(&joined, active.as_deref()),
                fingerprint: SharedString::from(fp.clone()),
                is_android: *android,
                connected,
                // The cursor light: bullseye only while driving THIS peer now.
                active: OUTBOUND_DRIVING.load(std::sync::atomic::Ordering::Relaxed)
                    && is_linked(addr, fp),
                pointer_speed: f32::from(*pointer) / 100.0,
                scroll_speed: f32::from(*scroll) / 100.0,
            }
        })
        .collect();
    let details_markup = details_peer_markup();
    let _ = slint::invoke_from_event_loop({
        let weak = weak.clone();
        move || {
            if let Some(ui) = weak.upgrade() {
                ui.set_android_live_count(android_live);
                ui.set_connected_peers(ModelRc::new(VecModel::from(connected_peers)));
                ui.set_connected_androids(ModelRc::new(VecModel::from(connected_androids)));
                ui.set_trusted_peers(ModelRc::new(VecModel::from(trusted_models)));
                if let Some(markup) = details_markup {
                    ui.set_details_peer_address_markup(markup);
                }
                // ModelRc is built on the UI thread (Rc is not Send).
                let to_model = |values: Vec<String>| -> slint::ModelRc<slint::SharedString> {
                    slint::ModelRc::new(slint::VecModel::from(
                        values
                            .into_iter()
                            .map(slint::SharedString::from)
                            .collect::<Vec<_>>(),
                    ))
                };
                ui.set_roster_names(to_model(names));
                ui.set_roster_addresses(to_model(addresses));
                ui.set_roster_states(to_model(states));
                ui.set_roster_fingerprints(to_model(fps));
            }
        }
    });
}

static USER_DAEMON: std::sync::OnceLock<std::sync::Mutex<Option<std::process::Child>>> =
    std::sync::OnceLock::new();

// One LAN scan at a time: the poll timer no longer blocks on discovery, but
// nothing stops two scans from stacking on top of each other if the LAN is
// slow — so the scan is guarded. Without the guard, a dead link could spawn
// a scan every 20s forever and saturate the interface.
static SCAN_IN_FLIGHT: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
/// Bumped on every `store_discovered` publish; progressive-reveal steps
/// carry the generation they were spawned with and abort when a newer
/// publish supersedes them (see `store_discovered`).
static DISCOVERY_GEN: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
fn scan_in_flight() -> bool {
    SCAN_IN_FLIGHT.load(std::sync::atomic::Ordering::Acquire)
}
fn set_scan_in_flight(value: bool) {
    SCAN_IN_FLIGHT.store(value, std::sync::atomic::Ordering::Release);
}
/// Remember a UI-spawned user daemon, replacing a dead previous one. A
/// live previous daemon means control should have worked and this spawn
/// is redundant — but a second user daemon fights over the port, so the
/// newcomer is dropped and the tracked one kept.
fn track_user_daemon(child: std::process::Child) {
    let slot = USER_DAEMON.get_or_init(|| std::sync::Mutex::new(None));
    if let Ok(mut guard) = slot.lock() {
        if let Some(previous) = guard.as_mut() {
            if previous.try_wait().ok().flatten().is_none() {
                // Dropping the Child handle alone would orphan the second
                // daemon (it keeps running, fighting over the port and
                // doubling pipe instances): kill the newcomer explicitly.
                let mut newcomer = child;
                let _ = newcomer.kill();
                let _ = newcomer.try_wait();
                return;
            }
        }
        *guard = Some(child);
    }
}

/// Kill the UI-spawned user daemon, if any. Never touches the system
/// service. Best effort: Quit must exit even if the kill fails.
fn kill_user_daemon() {
    if let Some(slot) = USER_DAEMON.get() {
        if let Ok(mut guard) = slot.lock() {
            if let Some(mut child) = guard.take() {
                ui_log("tray quit: stopping the UI-spawned user daemon");
                let _ = child.kill();
                let _ = child.try_wait();
            }
        }
    }
}

/// Tray Quit: fully terminate the app. Ends the outbound link and every
/// live inbound link in one daemon call each (ban + session drop + peer
/// courtesy, so their side drops too), kills the supervised child, kills
/// the UI-spawned user daemon, and exits. The installed system service
/// keeps running — it belongs to the machine, not the app. Runs on the
/// tray watcher thread; nothing here touches the UI.
fn quit_full_terminate(session: &Arc<Mutex<Option<Session>>>) {
    ui_log("tray quit: terminating the app fully");
    let outbound = session.lock().ok().and_then(|slot| {
        slot.as_ref()
            .map(|session| (session.address.clone(), session.link_id))
    });
    // End every outbound link this app started, then ask this machine's
    // daemon to stop its background service with it. Quit means the whole
    // stack goes down: both sides drop the link, the port closes, nothing
    // on this machine can drive or be driven until the service is started
    // again. Best-effort: a daemon that is already gone must not block the
    // exit.
    if let Some((address, link_id)) = outbound {
        // Same bilateral hang-up as Disconnect, before the child dies so
        // an in-flight redial is already rejected when the child stops.
        let fingerprint = fingerprint_for_address(&data_dir(), &address);
        disconnect_link(fingerprint.as_deref(), Some(&address), link_id);
    }
    if let Some(mut session) = session.lock().ok().and_then(|mut slot| slot.take()) {
        let _ = session.child.kill();
        let _ = session.child.try_wait();
    }
    // Hang up links we never dialed (same bilateral rule as Disconnect).
    if let Ok(ControlResponse::Status(status)) = control_request(ControlRequest::Status) {
        for link in &status.sessions {
            disconnect_link(
                Some(&link.fingerprint_hex),
                Some(&link.address),
                link.link_id,
            );
        }
    }
    // The installed system service is NOT stopped here: it belongs to the
    // machine, not the app. It must survive for pre-login (greeter/lock
    // screen) control at the next boot and so the next UI launch finds it
    // running. An earlier version stopped *and disabled* it on every tray
    // Quit, which left the service Disabled, the UI permanently "offline",
    // and pre-login control dead until a manual repair. Quit ends this
    // app's links and UI-spawned helpers only.
    ui_log("tray quit: background service left running (machine service)");
    kill_user_daemon();
    ui_log("tray quit: exit");
    std::process::exit(0);
}

/// Append a timestamped line to the UI log beside the user state. The UI
/// never shows a console, so this file is the ground truth when something
/// looks dead: every poll failure, role change, and session event lands
/// here with a reason instead of failing silently on screen.
fn ui_log(message: &str) {
    use std::io::Write as _;
    let dir = data_dir();
    let _ = std::fs::create_dir_all(&dir);
    // Rotate past 1MB so a storm of identical poll failures cannot fill the
    // disk over weeks (ui.log is the first thing to bloat on a wedged link).
    if let Ok(meta) = std::fs::metadata(dir.join("ui.log")) {
        if meta.len() > 1024 * 1024 {
            let _ = std::fs::remove_file(dir.join("ui.log"));
        }
    }
    if let Ok(mut file) = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(dir.join("ui.log"))
    {
        let millis = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default()
            .as_millis();
        let _ = writeln!(file, "{millis}\t{message}");
    }
}

/// Grant the headless system daemon access to this session's X server so
/// its receiver can place entry warps exactly (see receiver warp). Runs
/// once at UI startup, localhost-only (`+SI:localuser:thekvm` touches no
/// network ACL), best effort with a journal line either way.
#[cfg(target_os = "linux")]
fn grant_daemon_x_access() {
    match std::process::Command::new("xhost")
        .arg("+SI:localuser:thekvm")
        .output()
    {
        Ok(output) if output.status.success() => {
            ui_log("x11: granted the system daemon access to this session for entry warps and lock-state detection");
        }
        Ok(output) => {
            ui_log(&format!(
                "x11: daemon X grant refused ({}); entries land unplaced",
                String::from_utf8_lossy(&output.stderr).trim()
            ));
        }
        Err(error) => {
            ui_log(&format!(
                "x11: xhost unavailable ({error}); entries land unplaced"
            ));
        }
    }
}

/// Interface enumeration / default-route probing can block for a while on a
/// slow or newly waking network adapter; never run it on the UI/first-paint
/// thread and never stack overlapping probes.
static LOCAL_ADDRESS_IN_FLIGHT: std::sync::atomic::AtomicBool =
    std::sync::atomic::AtomicBool::new(false);

fn set_local_address_direct(weak: &slint::Weak<AppWindow>) {
    if LOCAL_ADDRESS_IN_FLIGHT
        .compare_exchange(
            false,
            true,
            std::sync::atomic::Ordering::AcqRel,
            std::sync::atomic::Ordering::Acquire,
        )
        .is_err()
    {
        return;
    }
    let weak = weak.clone();
    let spawned = std::thread::Builder::new()
        .name("thekvm-local-address".into())
        .spawn(move || {
            let (display, _) = local_display_addresses(kvm_protocol::DEFAULT_PORT);
            LOCAL_ADDRESS_IN_FLIGHT.store(false, std::sync::atomic::Ordering::Release);
            let address = SharedString::from(display);
            let _ = slint::invoke_from_event_loop(move || {
                if let Some(ui) = weak.upgrade() {
                    ui.set_local_address(address);
                }
            });
        });
    if let Err(error) = spawned {
        LOCAL_ADDRESS_IN_FLIGHT.store(false, std::sync::atomic::Ordering::Release);
        ui_log(&format!(
            "local address: worker thread failed to spawn ({error})"
        ));
    }
}
/// Monotonic ids for code checks; see PendingPair.generation.
static PAIRING_GENERATION: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

/// Last incoming-pairing count already logged; the poll logs arrivals and
/// clears, so "UI knew but didn't show" vs "UI never knew" is always
/// answerable from ui.log alone.
static LAST_INCOMING_COUNT: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);

/// Whether the poll has ever completed a Status round-trip. First success is
/// logged once with the station-code state, so a healthy-but-silent poll is
/// distinguishable from a dead one in ui.log alone.
static POLL_FIRST_OK: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// When the poll may attempt the next auto reconnect (epoch ms). The poll
/// ticks ~1 Hz but the redial after a dead link only fires after this
/// cooldown; the backoff doubles the wait after repeated failures. A peer
/// that silently died (restart, crashed session) is picked up by the poll
/// itself instead of sitting "Not connected" forever.
static AUTOLINK_RETRY_AT_MS: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

/// Consecutive auto reconnect attempts; successful redial resets to 0.
static AUTOLINK_RETRY_ATTEMPTS: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);
const AUTOLINK_RETRY_INITIAL_MS: u64 = 2_000;
const AUTOLINK_RETRY_BACKOFF_MS: u64 = 60_000;
static LAST_INCOMING_LINK_COUNT: std::sync::atomic::AtomicUsize =
    std::sync::atomic::AtomicUsize::new(0);

/// Whether the user-socket fallback warning fired already. Talking to a
/// user-session daemon instead of the system service splits identity and
/// peer books (ceremony in one, sessions in the other) — the classic
/// half-paired Mint. Loud once, then quiet.
#[cfg(unix)]
static CONTROL_FALLBACK_WARNED: std::sync::atomic::AtomicBool =
    std::sync::atomic::AtomicBool::new(false);

/// One shared runtime for every background call (control pipe, pairing
/// preview dials, LAN scans). Creating a fresh Tokio runtime per request
/// churns threads and turns a failed creation into an untraceable call
/// failure; a single long-lived runtime removes that entire class.
fn runtime() -> &'static tokio::runtime::Runtime {
    static RUNTIME: std::sync::OnceLock<tokio::runtime::Runtime> = std::sync::OnceLock::new();
    RUNTIME.get_or_init(|| tokio::runtime::Runtime::new().expect("start UI background runtime"))
}

/// Ban one link epoch in the local daemon (Disconnect path): afterwards a
/// stale redial carrying the epoch is rejected instead of resurrecting the
/// dead link. Best effort and quiet on failure — the child teardown already
/// ended our side; a missed ban only risks one rejected redial round-trip.
fn end_link(link_id: u64) {
    match control_request(ControlRequest::EndLink { link_id }) {
        Ok(ControlResponse::LinkEnded { .. }) => ui_log(&format!("link: banned epoch {link_id}")),
        Ok(other) => ui_log(&format!("link: end link unexpected: {other:?}")),
        Err(error) => ui_log(&format!("link: end link failed: {error:#}")),
    }
}

/// Deliver our Disconnect to the peer's daemon (settings-change path): the
/// peer bans the epoch and drops sessions too. The address override skips
/// the peer-book lookup, which can miss when the book holds a stale entry.
/// Best effort and quiet on failure — local teardown already ended our
/// side; an unreachable peer learns nothing and needs nothing.
fn notify_peer_ended(fingerprint_hex: &str, address: Option<&str>, link_id: Option<u64>) {
    match control_request(ControlRequest::NotifyPeerEnded {
        fingerprint_hex: fingerprint_hex.to_owned(),
        link_id,
        address: address.map(str::to_owned),
    }) {
        Ok(ControlResponse::PeerNotified { .. }) => ui_log(&format!(
            "link: peer notified of disconnect ({fingerprint_hex})"
        )),
        Ok(other) => ui_log(&format!("link: peer notify unexpected: {other:?}")),
        Err(error) => ui_log(&format!("link: peer notify failed: {error:#}")),
    }
}

/// Open one control connection to the local daemon: the privileged system
/// service first, then a user-session daemon's socket (the no-system-service
/// case). Both attempts are bounded: a wedged endpoint must fail loudly
/// instead of freezing the caller forever with zero log evidence.
#[cfg(unix)]
async fn open_control_stream() -> Result<tokio::net::UnixStream> {
    let system = control_data_dir().join("control.sock");
    let system_attempt = tokio::time::timeout(
        std::time::Duration::from_secs(3),
        tokio::net::UnixStream::connect(&system),
    )
    .await;
    match system_attempt {
        Ok(Ok(stream)) => Ok(stream),
        system_outcome => {
            let user = data_dir().join("control.sock");
            let user_attempt = if user != system {
                tokio::time::timeout(
                    std::time::Duration::from_secs(3),
                    tokio::net::UnixStream::connect(&user),
                )
                .await
                .ok()
            } else {
                None
            };
            match user_attempt {
                Some(Ok(stream)) => {
                    // System service unreachable, user daemon answering:
                    // every mode/pin/identity call from here lands in the
                    // WRONG book. Say so once — the fix is group
                    // membership + relogin, not another pairing attempt.
                    if !CONTROL_FALLBACK_WARNED.swap(true, std::sync::atomic::Ordering::SeqCst) {
                        ui_log("control: system service unreachable, using user-session daemon | pairing/mode changes may land in the wrong book; add this user to the 'thekvm' group and log back in");
                    }
                    Ok(stream)
                }
                _ => Err(match system_outcome {
                    Ok(Err(error)) => {
                        anyhow::Error::new(error).context("connect daemon control socket")
                    }
                    Err(_) => {
                        anyhow::anyhow!("connect daemon control socket timed out after 3s")
                    }
                    Ok(Ok(_)) => anyhow::anyhow!("unreachable control socket branch"),
                }),
            }
        }
    }
}

/// Windows counterpart of the Unix resolver. The synchronous pipe open
/// blocks indefinitely when no server instance is currently accepting, so
/// it runs on the pool and gives up after 3 seconds. ERROR_PIPE_BUSY (231)
/// means the daemon is between accepts — a parked long-poll or a burst of
/// callers — so it is retried briefly instead of surfacing as a failure.
#[cfg(target_os = "windows")]
async fn open_control_stream() -> Result<tokio::net::windows::named_pipe::NamedPipeClient> {
    const ERROR_PIPE_BUSY: i32 = 231;
    let pipe = kvm_protocol::control::windows_control_pipe();
    let opened = tokio::task::spawn_blocking(move || {
        // Busy means the daemon is between accepts or its instances are
        // momentarily all connected; workers create the next instance in
        // milliseconds, so a few seconds of retry absorbs real contention
        // (long-uptime pile-ups) instead of surfacing 231 as a failure.
        // Bounded by the surrounding 3s open timeout either way.
        let deadline = std::time::Instant::now() + std::time::Duration::from_millis(2_500);
        loop {
            match tokio::net::windows::named_pipe::ClientOptions::new().open(&pipe) {
                Err(error)
                    if error.raw_os_error() == Some(ERROR_PIPE_BUSY)
                        && std::time::Instant::now() < deadline =>
                {
                    std::thread::sleep(std::time::Duration::from_millis(10));
                }
                outcome => return outcome,
            }
        }
    });
    match tokio::time::timeout(std::time::Duration::from_secs(3), opened).await {
        Ok(Ok(Ok(stream))) => Ok(stream),
        Ok(Ok(Err(error))) => Err(anyhow::Error::new(error).context("connect daemon control pipe")),
        Ok(Err(join_error)) => Err(anyhow::anyhow!("control pipe opener failed: {join_error}")),
        Err(_) => Err(anyhow::anyhow!(
            "control pipe open timed out after 3s (daemon not accepting)"
        )),
    }
}

#[cfg(not(any(unix, target_os = "windows")))]
async fn open_control_stream() -> Result<tokio::io::DuplexStream> {
    anyhow::bail!("local daemon control is not available on this operating system");
}

fn control_request(request: ControlRequest) -> Result<ControlResponse> {
    runtime().block_on(async move {
        let mut stream = open_control_stream().await?;
        write_request(&mut stream, &request).await?;
        // End-to-end timeout, not just on the pipe open: a wedged-but-
        // connected daemon must surface as a failure (and drive the poll's
        // backoff) instead of hanging the UI thread forever.
        let response = tokio::time::timeout(
            std::time::Duration::from_secs(10),
            read_response(&mut stream),
        )
        .await
        .map_err(|_| anyhow::anyhow!("daemon control response timed out after 10s"))?
        .context("daemon closed control connection")?
        .context("daemon closed control connection before answering")?;
        Ok(response)
    })
}

/// How often the desktop app refreshes its daemon presence lease. Must stay
/// well under the daemon's presence TTL (12s) so a healthy app is never
/// mistaken for a closed one.
const PRESENCE_PING_INTERVAL: std::time::Duration = std::time::Duration::from_secs(2);

/// Hold a daemon-side "the app is here" lease for this process's whole
/// life. While the lease is fresh the daemon advertises this machine on the
/// LAN and accepts new incoming links; when the app exits or is killed the
/// connection closes (or the pings stop) and the daemon hangs up every
/// inbound session and disappears from other computers' device lists.
/// Runs on a dedicated thread; reconnects quietly after daemon restarts.
fn spawn_presence_heartbeat() {
    std::thread::Builder::new()
        .name("thekvm-presence".into())
        .spawn(|| {
            let runtime = runtime();
            let mut reported = false;
            loop {
                if let Err(error) = runtime.block_on(hold_presence_lease(&mut reported)) {
                    if !reported {
                        ui_log(&format!(
                            "presence: daemon lease unavailable ({error:#}); retrying quietly"
                        ));
                        reported = true;
                    }
                    std::thread::sleep(std::time::Duration::from_secs(2));
                }
            }
        })
        .ok();
}

async fn hold_presence_lease(reported: &mut bool) -> Result<()> {
    let mut stream = open_control_stream().await?;
    write_request(&mut stream, &ControlRequest::PresenceLease).await?;
    match read_response(&mut stream).await? {
        Some(ControlResponse::Applied { .. }) => {}
        other => anyhow::bail!("daemon refused the presence lease: {other:?}"),
    }
    ui_log("presence: daemon lease held; this computer is discoverable and accepts links");
    *reported = false;
    loop {
        tokio::time::sleep(PRESENCE_PING_INTERVAL).await;
        write_request(&mut stream, &ControlRequest::PresencePing).await?;
        match read_response(&mut stream).await? {
            Some(ControlResponse::Applied { .. }) => {}
            Some(ControlResponse::Error { message }) => {
                anyhow::bail!("presence lease rejected: {message}")
            }
            other => anyhow::bail!("presence ping closed: {other:?}"),
        }
    }
}

/// End one whole link with a single daemon call: ban the epoch, drop live
/// inbound sessions from the peer, revoke its link approvals, forget its
/// recent-inbound row, and deliver our Disconnect to the peer (the daemon
/// does the peer courtesy in the background, so an unreachable peer never
/// delays the UI). Replaces the old EndLink + DropSession +
/// NotifyPeerEnded orchestration, which raced itself and opened a fresh
/// control connection per step.
fn disconnect_link(
    fingerprint_hex: Option<&str>,
    address: Option<&str>,
    link_id: Option<u64>,
) -> bool {
    match control_request(ControlRequest::DisconnectLink {
        fingerprint_hex: fingerprint_hex.map(str::to_owned),
        address: address.map(str::to_owned),
        link_id,
    }) {
        Ok(ControlResponse::Disconnected { .. }) => {
            ui_log(&format!(
                "link: ended (fingerprint={} address={} epoch={link_id:?})",
                fingerprint_hex.unwrap_or("-"),
                address.unwrap_or("-"),
            ));
            true
        }
        Ok(other) => {
            ui_log(&format!("link: disconnect unexpected: {other:?}"));
            false
        }
        Err(error) => {
            ui_log(&format!("link: disconnect failed: {error:#}"));
            false
        }
    }
}

/// The daemon-owned identity for pairing and sessions (one face per
/// machine). Controller children inherit it via --identity-stdin, so the
/// ceremony must present it too: pairing with the interactive user's
/// files while sessions present the daemon's pinned a SECOND fingerprint
/// for the same computer, the ghost-retire pass unpinned the pairing
/// face after every session, and every reconnect re-ran the full code
/// ceremony (or wedged on it). Falls back to the user files when the
/// daemon is unreachable (same as sessions do).
fn pairing_identity(dir: &std::path::Path) -> Result<Identity> {
    match control_request(ControlRequest::ExportIdentity) {
        Ok(ControlResponse::Identity {
            cert_der_hex,
            key_der_hex,
        }) => match (decode_hex(&cert_der_hex), decode_hex(&key_der_hex)) {
            (Some(cert_der), Some(key_der)) => match Identity::from_der(cert_der, key_der) {
                Ok(identity) => {
                    ui_log("pairing: presenting the daemon identity (one face per machine)");
                    return Ok(identity);
                }
                Err(error) => ui_log(&format!(
                    "pairing: daemon identity unusable ({error:#}); pairing with local files"
                )),
            },
            _ => ui_log("pairing: daemon identity undecodable; pairing with local files"),
        },
        Ok(other) => ui_log(&format!(
            "pairing: daemon identity unavailable ({other:?}); pairing with local files"
        )),
        Err(error) => ui_log(&format!(
            "pairing: daemon identity unavailable ({error:#}); pairing with local files"
        )),
    }
    Identity::load_or_create(dir).map_err(|error| anyhow::anyhow!("pairing identity: {error:#}"))
}

/// Strict hex decode for exported identity material. None on any defect.
fn decode_hex(value: &str) -> Option<Vec<u8>> {
    let value = value.trim();
    if value.is_empty() || !value.len().is_multiple_of(2) {
        return None;
    }
    let mut bytes = Vec::with_capacity(value.len() / 2);
    for index in (0..value.len()).step_by(2) {
        bytes.push(u8::from_str_radix(&value[index..index + 2], 16).ok()?);
    }
    Some(bytes)
}

/// Preview-dial the peer with the pairing identity (the daemon identity
/// when reachable — the same fingerprint controller sessions present),
/// returning its fingerprint, advertised name, and the ceremony code.
/// The receiver shows the identical code for the dialing fingerprint
/// because verification_code() is order independent.
fn pair_prepare(
    address: &str,
    dir: &std::path::Path,
    node_name: &str,
    pairing_code: Option<String>,
) -> Result<PendingPair> {
    let identity = pairing_identity(dir)?;
    let address = normalize_addr(address)?;
    let generation = PAIRING_GENERATION.fetch_add(1, std::sync::atomic::Ordering::Relaxed) + 1;
    let runtime = runtime();
    runtime.block_on(async move {
        let endpoint = transport::make_client_endpoint(&identity)?;
        // Every network wait here is bounded. Unbounded waits used to leave
        // the UI stuck on "Contacting…" forever (blackholed UDP from a
        // wrong IP, AP isolation, or a firewall) with zero evidence about
        // which stage died. Now each stage fails loudly with its remedy.
        let conn = tokio::time::timeout(
            std::time::Duration::from_secs(10),
            endpoint.connect(address, "thekvm")?,
        )
        .await
        .map_err(|_| {
            anyhow::anyhow!(
                "no answer from {address} after 10s | check the typed IP and that both computers share the same network"
            )
        })?
        .with_context(|| format!("connect to {address}"))?;
        let peer_fingerprint = peer_fingerprint(&conn)?;
        let (mut send, mut recv) = tokio::time::timeout(
            std::time::Duration::from_secs(10),
            conn.open_bi(),
        )
        .await
        .map_err(|_| {
            anyhow::anyhow!(
                "{address} connected but opened no pairing stream (10s) | update TheKVM on both computers"
            )
        })?
        .with_context(|| format!("open pairing stream to {address}"))?;
        write_frame(
            &mut send,
            &WireMessage::PairRequest {
                node_name: node_name.to_owned(),
                fingerprint_hex: identity.fingerprint_hex(),
                client_kind: kvm_core::ClientKind::Desktop,
                pairing_code: pairing_code
                    .as_deref()
                    .map(str::trim)
                    .filter(|code| !code.is_empty())
                    .map(str::to_owned),
            },
        )
        .await?;
        let challenge = tokio::time::timeout(
            std::time::Duration::from_secs(10),
            read_frame(&mut recv),
        )
        .await
        .map_err(|_| {
            anyhow::anyhow!(
                "{address} is not answering pairing (10s) | look at its app window for the incoming request"
            )
        })?
        .with_context(|| format!("read pairing answer from {address}"))?
        .context("peer closed pairing stream")?;
        let (peer_node_name, challenged_fingerprint, station_pre_approved) = match challenge {
            WireMessage::PairChallenge {
                node_name,
                fingerprint_hex,
                pre_approved,
                ..
            } => (node_name, fingerprint_hex, pre_approved),
            WireMessage::Reject { reason } => anyhow::bail!("peer rejected pairing: {reason}"),
            other => anyhow::bail!("unexpected pairing response: {other:?}"),
        };
        if challenged_fingerprint != peer_fingerprint {
            anyhow::bail!("peer fingerprint changed during pairing")
        }
        let verification_code =
            kvm_protocol::pairing::verification_code(&identity.fingerprint_hex(), &peer_fingerprint);
        let typed_code_sent =
            pairing_code.as_deref().is_some_and(|code| !code.trim().is_empty());
        if typed_code_sent {
            ui_log("pairing: typed station code sent with the request");
        }
        if station_pre_approved {
            ui_log("pairing: station pre-approved via typed code; no compare screen will show");
        }
        Ok(PendingPair {
            verification_code,
            peer_fingerprint,
            peer_node_name,
            address: address.to_string(),
            pairing: Some(PairingChannel {
                connection: conn,
                send,
                recv,
            }),
            generation,
            station_pre_approved,
            typed_code_sent,
        })
    })
}

/// Mirror UI choices into the USER config file so the supervised
/// controller session (which reads the user directory, not the privileged
/// daemon state) dials with the right name, mode, and capabilities.
/// Best effort: the daemon-side SetConfig result is authoritative for the
/// user-visible status.
#[allow(clippy::too_many_arguments)]
fn mirror_user_config(
    device_name: &str,
    mode: Mode,
    allow_lock_screen: bool,
    clipboard_enabled: bool,
    clipboard_max_mb: Option<u32>,
    layout: Option<kvm_core::Layout>,
    edge_mode: Option<EdgeMode>,
    transport: Option<TransportProtocol>,
    reverse_scroll: Option<bool>,
    auto_discover: Option<bool>,
    double_edge_style: Option<kvm_core::DoubleEdgeStyle>,
    manual_control: Option<bool>,
) {
    let path = data_dir().join("config.json");
    let mut config = kvm_core::Config::load(&path).unwrap_or_default();
    if !device_name.trim().is_empty() {
        config.device_name = device_name.trim().to_owned();
    }
    config.mode = mode;
    config.allow_lock_screen_control = allow_lock_screen;
    config.allow_prelogin_auto_connect = allow_lock_screen;
    config.clipboard_enabled = clipboard_enabled;
    // Same preserve rule as layout/edge: only an explicit Settings save
    // writes the cap, so role/edge/arrange presses can never reset it.
    if let Some(max_mb) = clipboard_max_mb {
        config.clipboard_max_mb = max_mb;
    }
    // Preserve `auto_connect_address` unless `mode` is `ClientOnly` so
    // role/edge/arrangement/scroll changes never wipe the startup auto-connect
    // peer in the user config.
    if mode == Mode::ClientOnly {
        config.auto_connect_address = None;
    }
    // A supplied layout replaces the user's topology (arrangement UI,
    // auto-layout); omission preserves whatever is there so role presses
    // can never wipe the screen arrangement. Same rule for the edge
    // discipline and transport: only an explicit toggle writes them.
    if let Some(layout) = layout {
        config.layout = layout;
    }
    if let Some(edge_mode) = edge_mode {
        config.edge_mode = edge_mode;
    }
    if let Some(transport) = transport {
        config.transport = transport;
    }
    if let Some(reverse) = reverse_scroll {
        config.reverse_scroll = reverse;
    }
    if let Some(discover) = auto_discover {
        config.auto_discover = discover;
    }
    if let Some(style) = double_edge_style {
        config.double_edge_style = style;
    }
    if let Some(manual) = manual_control {
        config.manual_control_enabled = manual;
    }
    let _ = config.save(&path);
}

fn set_session(weak: &slint::Weak<AppWindow>, address: Option<String>) {
    SESSION_ACTIVE.store(address.is_some(), std::sync::atomic::Ordering::Relaxed);
    SESSION_VERIFIED.store(address.is_some(), std::sync::atomic::Ordering::Relaxed);
    LINK_CONNECTING_UI.store(false, std::sync::atomic::Ordering::Relaxed);
    // A link transition is never a driving handoff: the child reports
    // "driving" only after the cursor actually crosses. Clearing here
    // keeps a stale green dot off a dead/old link.
    OUTBOUND_DRIVING.store(false, std::sync::atomic::Ordering::Relaxed);
    set_session_peer_addr(address.clone());
    if address.is_none() {
        set_session_peer_fp(None);
    }
    refresh_roster(weak);
    let live = link_live();
    let _ = slint::invoke_from_event_loop({
        let weak = weak.clone();
        move || {
            if let Some(ui) = weak.upgrade() {
                // The session display settled (live or cleared): the
                // first-connect spinner has done its job either way.
                ui.set_link_connecting(false);
                ui.set_outbound_driving(false);
                ui.set_driving_fingerprint(SharedString::new());
                match address {
                    Some(_address) => {
                        ui.set_session_active(true);
                        ui.set_session_verified(true);
                        // No "Connected to <ip>" line: the Connect grid
                        // shows state by dot alone (CON-02/CON-04), and
                        // the address lives in Devices where it belongs.
                        ui.set_session_text(SharedString::from(""));
                        ui.set_link_live(true);
                    }
                    None => {
                        ui.set_session_active(false);
                        ui.set_session_verified(false);
                        ui.set_session_text(SharedString::from("Not connected"));
                        ui.set_link_live(live);
                    }
                }
            }
        }
    });
}

/// Spawning a child is NOT connecting. Until the child reports a verified
/// session the panel says Connecting (amber, spinner live) — it must never
/// claim Connected for a process that merely started.
fn set_session_connecting(weak: &slint::Weak<AppWindow>, address: &str) {
    SESSION_VERIFIED.store(false, std::sync::atomic::Ordering::Relaxed);
    LINK_CONNECTING_UI.store(true, std::sync::atomic::Ordering::Relaxed);
    OUTBOUND_DRIVING.store(false, std::sync::atomic::Ordering::Relaxed);
    set_session_peer_addr(Some(address.to_owned()));
    refresh_roster(weak);
    let _ = slint::invoke_from_event_loop({
        let weak = weak.clone();
        let _address = address.to_owned();
        move || {
            if let Some(ui) = weak.upgrade() {
                SESSION_ACTIVE.store(true, std::sync::atomic::Ordering::Relaxed);
                ui.set_session_active(true);
                ui.set_session_verified(false);
                ui.set_session_text(SharedString::from("Connecting…"));
                ui.set_link_connecting(true);
                ui.set_link_live(true);
                ui.set_outbound_driving(false);
                ui.set_driving_fingerprint(SharedString::new());
            }
        }
    });
}

/// The child reported a live, verified session. Only a relay that still
/// owns the current session slot may paint Connected (a stale relay must
/// never relabel a newer child).
fn set_session_connected(
    weak: &slint::Weak<AppWindow>,
    session: &Arc<Mutex<Option<Session>>>,
    verified: &Arc<std::sync::atomic::AtomicBool>,
    address: &str,
) {
    verified.store(true, std::sync::atomic::Ordering::Relaxed);
    SESSION_VERIFIED.store(true, std::sync::atomic::Ordering::Relaxed);
    LINK_CONNECTING_UI.store(false, std::sync::atomic::Ordering::Relaxed);
    // A verified child starts on the local screen; "driving" arrives only
    // when the cursor actually crosses.
    OUTBOUND_DRIVING.store(false, std::sync::atomic::Ordering::Relaxed);
    set_session_peer_addr(Some(address.to_owned()));
    refresh_roster(weak);
    let current = session.lock().ok().is_some_and(|slot| {
        slot.as_ref()
            .is_some_and(|current| Arc::ptr_eq(&current.verified, verified))
    });
    if !current {
        return;
    }
    let _ = slint::invoke_from_event_loop({
        let weak = weak.clone();
        let _address = address.to_owned();
        move || {
            if let Some(ui) = weak.upgrade() {
                SESSION_ACTIVE.store(true, std::sync::atomic::Ordering::Relaxed);
                ui.set_session_active(true);
                ui.set_session_verified(true);
                // No "Connected to <ip>" text (CON-02/CON-04): state is
                // the dot; the address belongs in Devices.
                ui.set_session_text(SharedString::from(""));
                ui.set_link_connecting(false);
                ui.set_link_live(true);
                ui.set_outbound_driving(false);
                ui.set_driving_fingerprint(SharedString::new());
            }
        }
    });
}

/// Show or hide the first-connect link spinner (see link-connecting in
/// app.slint). Set on Connect; cleared by set_session when the display
/// settles.
fn set_link_connecting(weak: &slint::Weak<AppWindow>, connecting: bool) {
    SPINNER_LINK_ACTIVE.store(connecting, std::sync::atomic::Ordering::Release);
    LINK_CONNECTING_UI.store(connecting, std::sync::atomic::Ordering::Relaxed);
    refresh_roster(weak);
    if connecting {
        ensure_spinner_ticker(weak);
    }
    let _ = slint::invoke_from_event_loop({
        let weak = weak.clone();
        move || {
            if let Some(ui) = weak.upgrade() {
                ui.set_link_connecting(connecting);
            }
        }
    });
}

/// Start the shared spinner ticker if any animation needs it. The tick
/// drives the first-connect row and the discovery rescan spinner; it
/// stops as soon as neither is active (a tray app must not wake the
/// event loop every 90ms forever).
fn ensure_spinner_ticker(weak: &slint::Weak<AppWindow>) {
    if !spinner_wanted() {
        return;
    }
    if SPINNER_RUNNING
        .compare_exchange(
            false,
            true,
            std::sync::atomic::Ordering::AcqRel,
            std::sync::atomic::Ordering::Relaxed,
        )
        .is_err()
    {
        return;
    }
    let weak = weak.clone();
    let spawned = std::thread::Builder::new()
        .name("thekvm-spinner".into())
        .spawn(move || {
            loop {
                std::thread::sleep(std::time::Duration::from_millis(90));
                let _ = slint::invoke_from_event_loop({
                    let weak = weak.clone();
                    move || {
                        if let Some(ui) = weak.upgrade() {
                            // Monotonic: the donut rotates by this tick, so
                            // wrapping would spin 315° backwards once per
                            // orbit.
                            ui.set_spinner_tick(ui.get_spinner_tick().wrapping_add(1));
                        }
                    }
                });
                if !spinner_wanted() {
                    SPINNER_RUNNING.store(false, std::sync::atomic::Ordering::Release);
                    // A spinner requested while this thread was winding
                    // down found SPINNER_RUNNING still true and did not
                    // spawn its own ticker; restart one here.
                    if spinner_wanted() {
                        ensure_spinner_ticker(&weak);
                    }
                    return;
                }
            }
        });
    if spawned.is_err() {
        SPINNER_RUNNING.store(false, std::sync::atomic::Ordering::Release);
    }
}

fn spinner_wanted() -> bool {
    SPINNER_LINK_ACTIVE.load(std::sync::atomic::Ordering::Relaxed)
        || SPINNER_SCAN_ACTIVE.load(std::sync::atomic::Ordering::Relaxed)
        || SPINNER_EDGE_ACTIVE.load(std::sync::atomic::Ordering::Relaxed)
        || SPINNER_ROLE_ACTIVE.load(std::sync::atomic::Ordering::Relaxed)
}

static SPINNER_RUNNING: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
static POLL_FAIL_COUNT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
static SPINNER_LINK_ACTIVE: std::sync::atomic::AtomicBool =
    std::sync::atomic::AtomicBool::new(false);
static SPINNER_SCAN_ACTIVE: std::sync::atomic::AtomicBool =
    std::sync::atomic::AtomicBool::new(false);
/// Set while an edge-mode change is being applied to a live session (the
/// tile shows the donut until the child acknowledges on stderr).
static SPINNER_EDGE_ACTIVE: std::sync::atomic::AtomicBool =
    std::sync::atomic::AtomicBool::new(false);
/// Set while a role change is in flight (the dropdown shows the donut).
static SPINNER_ROLE_ACTIVE: std::sync::atomic::AtomicBool =
    std::sync::atomic::AtomicBool::new(false);

/// Show/hide the donut on the pressed edge-mode tile. The spinner ticker
/// runs whenever any donut is visible.
fn set_edge_applying(weak: &slint::Weak<AppWindow>, applying: bool) {
    SPINNER_EDGE_ACTIVE.store(applying, std::sync::atomic::Ordering::Release);
    if applying {
        ensure_spinner_ticker(weak);
    }
    let _ = slint::invoke_from_event_loop({
        let weak = weak.clone();
        move || {
            if let Some(ui) = weak.upgrade() {
                ui.set_edge_applying(applying);
            }
        }
    });
}

/// Show/hide the donut in the role dropdown. The spinner ticker runs
/// whenever any donut is visible.
fn set_role_applying(weak: &slint::Weak<AppWindow>, applying: bool) {
    SPINNER_ROLE_ACTIVE.store(applying, std::sync::atomic::Ordering::Release);
    if applying {
        ensure_spinner_ticker(weak);
    }
    let _ = slint::invoke_from_event_loop({
        let weak = weak.clone();
        move || {
            if let Some(ui) = weak.upgrade() {
                ui.set_role_applying(applying);
            }
        }
    });
}

/// Flash the dropdown green once the role has landed (self-clearing in the
/// dropdown itself after 700ms).
fn set_role_applied(weak: &slint::Weak<AppWindow>) {
    let _ = slint::invoke_from_event_loop({
        let weak = weak.clone();
        move || {
            if let Some(ui) = weak.upgrade() {
                ui.set_role_applied(true);
            }
        }
    });
}

/// End the tile donut on truth (the child's `edge-applied` ack) with a
/// bounded fallback: 2.5s with a live child, 400ms with none running.
fn schedule_edge_applying_timeout(weak: &slint::Weak<AppWindow>, live_child: bool) {
    let weak = weak.clone();
    let _ = std::thread::Builder::new()
        .name("thekvm-edge-ack".into())
        .spawn(move || {
            let steps = if live_child { 50 } else { 8 };
            for _ in 0..steps {
                std::thread::sleep(std::time::Duration::from_millis(50));
                if !SPINNER_EDGE_ACTIVE.load(std::sync::atomic::Ordering::Acquire) {
                    return;
                }
            }
            set_edge_applying(&weak, false);
        });
}

/// Clipboard-sync gate shared by the relay's two threads: the daemon's
/// config is authoritative, and the take thread refreshes this from every
/// poll response (falling back to Status for daemons that predate the
/// field), so the offer path obeys Settings/CLI changes without a Status
/// round-trip per tick — the old per-tick Status call doubled idle
/// control traffic and slowed every take behind it.
static CLIPBOARD_SYNC_ENABLED: std::sync::atomic::AtomicBool =
    std::sync::atomic::AtomicBool::new(false);

/// File-copy cap (bytes) for the relay's pre-load check, refreshed from
/// the take thread's Status echoes. Defaults to the config default.
/// File-copy cap (bytes) for the relay's pre-load check, refreshed from
/// the take thread's Status echoes. Defaults to the config default so a
/// copy made before the first Status answer is not silently refused by
/// the old 2 MiB placeholder.
static CLIPBOARD_MAX_BYTES: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(
    kvm_core::config::DEFAULT_CLIPBOARD_MAX_MB as u64 * 1024 * 1024,
);

fn clipboard_max_bytes_for_relay() -> u64 {
    CLIPBOARD_MAX_BYTES.load(std::sync::atomic::Ordering::Relaxed)
}

/// Bumped after every successful local offer. The take path drops a peer
/// paste it fetched across one of these (a fresh local copy wins over a
/// paste that was already in flight), preserving the old single-thread
/// "offered this tick, never clobber it with the stale slot" rule.
static CLIPBOARD_OFFER_EPOCH: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

/// Clipboard relay for the logged-in session.
///
/// The headless service cannot read the OS clipboard, so the UI does both
/// directions. One thread owns the platform clipboard: it offers each new
/// local copy (`ClipboardOffer`) and applies peer pastes handed to it by
/// the take thread. The take thread long-polls `ClipboardPoll`, so a peer
/// paste lands the instant its transfer completes instead of on the next
/// timer tick, and idle polling traffic disappears. The clipboard that was
/// already present at startup is remembered but not offered.
fn spawn_clipboard_relay() {
    std::thread::Builder::new()
        .name("thekvm-clipboard-relay".into())
        .spawn(|| {
            let mut clipboard = match kvm_platform::clipboard::SystemClipboard::create() {
                Ok(clipboard) => clipboard,
                Err(error) => {
                    ui_log(&format!(
                        "clipboard relay: no session clipboard ({error}); peer pastes will not land"
                    ));
                    return;
                }
            };
            // Seed without offering whatever was already on the clipboard.
            let _ = clipboard.poll_changed();
            let _ = clipboard.poll_changed_image();
            // File lists need the same baseline: without an initial
            // sighting the first poll treats the pre-link file copy as a
            // brand-new one and ships it as soon as the relay starts.
            let _ = clipboard.poll_user_files(false);
            // An empty clipboard must still count as seen, or the first real
            // copy is treated as the pre-existing baseline and swallowed.
            clipboard.mark_baseline();
            let watcher = kvm_platform::clipboard::ClipboardWatcher::create().ok();
            ui_log("clipboard relay: watching local copies and peer pastes");
            // Authoritative gate at startup; the take thread refreshes it
            // as polls answer (and via Status for older daemons).
            let (enabled_at_start, max_at_start) = match control_request(ControlRequest::Status) {
                Ok(ControlResponse::Status(status)) => (
                    status.clipboard_enabled,
                    (status.clipboard_max_mb as u64) * 1024 * 1024,
                ),
                _ => (
                    false,
                    kvm_core::config::DEFAULT_CLIPBOARD_MAX_MB as u64 * 1024 * 1024,
                ),
            };
            CLIPBOARD_SYNC_ENABLED.store(enabled_at_start, std::sync::atomic::Ordering::Relaxed);
            // The modern ClipboardUpdate carries no cap, so a configured
            // clipboard_max_mb above 2 was silently ignored by the relay's
            // pre-load check. Seed it from the one authoritative Status.
            CLIPBOARD_MAX_BYTES.store(max_at_start, std::sync::atomic::Ordering::Relaxed);
            let (apply_tx, apply_rx) = std::sync::mpsc::channel::<(ClipboardKind, String)>();
            std::thread::Builder::new()
                .name("thekvm-clipboard-take".into())
                .spawn(move || clipboard_take_loop(apply_tx))
                .ok();
            // Seed from wall-clock time so a restarted UI never reuses a low
            // generation: the daemon drops any offer whose generation is not
            // greater than the last one it forwarded, which made every copy
            // after a UI restart vanish until the counter caught up.
            let mut generation = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|elapsed| elapsed.as_millis() as u64)
                .unwrap_or(0)
                << 16;
            let mut last_image_poll = std::time::Instant::now();
            let mut last_text_poll = std::time::Instant::now();
            let mut last_offer_error = String::new();
            loop {
                // Apply peer pastes the take thread fetched, through THIS
                // thread's clipboard handle: one owner means applying a
                // paste also updates the change tracking, so it can never
                // be re-offered as a local copy (no echo).
                while let Ok((kind, payload)) = apply_rx.try_recv() {
                    let flavor = match kind {
                        ClipboardKind::Text => "text",
                        ClipboardKind::ImagePng => "image",
                        ClipboardKind::Files => "files",
                    };
                    match apply_relay_paste(&mut clipboard, kind, &payload) {
                        Ok(true) => ui_log(&format!(
                            "clipboard relay: applied peer {flavor} paste ({} bytes)",
                            payload.len()
                        )),
                        Ok(false) => {}
                        Err(error) => ui_log(&format!(
                            "clipboard relay: cannot apply peer {flavor} paste: {error:#}"
                        )),
                    }
                }
                // X11/Win32 change notices are best effort: on some sessions
                // the OS feed never fires, which used to make this loop
                // `continue` forever and silently stop offering local copies
                // (copy on Mint, nothing arrives on Windows). Always fall
                // back to a short timed poll; the platform handle dedups.
                let notified = match &watcher {
                    Some(watch) => watch.wait_notice(std::time::Duration::from_millis(60)),
                    None => {
                        std::thread::sleep(std::time::Duration::from_millis(60));
                        false
                    }
                };
                let timed = last_text_poll.elapsed() >= std::time::Duration::from_millis(100);
                if !notified && !timed {
                    continue;
                }
                if timed {
                    last_text_poll = std::time::Instant::now();
                }
                let notice = notified;
                if !CLIPBOARD_SYNC_ENABLED.load(std::sync::atomic::Ordering::Relaxed) {
                    continue;
                }
                let mut offered = false;
                if let Ok(Some(text)) = clipboard.poll_user_text(notice) {
                    // An empty selection (clipboard owner died / X11
                    // transient) is not a copy: offering it would blank the
                    // peer's clipboard and look like a random paste failure.
                    if text.is_empty() {
                        continue;
                    }
                    let uri_paths = uri_list_paths(&text);
                    if !uri_paths.is_empty() && clipboard.same_files(&uri_paths) {
                        // This URI list is the file paste we just applied (or
                        // the pre-link baseline): never echo it back.
                        continue;
                    }
                    if !uri_paths.is_empty() {
                        // File list published only as URI text: send the
                        // actual bytes as files, not the URI string.
                        let max_bytes = clipboard_max_bytes_for_relay();
                        let total =
                            kvm_platform::clipboard::file_list_total_bytes(&uri_paths);
                        if total > max_bytes {
                            ui_log(&format!(
                                "clipboard relay: file copy over limit ({} > {} bytes); not offered",
                                total, max_bytes
                            ));
                            // Mark seen so the 800ms poll does not re-log
                            // the same over-limit copy forever.
                            clipboard.note_files_seen(&uri_paths);
                            continue;
                        }
                        if let Ok(files) = kvm_platform::clipboard::load_file_list(&uri_paths) {
                            if files.len() > kvm_platform::clipboard::CLIPBOARD_TREE_MAX_ENTRIES {
                                ui_log(&format!(
                                    "clipboard relay: file copy has {} entries (max {}); not offered",
                                    files.len(),
                                    kvm_platform::clipboard::CLIPBOARD_TREE_MAX_ENTRIES
                                ));
                                continue;
                            }
                            use base64::Engine as _;
                            let entries: Vec<String> = files
                                .iter()
                                .map(|(name, bytes)| {
                                    format!(
                                        "{{\"name\":{},\"b64\":{}}}",
                                        serde_json::to_string(name)
                                            .unwrap_or_else(|_| "\"file\"".into()),
                                        serde_json::to_string(
                                            &base64::engine::general_purpose::STANDARD.encode(bytes)
                                        )
                                        .unwrap_or_else(|_| "\"\"".into())
                                    )
                                })
                                .collect();
                            let payload = format!("{{\"files\":[{}]}}", entries.join(","));
                            generation = generation.wrapping_add(1);
                            match offer_local_clipboard(
                                ClipboardKind::Files,
                                generation,
                                &payload,
                                0,
                                0,
                            ) {
                                Ok(()) => {
                                    offered = true;
                                    last_offer_error.clear();
                                    ui_log("clipboard relay: offered local files (uri-list)");
                                    // The separate file poll must not offer
                                    // this same copy again this tick.
                                    clipboard.note_files_seen(&uri_paths);
                                }
                                Err(error) => {
                                    if error != last_offer_error {
                                        ui_log(&format!("clipboard relay: offer failed: {error}"));
                                        last_offer_error = error;
                                    }
                                }
                            }
                        } else {
                            ui_log("clipboard relay: cannot load local files from the URI list");
                        }
                    } else {
                        generation = generation.wrapping_add(1);
                        match offer_local_clipboard(ClipboardKind::Text, generation, &text, 0, 0) {
                            Ok(()) => {
                                offered = true;
                                last_offer_error.clear();
                                ui_log(&format!(
                                    "clipboard relay: offered local text ({} bytes)",
                                    text.len()
                                ));
                            }
                            Err(error) => {
                                if error != last_offer_error {
                                    ui_log(&format!("clipboard relay: offer failed: {error}"));
                                    last_offer_error = error;
                                }
                            }
                        }
                    }
                }
                let image_due = last_image_poll.elapsed() >= std::time::Duration::from_millis(800);
                if notice || image_due {
                    last_image_poll = std::time::Instant::now();
                    // Flavour race: text leg above already offered this
                    // copy as files — consume the image sighting silently
                    // so an image-file copy lands as files, not pixels.
                    if offered {
                        let _ = clipboard.poll_user_image(notice);
                    } else if let Ok(Some((width, height, rgba))) = clipboard.poll_user_image(notice) {
                        match kvm_platform::clipboard::encode_image_png_base64(width, height, &rgba)
                        {
                            Ok(payload) => {
                                generation = generation.wrapping_add(1);
                                match offer_local_clipboard(
                                    ClipboardKind::ImagePng,
                                    generation,
                                    &payload,
                                    width as u32,
                                    height as u32,
                                ) {
                                    Ok(()) => {
                                        offered = true;
                                        last_offer_error.clear();
                                        ui_log(&format!(
                                            "clipboard relay: offered local image ({} bytes)",
                                            payload.len()
                                        ));
                                    }
                                    Err(error) => {
                                        if error != last_offer_error {
                                            ui_log(&format!(
                                                "clipboard relay: offer failed: {error}"
                                            ));
                                            last_offer_error = error;
                                        }
                                    }
                                }
                            }
                            Err(error) => {
                                ui_log(&format!(
                                    "clipboard relay: cannot encode local image: {error}"
                                ));
                            }
                        }
                    }
                    // File copies (CB-04): poll on the same gated cadence,
                    // cap-check BEFORE loading bytes (CB-08), offer the
                    // JSON payload; over-limit raises the CB-13 toast.
                    if let Ok(Some(paths)) = clipboard.poll_user_files(notice) {
                        let max_bytes = clipboard_max_bytes_for_relay();
                        let total =
                            kvm_platform::clipboard::file_list_total_bytes(&paths);
                        if total > max_bytes {
                            ui_log(&format!(
                                "clipboard relay: file copy over limit ({} > {} bytes); not offered",
                                total, max_bytes
                            ));
                            clipboard.note_files_seen(&paths);
                            continue;
                        }
                        match kvm_platform::clipboard::load_file_list(&paths) {
                            Ok(files) => {
                                if files.len() > kvm_platform::clipboard::CLIPBOARD_TREE_MAX_ENTRIES {
                                    let _ = offered;
                                    ui_log(&format!(
                                        "clipboard relay: file copy has {} entries (max {}); not offered",
                                        files.len(),
                                        kvm_platform::clipboard::CLIPBOARD_TREE_MAX_ENTRIES
                                    ));
                                    continue;
                                }
                                use base64::Engine as _;
                                let payload = {
                                    let entries: Vec<String> = files
                                        .iter()
                                        .map(|(name, bytes)| {
                                            format!(
                                                "{{\"name\":{},\"b64\":{}}}",
                                                serde_json::to_string(name)
                                                    .unwrap_or_else(|_| "\"file\"".into()),
                                                serde_json::to_string(
                                                    &base64::engine::general_purpose::STANDARD.encode(bytes)
                                                )
                                                .unwrap_or_else(|_| "\"\"".into())
                                            )
                                        })
                                        .collect();
                                    format!("{{\"files\":[{}]}}", entries.join(","))
                                };
                                generation = generation.wrapping_add(1);
                                match offer_local_clipboard(
                                    ClipboardKind::Files,
                                    generation,
                                    &payload,
                                    0,
                                    0,
                                ) {
                                    Ok(()) => {
                                        offered = true;
                                        last_offer_error.clear();
                                        ui_log("clipboard relay: offered local files");
                                    }
                                    Err(error) => {
                                        if error != last_offer_error {
                                            ui_log(&format!(
                                                "clipboard relay: offer failed: {error}"
                                            ));
                                            last_offer_error = error;
                                        }
                                    }
                                }
                            }
                            Err(error) => {
                                ui_log(&format!(
                                    "clipboard relay: cannot load local files: {error}"
                                ));
                            }
                        }
                    }
                }
                if offered {
                    // This local copy is newer than any peer paste the take
                    // thread already fetched: drop those (they were in
                    // flight before the copy) and bump the epoch so a fetch
                    // completing right now is discarded too — the copy just
                    // offered must never be clobbered by a stale paste.
                    CLIPBOARD_OFFER_EPOCH.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                    while apply_rx.try_recv().is_ok() {}
                }
            }
        })
        .ok();
}

/// Longest single wait the take thread parks on. The daemon answers the
/// instant a paste lands (watch channel), so this only bounds retry
/// latency after daemon restarts — never delivery.
const CLIPBOARD_LONG_POLL_MS: u32 = 3_000;

/// Peer-paste side of the relay: no clipboard handle lives here — the
/// paste is queued to the relay thread that owns the clipboard, so the
/// apply still updates change tracking (no echo) and a local copy offered
/// meanwhile wins (see CLIPBOARD_OFFER_EPOCH).
///
/// Waits inside the daemon (long-poll), so idle control traffic is one
/// parked request instead of two dozen connections per second, and a
/// peer paste starts landing in the same millisecond its transfer
/// completes instead of on the next 100ms tick.
fn clipboard_take_loop(apply_tx: std::sync::mpsc::Sender<(ClipboardKind, String)>) {
    let mut last_seen_revision = 0u64;
    let mut last_enable_check = std::time::Instant::now()
        .checked_sub(std::time::Duration::from_secs(10))
        .unwrap_or_else(std::time::Instant::now);
    loop {
        let enabled = CLIPBOARD_SYNC_ENABLED.load(std::sync::atomic::Ordering::Relaxed);
        if !enabled {
            // Still poll (waitless) so pastes the daemon stashed while
            // sync was off are consumed rather than applied stale later.
            let Some(update) = clipboard_poll_once(last_seen_revision, 0, 0) else {
                std::thread::sleep(std::time::Duration::from_millis(500));
                continue;
            };
            refresh_clipboard_enabled(update.enabled, &mut last_enable_check);
            if update.revision > last_seen_revision {
                last_seen_revision = update.revision;
            }
            std::thread::sleep(std::time::Duration::from_millis(500));
            continue;
        }
        let Some(first) = clipboard_poll_once(last_seen_revision, 0, CLIPBOARD_LONG_POLL_MS) else {
            // Daemon restarted or unreachable: reset `last_seen_revision` so
            // a freshly started daemon's revisions starting from 1 are accepted.
            last_seen_revision = 0;
            std::thread::sleep(std::time::Duration::from_millis(500));
            continue;
        };
        refresh_clipboard_enabled(first.enabled, &mut last_enable_check);
        if first.revision == 0 || first.revision <= last_seen_revision || first.total_chunks == 0 {
            continue;
        }
        let epoch_at_fetch = CLIPBOARD_OFFER_EPOCH.load(std::sync::atomic::Ordering::Relaxed);
        let mut chunks = vec![first.data.clone()];
        let mut complete = first.total_chunks == 1;
        for index in 1..first.total_chunks {
            match clipboard_poll_once(last_seen_revision, index, 0) {
                Some(update) if update.revision == first.revision && update.index == index => {
                    chunks.push(update.data);
                }
                _ => break,
            }
            if index + 1 == first.total_chunks {
                complete = true;
            }
        }
        if !complete {
            // Leave last_seen_revision untouched: the daemon still holds
            // the slot, so the next long poll retries the assembly.
            continue;
        }
        let payload = chunks.concat();
        if CLIPBOARD_OFFER_EPOCH.load(std::sync::atomic::Ordering::Relaxed) != epoch_at_fetch {
            // A local copy was offered while this paste was in flight;
            // applying it would clobber that copy.
            last_seen_revision = first.revision;
            ui_log("clipboard relay: dropped a peer paste superseded by a local copy");
            continue;
        }
        last_seen_revision = first.revision;
        if apply_tx.send((first.kind, payload)).is_err() {
            return;
        }
    }
}

/// One ClipboardPoll round-trip. None means the daemon is unreachable
/// (shutting down, restarting) — callers back off and retry.
fn clipboard_poll_once(
    last_seen_revision: u64,
    next_index: u32,
    wait_ms: u32,
) -> Option<kvm_protocol::control::ClipboardUpdate> {
    match control_request(ControlRequest::ClipboardPoll {
        last_seen_revision,
        next_index,
        wait_ms,
    }) {
        Ok(ControlResponse::ClipboardUpdate(update)) => Some(update),
        _ => None,
    }
}

/// Keep CLIPBOARD_SYNC_ENABLED current from poll responses; daemons that
/// predate the `enabled` field (None) fall back to a Status refresh,
/// rate-limited so a legacy daemon never sees the old per-tick traffic.
fn refresh_clipboard_enabled(reported: Option<bool>, last_check: &mut std::time::Instant) {
    match reported {
        Some(enabled) => {
            CLIPBOARD_SYNC_ENABLED.store(enabled, std::sync::atomic::Ordering::Relaxed);
        }
        None => {
            if last_check.elapsed() < std::time::Duration::from_secs(2) {
                return;
            }
            *last_check = std::time::Instant::now();
            if let Ok(ControlResponse::Status(status)) = control_request(ControlRequest::Status) {
                CLIPBOARD_SYNC_ENABLED.store(
                    status.clipboard_enabled,
                    std::sync::atomic::Ordering::Relaxed,
                );
                CLIPBOARD_MAX_BYTES.store(
                    (status.clipboard_max_mb as u64) * 1024 * 1024,
                    std::sync::atomic::Ordering::Relaxed,
                );
            }
        }
    }
}

/// Some X11 clipboard owners (and synthetic copies) expose a file list
/// only as `text/uri-list` and never answer a `text/uri-list` selection
/// conversion. The text poll then sees the URI text but the file poll sees
/// nothing, so no file ever reaches the peer. Decode it here as a fallback.
fn uri_list_paths(text: &str) -> Vec<std::path::PathBuf> {
    // One decoder everywhere: the platform version handles
    // file://localhost/, comment lines and percent-decoding; the local
    // copy this replaced silently broke on localhost URIs.
    kvm_platform::clipboard::uri_list_paths(text)
}

/// Control-frame chunk size. Matches the daemon's clipboard chunks so an
/// offer stays under the 64KiB control frame.
const OFFER_CHUNK_BYTES: usize = 48 * 1024;

fn split_offer_payload(payload: &str, text: bool) -> Vec<String> {
    if payload.len() <= OFFER_CHUNK_BYTES {
        return vec![payload.to_owned()];
    }
    if !text {
        return payload
            .as_bytes()
            .chunks(OFFER_CHUNK_BYTES)
            .map(|chunk| String::from_utf8_lossy(chunk).into_owned())
            .collect();
    }
    let mut chunks = Vec::new();
    let mut start = 0;
    while start < payload.len() {
        let mut end = (start + OFFER_CHUNK_BYTES).min(payload.len());
        while end > start && !payload.is_char_boundary(end) {
            end -= 1;
        }
        if end == start {
            break;
        }
        chunks.push(payload[start..end].to_owned());
        start = end;
    }
    chunks
}

fn offer_local_clipboard(
    kind: ClipboardKind,
    generation: u64,
    payload: &str,
    width: u32,
    height: u32,
) -> Result<(), String> {
    // Files travel as a UTF-8 JSON document; splitting those bytes blindly
    // corrupts a non-ASCII filename that straddles a chunk boundary, and the
    // daemon then parses an empty file list. Split Text AND Files on char
    // boundaries; image payloads are base64 ASCII either way.
    let chunks = split_offer_payload(
        payload,
        matches!(kind, ClipboardKind::Text | ClipboardKind::Files),
    );
    if chunks.is_empty() {
        return Err("clipboard offer was empty".into());
    }
    let total_chunks = chunks.len() as u32;
    for (index, data) in chunks.into_iter().enumerate() {
        match control_request(ControlRequest::ClipboardOffer {
            generation,
            kind,
            total_chunks,
            index: index as u32,
            data,
            width,
            height,
        }) {
            Ok(ControlResponse::Applied { .. }) => {}
            Ok(ControlResponse::Error { message }) => return Err(message),
            Ok(_) => return Err("daemon refused the clipboard offer".into()),
            Err(error) => return Err(format!("{error:#}")),
        }
    }
    Ok(())
}

/// Apply one assembled relay paste. Compares against what this handle
/// already remembers, without reading the OS clipboard first: a read
/// would swallow a newer local copy into `last_text` and then overwrite it.
fn apply_relay_paste(
    clipboard: &mut kvm_platform::clipboard::SystemClipboard,
    kind: ClipboardKind,
    payload: &str,
) -> Result<bool> {
    match kind {
        ClipboardKind::Text => {
            if clipboard.same_text(payload) {
                return Ok(false);
            }
            clipboard
                .set_text(payload.to_owned())
                .map_err(|error| anyhow::anyhow!("{error}"))?;
            Ok(true)
        }
        ClipboardKind::ImagePng => {
            let (width, height, rgba) = kvm_platform::clipboard::decode_base64_png(payload)
                .map_err(|error| anyhow::anyhow!("{error}"))?;
            if clipboard.same_image(width, height, &rgba) {
                return Ok(false);
            }
            clipboard
                .set_image_data(width, height, rgba)
                .map_err(|error| anyhow::anyhow!("{error}"))?;
            Ok(true)
        }
        ClipboardKind::Files => {
            // Relay payload shape: {"files":[{"name","b64"}]} (see the
            // daemon's `relay_files_json`). Stage the bytes under the
            // user cache, then offer the staged paths as one file list.
            let value: serde_json::Value = serde_json::from_str(payload)
                .map_err(|error| anyhow::anyhow!("decode relay files: {error}"))?;
            let list = value
                .get("files")
                .and_then(|files| files.as_array())
                .ok_or_else(|| anyhow::anyhow!("relay files payload is malformed"))?;
            if list.is_empty() {
                return Ok(false);
            }
            // A fresh batch directory per paste: a later paste must never
            // overwrite a file the current clipboard still points at.
            let batch = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|elapsed| elapsed.as_millis())
                .unwrap_or(0);
            let root = data_dir().join("clipboard-relay").join(batch.to_string());
            std::fs::create_dir_all(&root)
                .map_err(|error| anyhow::anyhow!("stage relay files: {error}"))?;
            // Decode first and equality-check by CONTENT: the daemon
            // agent may already have applied this exact paste (under its
            // own staging paths). Text/Image always had this check; Files
            // lacked it, so every agent-applied paste was re-staged and
            // re-offered by this relay — the ping-pong echo loop.
            let mut decoded: Vec<(String, Vec<u8>)> = Vec::with_capacity(list.len());
            for entry in list.iter() {
                use base64::Engine as _;
                let name = entry
                    .get("name")
                    .and_then(|name| name.as_str())
                    .unwrap_or("file")
                    .to_owned();
                let b64 = entry.get("b64").and_then(|b64| b64.as_str()).unwrap_or("");
                let bytes = base64::engine::general_purpose::STANDARD
                    .decode(b64.as_bytes())
                    .map_err(|error| anyhow::anyhow!("decode relay file: {error}"))?;
                decoded.push((name, bytes));
            }
            if clipboard.same_files_content(&decoded) {
                clipboard.note_files_seen_content(&decoded);
                return Ok(false);
            }
            let is_tree = decoded
                .iter()
                .any(|(name, _)| kvm_platform::clipboard::clipboard_entry_is_tree(name));
            let paths = if is_tree {
                // Recursive folder/file paste: reconstruct the tree under one
                // fresh box directory and publish only its top-level entries
                // (folders included) as the clipboard file list, exactly like
                // pasting paths copied from a file manager.
                let tree_root = root.join("box");
                std::fs::create_dir_all(&tree_root)
                    .map_err(|error| anyhow::anyhow!("stage relay tree dir: {error}"))?;
                let mut primary: Vec<std::path::PathBuf> = Vec::new();
                for (name, bytes) in decoded.iter() {
                    let normalized = kvm_platform::clipboard::sanitize_clipboard_entry_path(name)
                        .ok_or_else(|| anyhow::anyhow!("unsafe relay tree entry {name:?}"))?;
                    let is_dir = kvm_platform::clipboard::clipboard_entry_is_dir(&normalized);
                    let relative = normalized.trim_end_matches('/');
                    let path = tree_root.join(relative);
                    if is_dir {
                        std::fs::create_dir_all(&path)
                            .map_err(|error| anyhow::anyhow!("stage relay dir: {error}"))?;
                    } else {
                        if let Some(parent) = path.parent() {
                            std::fs::create_dir_all(parent)
                                .map_err(|error| anyhow::anyhow!("stage relay tree parent: {error}"))?;
                        }
                        std::fs::write(&path, bytes)
                            .map_err(|error| anyhow::anyhow!("write relay file: {error}"))?;
                    }
                    let top = relative.split('/').next().unwrap_or(relative);
                    let top_path = tree_root.join(top);
                    if !primary.iter().any(|existing| existing == &top_path) {
                        primary.push(top_path);
                    }
                }
                if primary.is_empty() {
                    return Ok(false);
                }
                primary
            } else {
                let mut paths = Vec::with_capacity(decoded.len());
                for (index, (name, bytes)) in decoded.iter().enumerate() {
                    let safe = sanitize_relay_name(name);
                    // Numbered SUBDIR keeps same-named files from different
                    // folders apart without prefixing the pasted filename.
                    let dir = root.join(format!("{index:04}"));
                    std::fs::create_dir_all(&dir)
                        .map_err(|error| anyhow::anyhow!("stage relay file dir: {error}"))?;
                    let path = dir.join(&safe);
                    std::fs::write(&path, bytes)
                        .map_err(|error| anyhow::anyhow!("write relay file: {error}"))?;
                    paths.push(path);
                }
                paths
            };
            clipboard
                .set_files(&paths)
                .map_err(|error| anyhow::anyhow!("{error}"))?;
            Ok(true)
        }
    }
}

/// Make a received filename safe on THIS OS while keeping it recognisable:
/// strip separators, control characters and the Windows-reserved set, trim
/// leading/trailing dots/spaces, and clamp the byte length (keeping the
/// extension) below common filesystem limits.
fn sanitize_relay_name(name: &str) -> String {
    let cleaned: String = name
        .chars()
        .map(|c| {
            if c.is_control() || matches!(c, '/' | '\\' | '<' | '>' | ':' | '"' | '|' | '?' | '*') {
                '_'
            } else {
                c
            }
        })
        .collect();
    let cleaned = cleaned.trim_matches(|c: char| c == '.' || c.is_whitespace());
    let mut cleaned = if cleaned.is_empty() {
        "file".to_owned()
    } else {
        cleaned.to_owned()
    };
    const MAX_NAME_BYTES: usize = 200;
    if cleaned.len() > MAX_NAME_BYTES {
        let mut ext_start = cleaned.rfind('.').filter(|index| *index > 0);
        let mut ext = ext_start
            .map(|index| cleaned[index..].to_owned())
            .unwrap_or_default();
        if ext.len() > 32 {
            ext_start = None;
            ext = String::new();
        }
        let stem_len = ext_start.unwrap_or(cleaned.len());
        let mut budget = MAX_NAME_BYTES.saturating_sub(ext.len());
        while budget > 0 && !cleaned.is_char_boundary(budget) {
            budget -= 1;
        }
        budget = budget.min(stem_len);
        let stem = cleaned[..budget].to_owned();
        cleaned = format!("{stem}{ext}");
    }
    cleaned
}

/// Plain-language edge direction for status text.
fn edge_name(edge: kvm_core::Edge) -> &'static str {
    match edge {
        kvm_core::Edge::Left => "left",
        kvm_core::Edge::Right => "right",
        kvm_core::Edge::Top => "top",
        kvm_core::Edge::Bottom => "bottom",
    }
}

/// Status sentence when edge control becomes ready, naming the actual exit
/// edge and peer from the live daemon config (this runs on a worker thread,
/// so a blocking control call is fine). Never claims an edge that isn't
/// arranged: without a layout it says exactly that.
fn edge_ready_text() -> String {
    match control_request(ControlRequest::GetConfig) {
        Ok(ControlResponse::Config(config)) => {
            let peer = config
                .layout
                .screens
                .iter()
                .find(|screen| screen.peer_fingerprint.is_some());
            match (config.layout.peer_exit_edge(), peer) {
                (Some(edge), Some(screen)) => {
                    if config.edge_mode == EdgeMode::Double {
                        format!(
                            "Edge control is on | double edge: push past the left or right edge to drive {}. Push back past the edge to return here.",
                            screen.name
                        )
                    } else {
                        format!(
                            "Edge control is on | push past the {} edge to drive {}. Push back past the edge to return here.",
                            edge_name(edge),
                            screen.name
                        )
                    }
                }
                (_, Some(screen)) => format!(
                    "Edge control is on | {} is linked but has no facing edge yet: open Devices and place its screen beside yours.",
                    screen.name
                ),
                _ => "Edge control is on, but no linked screen is arranged yet | open Devices, place the other screen, and push past an edge.".into(),
            }
        }
        _ => "Edge control is on.".into(),
    }
}

fn set_driving(weak: &slint::Weak<AppWindow>, text: String) {
    // The child stderr says "driving"/"local" on every handoff; expose the
    // boolean and pulse the edges on transitions so the user sees the
    // crossing happen. The green/yellow dot in the Computers rows and the
    // multi-node grid is the only place the driven machine is named now.
    let driving = !text.is_empty();
    let previous = OUTBOUND_DRIVING.swap(driving, std::sync::atomic::Ordering::SeqCst);
    let live = link_live();
    // Resolve the peer this machine is driving to its fingerprint so the
    // dots can paint. The roster is populated by the poll loop; fall back
    // to the peer book when a very fresh link has not been polled yet.
    let driving_fingerprint = if driving {
        session_peer_addr()
            .map(|address| {
                roster_peers_slot()
                    .lock()
                    .ok()
                    .and_then(|peers| {
                        peers
                            .iter()
                            .find(|(_, peer_address, ..)| *peer_address == address)
                            .map(|(_, _, fingerprint, ..)| fingerprint.clone())
                    })
                    .or_else(|| fingerprint_for_address(&data_dir(), &address))
                    .unwrap_or_default()
            })
            .unwrap_or_default()
    } else {
        String::new()
    };
    let _ = slint::invoke_from_event_loop({
        let weak = weak.clone();
        move || {
            if let Some(ui) = weak.upgrade() {
                ui.set_outbound_driving(driving);
                ui.set_driving_fingerprint(SharedString::from(driving_fingerprint));
                if driving != previous {
                    ui.set_crossing_pulse(true);
                }
                ui.set_link_live(live);
            }
        }
    });
    // The connected-peer rows carry a per-row `driving` flag; rebuild
    // them on every handoff so the dot flips without waiting for a poll.
    refresh_roster(weak);
}

fn set_status(weak: &slint::Weak<AppWindow>, text: String) {
    let _ = slint::invoke_from_event_loop({
        let weak = weak.clone();
        move || {
            if let Some(ui) = weak.upgrade() {
                ui.set_status_text(SharedString::from(text));
            }
        }
    });
}

/// CB-13 toast: auto-dismissing notification that never steals focus.
fn set_clipboard_toast(weak: &slint::Weak<AppWindow>, text: String) {
    let _ = slint::invoke_from_event_loop({
        let weak = weak.clone();
        move || {
            if let Some(ui) = weak.upgrade() {
                ui.set_clipboard_toast(SharedString::from(text));
            }
        }
    });
}

fn set_pending(
    weak: &slint::Weak<AppWindow>,
    fingerprint: String,
    verification_code: String,
    peer_name: String,
) {
    let _ = slint::invoke_from_event_loop({
        let weak = weak.clone();
        move || {
            if let Some(ui) = weak.upgrade() {
                ui.set_pending_peer_fingerprint(SharedString::from(fingerprint));
                ui.set_pending_verification_code(SharedString::from(verification_code));
                ui.set_pending_peer_name(SharedString::from(peer_name));
            }
        }
    });
}

fn set_discovery(weak: &slint::Weak<AppWindow>, text: String, address: Option<String>) {
    let _ = slint::invoke_from_event_loop({
        let weak = weak.clone();
        move || {
            if let Some(ui) = weak.upgrade() {
                ui.set_discovery_text(SharedString::from(text));
                if let Some(address) = address {
                    ui.set_peer_address(SharedString::from(address));
                }
            }
        }
    });
}

/// Scan the LAN for TheKVM advertisements and return `(display label,
/// dial address, fingerprint, is-android)` sorted by name. Shared by the
/// manual Scan button and the automatic poll-loop scan so both show the
/// same list. A failed scan yields an empty list (never an error popup
/// on its own).
/// This machine itself is filtered out by certificate fingerprint (never
/// by name — two machines can share a hostname): without this the list
/// shows "itself" and tapping it dials a loopback link.
fn scan_lan_devices() -> RosterRows {
    scan_lan_devices_full()
        .into_iter()
        .map(|(label, address, fingerprint, _, android)| {
            (
                label,
                address,
                fingerprint,
                android,
                kvm_protocol::pairing::SPEED_FINE_NEUTRAL,
                kvm_protocol::pairing::SPEED_FINE_NEUTRAL,
            )
        })
        .collect()
}

/// Scan the LAN and also report each device's advertised role, so the
/// arrangement mesh can draw the crossing arrows that match what BOTH
/// computers actually allow.
fn scan_lan_devices_full() -> Vec<(String, String, String, kvm_core::Mode, bool)> {
    let peers = runtime()
        .block_on(kvm_protocol::discovery::scan(
            std::time::Duration::from_secs(1),
        ))
        .unwrap_or_default();
    let local_fingerprint: Option<String> = match control_request(ControlRequest::Status) {
        Ok(ControlResponse::Status(status)) => Some(status.fingerprint_hex),
        _ => None,
    };
    struct GroupedPeer {
        fingerprint: String,
        node_name: String,
        mode: kvm_core::Mode,
        android: bool,
        addresses: Vec<String>,
    }
    // One device answering on LAN and Tailscale produces one reply per
    // source IP (discovery dedupes by (fingerprint, source IP)). Group by
    // identity so the device stays ONE row whose addresses are ordered
    // LAN first, Tailscale next, joined with " | ".
    let mut grouped: std::collections::HashMap<String, GroupedPeer> =
        std::collections::HashMap::new();
    for (address, peer) in &peers {
        if local_fingerprint
            .as_deref()
            .is_some_and(|local| peer.fingerprint_hex.eq_ignore_ascii_case(local))
        {
            continue;
        }
        let key = peer.fingerprint_hex.to_ascii_lowercase();
        let entry = grouped.entry(key).or_insert_with(|| GroupedPeer {
            fingerprint: peer.fingerprint_hex.clone(),
            node_name: peer.node_name.clone(),
            mode: peer.mode,
            android: peer.kind == kvm_core::ClientKind::Android,
            addresses: Vec::new(),
        });
        entry.addresses.push(address.to_string());
    }
    let mut discovered_map: std::collections::HashMap<String, Vec<String>> =
        std::collections::HashMap::new();
    let mut found: Vec<(String, String, String, kvm_core::Mode, bool)> = Vec::new();
    for (key, entry) in grouped {
        let ordered = kvm_protocol::discovery::ordered_unique_addresses(entry.addresses);
        let Some(primary) = ordered.first().cloned() else {
            continue;
        };
        found.push((
            format!(
                "{} | {} – {}",
                entry.node_name,
                kvm_protocol::discovery::role_label(entry.mode),
                ordered.join(" | ")
            ),
            primary,
            entry.fingerprint,
            entry.mode,
            entry.android,
        ));
        discovered_map.insert(key, ordered);
    }
    replace_discovered_addrs(discovered_map);
    found.sort_by(|a, b| a.0.cmp(&b.0));
    found
}

/// Fingerprint of the peer this computer is arranged with, from either
/// book (daemon book first, then the user book). Used to pick the right
/// advertised role out of a discovery scan.
fn status_peer_fingerprint() -> Option<String> {
    if let Ok(ControlResponse::Peers(peers)) = control_request(ControlRequest::ListPeers) {
        if let Some(peer) = peers.into_iter().next() {
            return Some(peer.fingerprint_hex);
        }
    }
    if let Ok(book) = kvm_protocol::pairing::PeerBook::load_or_create(&data_dir()) {
        if let Some(peer) = book.peers.into_iter().next() {
            return Some(peer.fingerprint_hex);
        }
    }
    None
}

/// Publish one scan result to the Devices ComboBox (labels), the shared
/// dial-address list (click-to-connect), and the summary text. The address
/// field is only autofilled when the caller passes `autofill` (manual scan
/// with exactly one device) — background scans must never clobber typing.
/// Labels reveal progressively (one row per tick) so the card visibly
/// detects devices instead of blinking the whole set at once.
fn store_discovered(
    weak: &slint::Weak<AppWindow>,
    discovered: &Arc<Mutex<Vec<String>>>,
    found: RosterRows,
    autofill: bool,
) {
    // Feed the complete roster (CON-03): trusted peers + discovered.
    set_roster_discovered(&found);
    refresh_roster(weak);
    let addrs: Vec<String> = found.iter().map(|(_, addr, ..)| addr.clone()).collect();
    if let Ok(mut slot) = discovered.lock() {
        *slot = addrs.clone();
    }
    let text = if found.is_empty() {
        "No devices found".to_owned()
    } else {
        format!("{} found | pick one, press Connect", found.len())
    };
    let fill = autofill.then(|| addrs.first().cloned()).flatten();
    set_discovery(weak, text, fill);
    // Progressive reveal: first row now, the rest 120ms apart. Small LANs
    // (1-2 machines) finish in a blink; the animation still reads. Every
    // publish bumps a generation counter and the reveal steps check it:
    // without the guard, a slow reveal from an older scan could resurrect
    // labels after a newer scan (e.g. an empty one proving a peer gone)
    // had already cleared the list.
    let generation = DISCOVERY_GEN.fetch_add(1, std::sync::atomic::Ordering::SeqCst) + 1;
    let labels: Vec<String> = found.into_iter().map(|(label, ..)| label).collect();
    let first_labels: Vec<String> = labels.iter().take(1).cloned().collect();
    let _ = slint::invoke_from_event_loop({
        let weak = weak.clone();
        move || {
            if DISCOVERY_GEN.load(std::sync::atomic::Ordering::SeqCst) != generation {
                return;
            }
            if let Some(ui) = weak.upgrade() {
                let first: Vec<SharedString> = first_labels
                    .iter()
                    .map(|label| SharedString::from(label.clone()))
                    .collect();
                ui.set_discovered_labels(slint::ModelRc::new(slint::VecModel::from(first)));
                ui.set_discovered_index(0);
            }
        }
    });
    if labels.len() > 1 {
        let weak_reveal = weak.clone();
        std::thread::spawn(move || {
            for end in 2..=labels.len() {
                std::thread::sleep(std::time::Duration::from_millis(120));
                if DISCOVERY_GEN.load(std::sync::atomic::Ordering::SeqCst) != generation {
                    break;
                }
                let partial: Vec<SharedString> = labels[..end]
                    .iter()
                    .map(|label| SharedString::from(label.clone()))
                    .collect();
                let done = slint::invoke_from_event_loop({
                    let weak_reveal = weak_reveal.clone();
                    move || {
                        if DISCOVERY_GEN.load(std::sync::atomic::Ordering::SeqCst) != generation {
                            return;
                        }
                        if let Some(ui) = weak_reveal.upgrade() {
                            ui.set_discovered_labels(slint::ModelRc::new(slint::VecModel::from(
                                partial,
                            )));
                        }
                    }
                });
                if done.is_err() {
                    break;
                }
            }
        });
    } else if labels.is_empty() {
        let _ = slint::invoke_from_event_loop({
            let weak = weak.clone();
            move || {
                if let Some(ui) = weak.upgrade() {
                    ui.set_discovered_labels(slint::ModelRc::new(slint::VecModel::from(Vec::<
                        SharedString,
                    >::new(
                    ))));
                }
            }
        });
    }
}

/// Dialable fallback for a queued link address: keep the host, use the
/// standard daemon port. Queued addresses from older daemons may carry the
/// socket's ephemeral source port (dialling it back times out forever), so
/// the last-resort dial is host:42110 — always the right shape on a LAN
/// (custom ports still resolve via the session registries tried first).
/// Pure for tests.
fn dialable_host_port(queued: &str) -> Option<String> {
    let queued = queued.trim();
    if queued.is_empty() {
        return None;
    }
    let host = queued
        .rsplit_once(':')
        .map(|(host, _)| host)
        .unwrap_or(queued);
    let host = host.trim().trim_matches(|char| char == '[' || char == ']');
    if host.is_empty() {
        return None;
    }
    Some(format!("{host}:{}", kvm_protocol::DEFAULT_PORT))
}

/// Show/hide the Connect-tab nearby-devices card and its scanning state.
/// The ✕ hides (cancels) the card; any Scan re-shows it.
fn set_discovery_card(weak: &slint::Weak<AppWindow>, visible: bool) {
    let _ = slint::invoke_from_event_loop({
        let weak = weak.clone();
        move || {
            if let Some(ui) = weak.upgrade() {
                ui.set_discovery_card_visible(visible);
            }
        }
    });
}

fn set_discovery_scanning(weak: &slint::Weak<AppWindow>, scanning: bool) {
    SPINNER_SCAN_ACTIVE.store(scanning, std::sync::atomic::Ordering::Release);
    if scanning {
        ensure_spinner_ticker(weak);
    }
    let _ = slint::invoke_from_event_loop({
        let weak = weak.clone();
        move || {
            if let Some(ui) = weak.upgrade() {
                ui.set_discovery_scanning(scanning);
            }
        }
    });
}

fn data_dir() -> PathBuf {
    if let Ok(path) = std::env::var("THEKVM_DATA_DIR") {
        return PathBuf::from(path);
    }
    kvm_core::Config::default_path().unwrap_or_else(|| PathBuf::from("."))
}

/// The UI keeps its temporary discovery identity in the logged-in user's
/// config directory, while the production daemon owns its privileged state in
/// /var/lib/thekvm. Allow a dedicated override for packaged deployments and
/// retain THEKVM_DATA_DIR for single-user development setups.
#[cfg(unix)]
fn control_data_dir() -> PathBuf {
    if let Ok(path) = std::env::var("THEKVM_CONTROL_DATA_DIR") {
        return PathBuf::from(path);
    }
    if let Ok(path) = std::env::var("THEKVM_DATA_DIR") {
        return PathBuf::from(path);
    }
    #[cfg(target_os = "linux")]
    return PathBuf::from("/var/lib/thekvm");
    #[cfg(target_os = "freebsd")]
    return PathBuf::from("/var/db/thekvm");
    #[cfg(not(any(target_os = "linux", target_os = "freebsd")))]
    data_dir()
}

fn fallback_node_name() -> String {
    std::env::var("COMPUTERNAME")
        .or_else(|_| std::env::var("HOSTNAME"))
        .unwrap_or_else(|_| "thekvm-ui".into())
}

fn normalize_addr(address: &str) -> Result<SocketAddr> {
    if let Ok(addr) = address.parse() {
        return Ok(addr);
    }
    let address = if address.contains(':') {
        address.to_string()
    } else {
        format!("{address}:42110")
    };
    address
        .to_socket_addrs()?
        .next()
        .context("address resolved to nothing")
}

fn peer_fingerprint(conn: &quinn::Connection) -> Result<String> {
    let identity = conn.peer_identity().context("no peer certificate")?;
    let certs = identity
        .downcast::<Vec<rustls_pki_types::CertificateDer<'static>>>()
        .map_err(|_| anyhow::anyhow!("unexpected peer identity type"))?;
    let leaf = certs.first().context("empty cert chain")?;
    let mut hasher = Sha256::new();
    hasher.update(leaf.as_ref());
    let fingerprint: [u8; 32] = hasher.finalize().into();
    Ok(fingerprint
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect())
}

#[cfg(test)]
mod tests {
    use super::{
        active_session_addr_for, address_host, address_styled_text, autoconnect_banned,
        ban_autoconnect_permanent, clear_autoconnect_ban, dialable_host_port,
        edge_choice_from_index, edge_choice_index, edge_name, keep_live_epoch, legacy_auto_peer,
        mode_mismatch_guidance, pair_status_text, parse_ban_epoch, reciprocal_peer_side,
        replace_active_session_addrs, should_dial_back, underlined_address_markup,
    };
    use kvm_core::{DoubleEdgeStyle, EdgeMode};

    #[test]
    fn poll_marks_offline_only_after_sustained_failures() {
        // Transient misses (busy pipe, mid-restart endpoint) must not
        // flip the banner or clear live session state.
        assert!(!super::poll_should_mark_offline(0));
        assert!(!super::poll_should_mark_offline(1));
        assert!(!super::poll_should_mark_offline(2));
        assert!(super::poll_should_mark_offline(3));
        assert!(super::poll_should_mark_offline(60));
    }

    #[test]
    fn permanent_autoconnect_ban_survives_explicit_disconnect_cycle() {
        // Host-part normalization matches the dial-back tombstones: any
        // address form for the same device is banned the same way.
        let with_port = "192.0.2.77:42110";
        ban_autoconnect_permanent(with_port);
        assert!(autoconnect_banned(with_port));
        assert!(autoconnect_banned("192.0.2.77"));
        assert!(!autoconnect_banned("192.0.2.78:42110"));
        // One manual Connect clears the ban for that peer only.
        clear_autoconnect_ban(with_port);
        assert!(!autoconnect_banned(with_port));
        assert!(!autoconnect_banned("192.0.2.77"));
        // Re-ban works and is idempotent.
        ban_autoconnect_permanent("192.0.2.77");
        ban_autoconnect_permanent(with_port);
        assert!(autoconnect_banned(with_port));
        clear_autoconnect_ban("192.0.2.77:42110");
        assert!(!autoconnect_banned("192.0.2.77:42110"));
    }

    #[test]
    fn compare_screen_names_peer_and_code() {
        let text = pair_status_text("mint", "862077", false);
        assert!(text.contains("mint"), "{text}");
        assert!(text.contains("862077"), "{text}");
        assert!(!text.contains("not accepted"), "{text}");
    }

    #[test]
    fn rejected_typed_code_says_so_instead_of_implying_a_popup() {
        let text = pair_status_text("mint", "862077", true);
        assert!(text.contains("not accepted"), "{text}");
        assert!(text.contains("862077"), "{text}");
    }

    #[test]
    fn edge_names_are_plain_words() {
        assert_eq!(edge_name(kvm_core::Edge::Left), "left");
        assert_eq!(edge_name(kvm_core::Edge::Right), "right");
        assert_eq!(edge_name(kvm_core::Edge::Top), "top");
        assert_eq!(edge_name(kvm_core::Edge::Bottom), "bottom");
    }

    #[test]
    fn edge_choices_round_trip_through_button_indices() {
        assert_eq!(
            edge_choice_index(EdgeMode::Single, DoubleEdgeStyle::Mirror),
            0
        );
        assert_eq!(
            edge_choice_index(EdgeMode::Double, DoubleEdgeStyle::Mirror),
            1
        );
        assert_eq!(
            edge_choice_from_index(1),
            (EdgeMode::Double, DoubleEdgeStyle::Mirror)
        );
        assert_eq!(
            edge_choice_from_index(99),
            (EdgeMode::Single, DoubleEdgeStyle::Mirror)
        );
    }

    #[test]
    fn dial_back_arms_only_live_links_we_may_drive() {
        use kvm_core::Mode::{Bidirectional, ClientOnly, ServerClient};
        // May drive + no ceremony: arm.
        assert!(should_dial_back(Bidirectional, false));
        assert!(should_dial_back(ServerClient, false));
        // Receiver-only must never drive back.
        assert!(!should_dial_back(ClientOnly, false));
        // An open pairing ceremony is never hijacked.
        assert!(!should_dial_back(Bidirectional, true));
        assert!(!should_dial_back(ClientOnly, true));
    }

    #[test]
    fn double_connect_tie_break_keeps_one_epoch_on_both_sides() {
        // Lower epoch wins everywhere: the side holding it keeps its live
        // child, the side holding the higher one adopts. Same comparison
        // on the same pair, so concurrent Connects converge instead of
        // both sides killing each other's session forever.
        assert!(keep_live_epoch(100, 200));
        assert!(!keep_live_epoch(200, 100));
        assert!(!keep_live_epoch(100, 100));
    }

    #[test]
    fn peer_sides_are_reciprocal_on_both_machines() {
        use kvm_core::Edge;
        assert_eq!(reciprocal_peer_side("aa", "bb"), Edge::Right);
        assert_eq!(reciprocal_peer_side("bb", "aa"), Edge::Left);
        assert_eq!(reciprocal_peer_side("AA", "bb"), Edge::Right);
        assert_ne!(
            reciprocal_peer_side("AA", "bb"),
            reciprocal_peer_side("bb", "aa"),
            "sides must be opposite, never both right"
        );
    }

    #[test]
    fn legacy_auto_shape_is_detected_and_only_that_shape() {
        let fp = "ab".repeat(32);
        let layout = kvm_core::Layout::pair_default("me", "peer", &fp);
        assert_eq!(legacy_auto_peer(&layout), Some(fp.as_str()));
        let mut placed_left = layout.clone();
        placed_left
            .place_peer(&fp, kvm_core::Edge::Left)
            .expect("place left");
        assert_eq!(
            legacy_auto_peer(&placed_left),
            None,
            "user-placed left is truth"
        );
        let mut three = layout.clone();
        let mut extra = layout.self_screen().expect("self").clone();
        extra.id = kvm_core::ScreenId(3);
        extra.name = "third".into();
        extra.x = 2;
        three.screens.push(extra);
        assert_eq!(
            legacy_auto_peer(&three),
            None,
            "three screens is a custom layout"
        );
    }

    #[test]
    fn dial_fallback_never_dials_an_ephemeral_port() {
        // An older daemon queued the socket's ephemeral source port: the
        // fallback keeps the host and restores the standard daemon port.
        assert_eq!(
            dialable_host_port("192.168.1.6:65274").as_deref(),
            Some("192.168.1.6:42110")
        );
        assert_eq!(dialable_host_port(""), None);
        assert_eq!(dialable_host_port("   "), None);
    }

    #[test]
    fn layout_side_reports_peer_position() {
        let fp = "ee".repeat(32);
        let layout = kvm_core::Layout::pair_default("me", "peer", &fp);
        assert_eq!(layout.side_of_peer(&fp), Some(kvm_core::Edge::Right));
        assert_eq!(layout.side_of_peer(&"ff".repeat(32)), None);
        let empty = kvm_core::Layout::default();
        assert_eq!(empty.side_of_peer(&fp), None);
    }

    #[test]
    fn canonical_default_numbers_self_one_on_every_machine() {
        // Both sides write the same shape; routing is by name, so no
        // mirror/migration step exists anymore.
        let fp = "ee".repeat(32);
        let layout = kvm_core::Layout::pair_default("me", "peer", &fp);
        assert_eq!(layout.self_screen, Some(kvm_core::SELF_SCREEN_ID));
        assert_eq!(
            layout
                .screen_by_name("peer")
                .and_then(|s| s.peer_fingerprint.clone()),
            Some(fp)
        );
        assert_eq!(layout.validate(), Ok(()));
    }

    #[test]
    fn ban_epoch_parses_the_shared_contract() {
        // Outer None = not a ban line; inner None = ban without epoch.
        assert_eq!(
            parse_ban_epoch("ban 16824951138575866452 (link ended by the other side)"),
            Some(Some(16824951138575866452))
        );
        assert_eq!(
            parse_ban_epoch("ban none (link ended by the other side)"),
            Some(None)
        );
        assert_eq!(parse_ban_epoch("ban"), Some(None));
        assert_eq!(parse_ban_epoch("link ended by the other side"), None);
        assert_eq!(parse_ban_epoch("bandwidth exceeded"), None);
        assert_eq!(parse_ban_epoch("interrupted"), None);
    }

    #[test]
    fn mode_mismatch_names_which_side_to_change() {
        let peer = mode_mismatch_guidance(
            "peer rejected session: this node is configured as controller-only",
            "192.168.1.8:42110",
        )
        .unwrap();
        assert!(peer.contains("192.168.1.8:42110"));
        assert!(peer.contains("Both ways"));
        let local = mode_mismatch_guidance(
            "receiver-only mode cannot initiate an input session",
            "192.168.1.8:42110",
        )
        .unwrap();
        assert!(local.contains("THIS computer"));
        assert!(local.contains("Disconnect"));
        assert!(mode_mismatch_guidance("peer is not paired", "x").is_none());
        assert!(mode_mismatch_guidance("link ended by this computer", "x").is_none());
    }

    #[test]
    fn log_ranks_classify_journal_lines() {
        assert_eq!(
            super::log_line_rank("2026-12-12T00:00:00Z ERROR kvm: boom"),
            3
        );
        assert_eq!(
            super::log_line_rank("2026-12-12T00:00:00Z WARN kvm: careful"),
            2
        );
        assert_eq!(
            super::log_line_rank("2026-12-12T00:00:00Z INFO kvm: fine"),
            1
        );
        assert_eq!(
            super::log_line_rank("2026-12-12T00:00:00Z DEBUG kvm: chatty"),
            0
        );
        // Continuation lines (no level token) stay at INFO so they are
        // not silently dropped by the Info/Warning filters.
        assert_eq!(super::log_line_rank("    at crate::foo (foo.rs:1)"), 1);
        // The level filter ordering the Logs canvas uses.
        assert!(super::log_line_rank("ERROR x") >= super::log_line_rank("WARN x"));
        assert!(super::log_line_rank("WARN x") >= super::log_line_rank("INFO x"));
    }

    #[test]
    fn logs_noise_filter_keeps_only_important_lines() {
        // Heartbeat chatter is stripped at INFO rank...
        assert!(super::log_line_is_noise(
            1,
            "1797\tclipboard relay: offered local text (93 bytes)"
        ));
        assert!(super::log_line_is_noise(
            1,
            "2026-12-12 INFO poll: first status ok (3 peers)"
        ));
        assert!(super::log_line_is_noise(
            1,
            "presence: daemon lease held; this computer is discoverable"
        ));
        // ...connection/crossing/session lines stay...
        assert!(!super::log_line_is_noise(
            1,
            "2026-12-12 INFO kvm_daemon::service: edge push reaches router; opening crossing"
        ));
        assert!(!super::log_line_is_noise(
            1,
            "crossing record: homecoming warp target_x=8 verified_ok=true"
        ));
        assert!(!super::log_line_is_noise(
            1,
            "session verified with peerDESKTOP at 192.168.1.12"
        ));
        // ...and WARN/ERROR always pass, even when they mention noise words.
        assert!(!super::log_line_is_noise(
            3,
            "ERROR clipboard relay: exploded"
        ));
        assert!(!super::log_line_is_noise(
            2,
            "WARN poll: status endpoint unreachable"
        ));
    }

    #[test]
    fn merged_display_address_joins_lan_then_tailscale_once() {
        // Book/session holds the LAN address; discovery saw LAN + Tailscale.
        assert_eq!(
            super::merge_addresses_for_display(
                "192.168.1.12:42110",
                &[
                    "100.80.29.41:42110".to_owned(),
                    "192.168.1.12:42110".to_owned(),
                ],
            ),
            "192.168.1.12:42110 | 100.80.29.41:42110"
        );
        // Base is Tailscale, discovery found the LAN address: LAN still first.
        assert_eq!(
            super::merge_addresses_for_display(
                "100.80.29.41:42110",
                &["192.168.1.12:42110".to_owned()],
            ),
            "192.168.1.12:42110 | 100.80.29.41:42110"
        );
        // Already-joined base (second refresh pass) never duplicates.
        assert_eq!(
            super::merge_addresses_for_display(
                "192.168.1.12:42110 | 100.80.29.41:42110",
                &["192.168.1.12:42110".to_owned()],
            ),
            "192.168.1.12:42110 | 100.80.29.41:42110"
        );
        assert_eq!(super::merge_addresses_for_display("", &[]), "");
    }

    #[test]
    fn local_addresses_pin_default_route_first() {
        use std::net::Ipv4Addr;
        let lan = Ipv4Addr::new(192, 168, 1, 12);
        let tailscale = Ipv4Addr::new(100, 90, 53, 28);
        // Discovery ordering already puts LAN before Tailscale.
        assert_eq!(
            super::order_local_addresses(Some(lan), vec![lan, tailscale]),
            vec![lan, tailscale]
        );
        // Another private network sorting earlier must not displace the
        // default-route LAN from the primary/invite slot.
        let other = Ipv4Addr::new(10, 134, 47, 142);
        assert_eq!(
            super::order_local_addresses(Some(lan), vec![other, lan, tailscale]),
            vec![lan, other, tailscale]
        );
        // Without a route answer the given order stays untouched.
        assert_eq!(
            super::order_local_addresses(None, vec![other, lan]),
            vec![other, lan]
        );
    }

    #[test]
    fn address_host_handles_ipv4_hostname_and_bracketed_ipv6() {
        assert_eq!(address_host("192.168.1.12:42110"), "192.168.1.12");
        assert_eq!(address_host(" 100.80.29.41:42110 "), "100.80.29.41");
        assert_eq!(address_host("mint.local:42120"), "mint.local");
        assert_eq!(address_host("[fe80::1]:42110"), "[fe80::1]");
        assert_eq!(address_host("fe80::1"), "fe80::1");
        assert_eq!(address_host(""), "");
    }

    #[test]
    fn active_address_underlines_matching_endpoint() {
        let joined = "192.168.1.12:42110 | 100.80.29.41:42110";
        // No highlight when disconnected / no active endpoint.
        assert_eq!(underlined_address_markup(joined, None), None);
        assert_eq!(underlined_address_markup(joined, Some("  ")), None);
        // Exact active match underlines the surviving endpoint and escapes
        // every punctuation char so rendered text is byte-for-byte correct.
        let markup = underlined_address_markup(joined, Some("100.80.29.41:42110")).unwrap();
        assert_eq!(
            markup,
            r"192\.168\.1\.12\:42110 \| <u>100\.80\.29\.41\:42110</u>"
        );
        assert!(slint::StyledText::from_markdown(&markup).is_ok());
        // Connected single-address rows underline their live endpoint too
        // (every connected device shows the exact address in use).
        assert_eq!(
            underlined_address_markup("192.168.1.12:42110", Some("192.168.1.12:42110")),
            Some(r"<u>192\.168\.1\.12\:42110</u>".to_owned())
        );
        assert_eq!(
            underlined_address_markup("192.168.1.12:42110", Some("10.0.0.9:42110")),
            None
        );
        // Port variation still matches the same host.
        assert_eq!(
            underlined_address_markup(joined, Some("192.168.1.12:50000")),
            Some(r"<u>192\.168\.1\.12\:42110</u> \| 100\.80\.29\.41\:42110".to_owned())
        );
        // IPv6 brackets are not split at the internal colons.
        let v6 = "[fe80::1]:42110 | [fd00::2]:42110";
        let v6_markup = underlined_address_markup(v6, Some("[fd00::2]:9999")).unwrap();
        assert!(v6_markup.starts_with(r"\[fe80\:\:1\]\:42110 \| <u>\[fd00\:\:2\]\:42110</u>"), "{v6_markup}");
        assert!(slint::StyledText::from_markdown(&v6_markup).is_ok());
        // Markdown-sensitive punctuation in a hostname is escaped and parses.
        let odd = "host_name:42110 | 10.0.0.1:42110";
        let odd_markup = underlined_address_markup(odd, Some("10.0.0.1:42110")).unwrap();
        assert_eq!(
            odd_markup,
            r"host\_name\:42110 \| <u>10\.0\.0\.1\:42110</u>"
        );
        assert!(slint::StyledText::from_markdown(&odd_markup).is_ok());
    }

    #[test]
    fn address_styled_text_stays_plain_without_a_highlight() {
        let joined = "192.168.1.12:42110 | 100.80.29.41:42110";
        // Disconnected rows are plain text, never markdown.
        assert_eq!(
            address_styled_text(joined, None),
            slint::StyledText::from_plain_text(joined)
        );
        assert_eq!(
            address_styled_text("", None),
            slint::StyledText::from_plain_text("—")
        );
        // Connected single-address rows get the parsed underline markup too.
        let single = "192.168.1.12:42110";
        assert_eq!(
            address_styled_text(single, Some(single)),
            slint::StyledText::from_markdown(r"<u>192\.168\.1\.12\:42110</u>").unwrap()
        );
        // Unmatched/invalid active addresses stay plain.
        assert_eq!(
            address_styled_text(single, Some("10.0.0.9:42110")),
            slint::StyledText::from_plain_text(single)
        );
        // Multi-address connected rows get the parsed underline markup.
        let markup = underlined_address_markup(joined, Some("100.80.29.41:42110")).unwrap();
        assert_eq!(
            address_styled_text(joined, Some("100.80.29.41:42110")),
            slint::StyledText::from_markdown(&markup).unwrap()
        );
    }

    #[test]
    fn active_session_addresses_are_tracked_per_fingerprint() {
        let fp = "ab".repeat(32);
        let session = kvm_protocol::control::ActiveSession {
            fingerprint_hex: fp.to_ascii_uppercase(),
            node_name: "peer".into(),
            address: "100.80.29.41:42110".into(),
            link_id: Some(7),
            kind: kvm_core::ClientKind::Desktop,
            input_events: 0,
            driving: false,
            last_input_age_ms: None,
        };
        assert!(replace_active_session_addrs(&[session.clone()]));
        assert_eq!(
            active_session_addr_for(&fp).as_deref(),
            Some("100.80.29.41:42110")
        );
        assert_eq!(
            super::merged_display_address(&fp, "192.168.1.12:42110"),
            "192.168.1.12:42110 | 100.80.29.41:42110"
        );
        // Same snapshot is a no-op (no roster churn every poll).
        assert!(!replace_active_session_addrs(&[session]));
        // Empty sessions / daemon offline clear the map.
        assert!(replace_active_session_addrs(&[]));
        assert_eq!(active_session_addr_for(&fp), None);
    }
}
