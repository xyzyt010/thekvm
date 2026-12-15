// TheKVM — Variant A ("light minimal") desktop UI prototype.
//
// Screens-only scope: this binary owns a small, clearly-delimited mock
// backend (the `State` struct + callback handlers below) that drives the
// Slint models exactly the way a real daemon IPC layer would later:
//   connect-selected / connect-by-address -> pairing dialog
//   confirm-dialog                        -> pin peer, mark connected
//   remove-trusted / save-rename          -> peer book edits
//   move-grid-peer                        -> spatial layout edits
// Replacing the mock with control-pipe IPC is a localized change in this
// file; the .slint screens already speak in these terms.
//
// Trivial real wiring already in place:
//   * computer name / role / edge mode / clipboard / toggles seed from
//     kvm_core::Config (the same config.json kvm-ui reads),
//   * the local address comes from the OS routing table + the config
//     listen port (kvm_protocol::DEFAULT_PORT is the fallback),
//   * pairing codes are the real derivation
//     (kvm_protocol::pairing::verification_code), and this computer's
//     rotating pairing code is station_pairing_code(...),
//   * nearby-device role labels use kvm_protocol::discovery::role_label.

// GUI subsystem on Windows so double-clicking never flashes a console.
#![cfg_attr(target_os = "windows", windows_subsystem = "windows")]

slint::include_modules!();

use slint::{ComponentHandle, ModelRc, SharedString, VecModel};
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::{SystemTime, UNIX_EPOCH};

use kvm_core::{Config, EdgeMode, Mode};

/// Mock local identity fingerprint (64 hex chars, like a real cert pin).
/// A real build would load `Identity::load_or_create` and use
/// `fingerprint_hex()` here instead.
const LOCAL_FINGERPRINT: &str = "3f9ac41d7b2e8056c1d94a72f6b30e58d94c17a82b65e0f3a49c8d27b51e604a";
const STUDIO_FP: &str = "9be27d04f1a638c52e8b40d79ac5e13f07b29d6814520ef9c36a87d05b2149e3";
const LAPTOP_FP: &str = "51cd82a9e4701bf63d92f507a1c86e24b9d53f0a7214c8e65d9032bf17a64cd8";
const LIVING_FP: &str = "c70a35e81f94b2d6083f51a97e4c02b65d8193f27a54c06e91bd482f5d7309a6";
const PIXEL_FP: &str = "248d06f3b51a97e4c2083f51a97e4c02b65d8193f27a54c06e91bd482f5d73f3";

/// One nearby (discovered) device as the mock backend knows it. The
/// `mode` is backend-only state; the UI model carries its label.
#[derive(Clone)]
struct DeviceRec {
    name: String,
    address: String,
    fingerprint: String,
    mode: Mode,
}

/// The whole mock backend state, in one place.
#[derive(Clone)]
struct State {
    devices: Vec<DeviceRec>,
    trusted: Vec<TrustedPeer>,
    grid: Vec<GridPeer>,
    /// Computer whose pairing dialog is open, if any.
    dialog_fp: String,
    dialog_name: String,
    dialog_address: String,
}

fn s(text: impl Into<String>) -> SharedString {
    SharedString::from(text.into())
}

fn role_display(mode_index: i32) -> &'static str {
    match mode_index {
        1 => "Server",
        2 => "Client",
        _ => "Both ways",
    }
}

/// Dialog digit boxes: the real six-digit verification code, split.
fn code_digits(code: &str) -> Vec<SharedString> {
    let mut digits: Vec<String> = code.chars().map(|c| c.to_string()).collect();
    while digits.len() < 6 {
        digits.push("0".into());
    }
    digits.truncate(6);
    digits.into_iter().map(SharedString::from).collect()
}

fn set_notice(ui: &AppWindow, text: &str) {
    ui.set_status_notice(s(text.to_string()));
}

/// Push every model from `state` into the UI (the mock "sync" step a real
/// daemon poll would perform).
fn apply_models(ui: &AppWindow, state: &State) {
    let nearby: Vec<NearbyDevice> = state
        .devices
        .iter()
        .map(|d| NearbyDevice {
            name: s(d.name.clone()),
            address: s(d.address.clone()),
            fingerprint: s(d.fingerprint.clone()),
            role_label: s(kvm_protocol::discovery::role_label(d.mode).to_string()),
        })
        .collect();
    let labels: Vec<SharedString> = state
        .devices
        .iter()
        .map(|d| s(format!("{} | {}", d.name, d.address)))
        .collect();
    ui.set_nearby_devices(ModelRc::new(VecModel::from(nearby)));
    ui.set_device_labels(ModelRc::new(VecModel::from(labels)));
    ui.set_trusted_peers(ModelRc::new(VecModel::from(state.trusted.clone())));
    ui.set_grid_peers(ModelRc::new(VecModel::from(state.grid.clone())));
    ui.set_connected_peers(ModelRc::new(VecModel::from(connected_rows(state))));
    // Android controllers: unnumbered dash rows ("name | address").
    let androids: Vec<SharedString> = state
        .trusted
        .iter()
        .filter(|peer| peer.is_android && peer.connected)
        .map(|peer| s(format!("{} | {}", peer.name, peer.address)))
        .collect();
    ui.set_connected_androids(ModelRc::new(VecModel::from(androids)));
    let advanced = state
        .trusted
        .iter()
        .map(|p| {
            format!(
                "{} | {} | {}…",
                p.name,
                p.address,
                p.fingerprint.chars().take(16).collect::<String>()
            )
        })
        .collect::<Vec<_>>()
        .join("\n");
    ui.set_trusted_advanced_text(s(advanced));
}

/// Connected-device rows derived from the trusted book: desktops with a
/// live link, numbered in book order (This computer is 0, peers 1, 2 …).
fn connected_rows(state: &State) -> Vec<ConnectedPeer> {
    let mut rows = Vec::new();
    for (index, peer) in state.trusted.iter().enumerate() {
        if peer.connected && !peer.is_android {
            rows.push(ConnectedPeer {
                name: peer.name.clone(),
                address: peer.address.clone(),
                number: (index + 1) as i32,
                fingerprint: peer.fingerprint.clone(),
                driving: peer.active,
            });
        }
    }
    rows
}

/// Recompute lit crossing edges from grid adjacency.
fn recompute_edges(grid: &mut [GridPeer]) {
    let placed: Vec<(i32, i32, SharedString)> = grid
        .iter()
        .map(|p| (p.col, p.row, p.fingerprint.clone()))
        .collect();
    for peer in grid.iter_mut() {
        let has = |col: i32, row: i32| {
            placed
                .iter()
                .any(|(c, r, fp)| *c == col && *r == row && *fp != peer.fingerprint)
        };
        peer.edge_left = has(peer.col - 1, peer.row);
        peer.edge_right = has(peer.col + 1, peer.row);
        peer.edge_top = has(peer.col, peer.row - 1);
        peer.edge_bottom = has(peer.col, peer.row + 1);
    }
}

/// Open a pairing/link dialog with the REAL verification-code derivation.
fn open_dialog(ui: &AppWindow, state: &mut State, kind: &str, name: &str, address: &str, fp: &str) {
    let code = kvm_protocol::pairing::verification_code(LOCAL_FINGERPRINT, fp);
    state.dialog_fp = fp.to_string();
    state.dialog_name = name.to_string();
    state.dialog_address = address.to_string();
    ui.set_dialog_kind(s(kind.to_string()));
    ui.set_dialog_peer_name(s(name.to_string()));
    ui.set_dialog_peer_address(s(address.to_string()));
    ui.set_dialog_code_digits(ModelRc::new(VecModel::from(code_digits(&code))));
}

/// Mark one peer connected in every model (trusted book, connected rows,
/// grid cursor dots). This computer starts out driving it in the mock so
/// the green cursor dot is visible in screenshots.
fn mark_connected(ui: &AppWindow, state: &mut State, name: &str, address: &str, fp: &str) {
    if !state.trusted.iter().any(|p| p.fingerprint == fp) {
        state.trusted.push(TrustedPeer {
            name: s(name.to_string()),
            address: s(address.to_string()),
            fingerprint: s(fp.to_string()),
            is_android: false,
            connected: true,
            active: true,
        });
    }
    for peer in state.trusted.iter_mut() {
        peer.connected = peer.fingerprint == fp;
        peer.active = peer.fingerprint == fp;
    }
    if !state.grid.iter().any(|p| p.fingerprint == fp) {
        state.grid.push(GridPeer {
            name: s(name.to_string()),
            address: s(address.to_string()),
            fingerprint: s(fp.to_string()),
            col: 2,
            row: 1,
            is_self: false,
            active: true,
            edge_left: false,
            edge_right: false,
            edge_top: false,
            edge_bottom: false,
        });
        recompute_edges(&mut state.grid);
    }
    for peer in state.grid.iter_mut() {
        peer.active = if peer.is_self { false } else { peer.fingerprint == fp };
    }
    ui.set_connected(true);
    ui.set_cursor_on_local(false);
    ui.set_session_text(s(format!(
        "Connected | {} | {}",
        name,
        role_display(ui.get_mode_index())
    )));
    apply_models(ui, state);
}

fn disconnect_all(ui: &AppWindow, state: &mut State) {
    for peer in state.trusted.iter_mut() {
        peer.connected = false;
        peer.active = false;
    }
    for peer in state.grid.iter_mut() {
        peer.active = peer.is_self;
    }
    ui.set_connected(false);
    ui.set_cursor_on_local(true);
    ui.set_session_text(s("Not connected".to_string()));
    apply_models(ui, state);
}

fn remove_trusted(ui: &AppWindow, state: &mut State, fp: &str) {
    let removed_name = state
        .trusted
        .iter()
        .find(|p| p.fingerprint == fp)
        .map(|p| p.name.to_string());
    state.trusted.retain(|p| p.fingerprint != fp);
    state.grid.retain(|p| p.fingerprint != fp);
    if ui.get_pending_delete_fp() == fp {
        ui.set_pending_delete_fp(s(""));
    }
    if ui.get_details_peer_fp() == fp {
        ui.set_details_peer_fp(s(""));
    }
    if ui.get_row_menu_fp() == fp {
        ui.set_row_menu_fp(s(""));
    }
    if connected_rows(state).is_empty() {
        disconnect_all(ui, state);
    } else {
        apply_models(ui, state);
    }
    set_notice(
        ui,
        &format!(
            "Removed {} (mock revocation)",
            removed_name.unwrap_or_else(|| "computer".into())
        ),
    );
}

/// Mock log tail, level-filtered (0 all, 1 info+, 2 warning+, 3 error).
fn mock_logs(level: i32) -> String {
    const LINES: [(&str, &str); 11] = [
        ("INFO", "thekvm-ui-alt-a started (Variant A, screens prototype)"),
        ("INFO", "config loaded | discovery listing ready (mock)"),
        ("DEBUG", "mock scan complete | nearby devices listed"),
        ("INFO", "peer book loaded | trusted computers listed"),
        ("WARN", "manual control available on the Connect page"),
        ("INFO", "link epoch minted (mock)"),
        ("ERROR", "simulated: peer timed out during (mock) handshake"),
        ("INFO", "clipboard limit applied"),
        ("WARN", "hotkey switching available (Ctrl+Shift+number)"),
        ("DEBUG", "grid layout applied (mock)"),
        ("INFO", "ui ready"),
    ];
    let keep = |line_level: &str| match level {
        1 => line_level != "DEBUG",
        2 => matches!(line_level, "WARN" | "ERROR"),
        3 => line_level == "ERROR",
        _ => true,
    };
    LINES
        .iter()
        .filter(|(lvl, _)| keep(lvl))
        .map(|(lvl, msg)| format!("09:12:{:02} {}  {}", 4 + LINES.iter().position(|l| l.1 == *msg).unwrap_or(0), lvl, msg))
        .collect::<Vec<_>>()
        .join("\n")
}

/// Same data-dir convention as kvm-ui (THEKVM_DATA_DIR override).
fn data_dir() -> PathBuf {
    if let Ok(path) = std::env::var("THEKVM_DATA_DIR") {
        return PathBuf::from(path);
    }
    kvm_core::Config::default_path().unwrap_or_else(|| PathBuf::from("."))
}

/// Local LAN address via the UDP-connect trick (no packets are sent).
fn local_address(port: u16) -> String {
    let ip = std::net::UdpSocket::bind("0.0.0.0:0")
        .and_then(|socket| {
            socket.connect("192.168.0.1:80")?;
            socket.local_addr()
        })
        .map(|addr| addr.ip().to_string())
        .unwrap_or_else(|_| "127.0.0.1".into());
    format!("{ip}:{port}")
}

fn main() {
    let ui = AppWindow::new().expect("compiling the UI");
    // Explicit logical size (preferred-width alone mis-sizes under
    // fractional display scaling and clips the right side).
    ui.window().set_size(slint::LogicalSize::new(1200.0, 640.0));

    // ---- seed from the real shared config (falls back to defaults) ----
    let config_path = data_dir().join("config.json");
    let config = Config::load(&config_path).unwrap_or_default();
    let port = if config.listen_port == 0 {
        kvm_protocol::DEFAULT_PORT
    } else {
        config.listen_port
    };
    let local_addr = local_address(port);
    ui.set_device_name(s(config.device_name.clone()));
    ui.set_mode_index(match config.mode {
        Mode::Bidirectional => 0,
        Mode::ServerClient => 1,
        Mode::ClientOnly => 2,
    });
    ui.set_edge_mode_index(match config.edge_mode {
        EdgeMode::Single => 0,
        EdgeMode::Double => 1,
    });
    ui.set_lock_screen_control(config.allow_lock_screen_control);
    ui.set_hotkey_switch(config.hotkey_switch_enabled);
    ui.set_clipboard_enabled(config.clipboard_enabled);
    ui.set_clipboard_max_mb(s(config.clipboard_max_mb.to_string()));
    ui.set_reverse_scroll(config.reverse_scroll);
    ui.set_auto_discover(config.auto_discover);
    ui.set_manual_enabled(config.manual_control_enabled);
    ui.set_auto_connect(config.auto_connect_enabled);
    ui.set_startup_address(s(config.auto_connect_address.clone().unwrap_or_default()));
    ui.set_local_address(s(local_addr.clone()));
    ui.set_fingerprint(s(LOCAL_FINGERPRINT.to_string()));
    ui.set_app_version(s(env!("CARGO_PKG_VERSION").to_string()));
    ui.set_logs_path(s(data_dir().display().to_string()));

    // This computer's rotating pairing code (real derivation), shown
    // grouped as "123 456" on the Connect page manual row.
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    let station_code = kvm_protocol::pairing::station_pairing_code(LOCAL_FINGERPRINT, now);
    let grouped = if station_code.len() == 6 {
        format!("{} {}", &station_code[..3], &station_code[3..])
    } else {
        station_code
    };
    ui.set_pairing_code(s(grouped));

    // ---- mock backend state --------------------------------------------
    let mut grid = vec![
        GridPeer {
            name: s(config.device_name.clone()),
            address: s(local_addr.clone()),
            fingerprint: s(LOCAL_FINGERPRINT.to_string()),
            col: 1,
            row: 0,
            is_self: true,
            active: true,
            edge_left: false,
            edge_right: false,
            edge_top: false,
            edge_bottom: false,
        },
        GridPeer {
            name: s("Studio-PC".to_string()),
            address: s(format!("192.168.1.31:{port}")),
            fingerprint: s(STUDIO_FP.to_string()),
            col: 2,
            row: 0,
            is_self: false,
            active: false,
            edge_left: false,
            edge_right: false,
            edge_top: false,
            edge_bottom: false,
        },
        GridPeer {
            name: s("Laptop".to_string()),
            address: s(format!("192.168.1.42:{port}")),
            fingerprint: s(LAPTOP_FP.to_string()),
            col: 0,
            row: 0,
            is_self: false,
            active: false,
            edge_left: false,
            edge_right: false,
            edge_top: false,
            edge_bottom: false,
        },
        GridPeer {
            name: s("Living-room PC".to_string()),
            address: s(format!("192.168.1.57:{port}")),
            fingerprint: s(LIVING_FP.to_string()),
            col: 1,
            row: 1,
            is_self: false,
            active: false,
            edge_left: false,
            edge_right: false,
            edge_top: false,
            edge_bottom: false,
        },
    ];
    recompute_edges(&mut grid);

    let state = Arc::new(Mutex::new(State {
        devices: vec![
            DeviceRec {
                name: "Studio-PC".into(),
                address: format!("192.168.1.31:{port}"),
                fingerprint: STUDIO_FP.into(),
                mode: Mode::Bidirectional,
            },
            DeviceRec {
                name: "Laptop".into(),
                address: format!("192.168.1.42:{port}"),
                fingerprint: LAPTOP_FP.into(),
                mode: Mode::ServerClient,
            },
            DeviceRec {
                name: "Living-room PC".into(),
                address: format!("192.168.1.57:{port}"),
                fingerprint: LIVING_FP.into(),
                mode: Mode::Bidirectional,
            },
        ],
        trusted: vec![
            TrustedPeer {
                name: s("Studio-PC".to_string()),
                address: s(format!("192.168.1.31:{port}")),
                fingerprint: s(STUDIO_FP.to_string()),
                is_android: false,
                connected: false,
                active: false,
            },
            TrustedPeer {
                name: s("Laptop".to_string()),
                address: s(format!("192.168.1.42:{port}")),
                fingerprint: s(LAPTOP_FP.to_string()),
                is_android: false,
                connected: false,
                active: false,
            },
            TrustedPeer {
                name: s("Living-room PC".to_string()),
                address: s(format!("192.168.1.57:{port}")),
                fingerprint: s(LIVING_FP.to_string()),
                is_android: false,
                connected: false,
                active: false,
            },
            TrustedPeer {
                name: s("Pixel 8".to_string()),
                address: s("192.168.1.64:42112".to_string()),
                fingerprint: s(PIXEL_FP.to_string()),
                is_android: true,
                connected: true,
                active: false,
            },
        ],
        grid,
        dialog_fp: String::new(),
        dialog_name: String::new(),
        dialog_address: String::new(),
    }));
    ui.set_selected_peer_fp(s(LOCAL_FINGERPRINT.to_string()));
    ui.set_selected_peer_name(s(config.device_name.clone()));
    {
        let guard = state.lock().unwrap();
        apply_models(&ui, &guard);
    }
    ui.set_discovery_text(s(format!(
        "{} computers found on your network",
        state.lock().unwrap().devices.len()
    )));

    // ---- callbacks (the mock backend API) --------------------------------
    {
        let weak = ui.as_weak();
        let state = Arc::clone(&state);
        ui.on_discover_lan(move || {
            let Some(ui) = weak.upgrade() else { return };
            let _ = &state;
            ui.set_discovery_text(s("Scanning your network…".to_string()));
        });
    }
    {
        let weak = ui.as_weak();
        let state = Arc::clone(&state);
        ui.on_scan_finished(move || {
            let Some(ui) = weak.upgrade() else { return };
            let count = state.lock().unwrap().devices.len();
            ui.set_discovery_text(s(
                if count == 1 {
                    "1 computer found on your network".to_string()
                } else {
                    format!("{count} computers found on your network")
                },
            ));
        });
    }
    {
        let weak = ui.as_weak();
        let state = Arc::clone(&state);
        ui.on_connect_selected(move || {
            let Some(ui) = weak.upgrade() else { return };
            let mut guard = state.lock().unwrap();
            let index = ui.get_selected_device().max(0) as usize;
            let Some(device) = guard.devices.get(index).cloned() else {
                set_notice(&ui, "No device selected | press Scan first");
                return;
            };
            open_dialog(&ui, &mut guard, "outgoing", &device.name, &device.address, &device.fingerprint);
            ui.set_session_text(s("Waiting for the other computer…".to_string()));
        });
    }
    {
        let weak = ui.as_weak();
        let state = Arc::clone(&state);
        ui.on_connect_by_address(move |address: SharedString, _typed_code: SharedString| {
            let Some(ui) = weak.upgrade() else { return };
            let address = address.to_string();
            if address.trim().is_empty() {
                return;
            }
            let mut guard = state.lock().unwrap();
            // Mock: the typed address doubles as the peer fingerprint
            // input to the real code derivation. A real backend resolves
            // the peer's cert fingerprint during the handshake instead.
            open_dialog(&ui, &mut guard, "outgoing", &address, &address, &address);
            ui.set_session_text(s("Waiting for the other computer…".to_string()));
        });
    }
    {
        let weak = ui.as_weak();
        let state = Arc::clone(&state);
        ui.on_disconnect(move || {
            let Some(ui) = weak.upgrade() else { return };
            let mut guard = state.lock().unwrap();
            disconnect_all(&ui, &mut guard);
            set_notice(&ui, "Disconnected");
        });
    }
    {
        let weak = ui.as_weak();
        ui.on_role_picked(move |index: i32| {
            let Some(ui) = weak.upgrade() else { return };
            set_notice(&ui, &format!("Role: {} (applies to new links | mock)", role_display(index)));
        });
    }
    {
        let weak = ui.as_weak();
        let state = Arc::clone(&state);
        ui.on_confirm_dialog(move || {
            let Some(ui) = weak.upgrade() else { return };
            let kind = ui.get_dialog_kind().to_string();
            let mut guard = state.lock().unwrap();
            let (name, address, fp) = (
                guard.dialog_name.clone(),
                guard.dialog_address.clone(),
                guard.dialog_fp.clone(),
            );
            // A manual-address peer joins the device list too.
            if kind == "outgoing" && !guard.devices.iter().any(|d| d.fingerprint == fp) && !fp.is_empty() {
                guard.devices.push(DeviceRec {
                    name: name.clone(),
                    address: address.clone(),
                    fingerprint: fp.clone(),
                    mode: Mode::Bidirectional,
                });
            }
            ui.set_dialog_kind(s(""));
            mark_connected(&ui, &mut guard, &name, &address, &fp);
            set_notice(
                &ui,
                &match kind.as_str() {
                    "incoming-pairing" => format!("Paired with {name} (mock)"),
                    "incoming-link" => format!("Link allowed: {name} (mock)"),
                    _ => format!("Connected to {name} (mock)"),
                },
            );
        });
    }
    {
        let weak = ui.as_weak();
        ui.on_cancel_dialog(move || {
            let Some(ui) = weak.upgrade() else { return };
            let kind = ui.get_dialog_kind().to_string();
            ui.set_dialog_kind(s(""));
            if kind == "outgoing" {
                ui.set_session_text(s("Not connected".to_string()));
            }
            set_notice(
                &ui,
                match kind.as_str() {
                    "incoming-pairing" | "incoming-link" => "Request denied (mock)",
                    _ => "Pairing cancelled",
                },
            );
        });
    }
    {
        let weak = ui.as_weak();
        let state = Arc::clone(&state);
        ui.on_preview_dialog(move |kind: SharedString| {
            let Some(ui) = weak.upgrade() else { return };
            let kind = kind.to_string();
            let mut guard = state.lock().unwrap();
            // Pick a representative peer per dialog kind.
            let device = match kind.as_str() {
                "incoming-link" => guard
                    .trusted
                    .iter()
                    .find(|p| !p.is_android)
                    .map(|p| DeviceRec {
                        name: p.name.to_string(),
                        address: p.address.to_string(),
                        fingerprint: p.fingerprint.to_string(),
                        mode: Mode::Bidirectional,
                    })
                    .or_else(|| guard.devices.first().cloned()),
                "incoming-pairing" => guard.devices.get(1).or_else(|| guard.devices.first()).cloned(),
                _ => {
                    let index = ui.get_selected_device().max(0) as usize;
                    guard.devices.get(index).cloned()
                }
            };
            let Some(device) = device else {
                set_notice(&ui, "No mock peer available for this preview");
                return;
            };
            open_dialog(&ui, &mut guard, &kind, &device.name, &device.address, &device.fingerprint);
        });
    }
    {
        let weak = ui.as_weak();
        let state = Arc::clone(&state);
        ui.on_remove_trusted(move |fp: SharedString| {
            let Some(ui) = weak.upgrade() else { return };
            let mut guard = state.lock().unwrap();
            remove_trusted(&ui, &mut guard, &fp);
        });
    }
    {
        let weak = ui.as_weak();
        let state = Arc::clone(&state);
        ui.on_save_rename(move |fp: SharedString, name: SharedString| {
            let Some(ui) = weak.upgrade() else { return };
            let fp = fp.to_string();
            let name = name.to_string();
            let mut guard = state.lock().unwrap();
            for peer in guard.trusted.iter_mut() {
                if peer.fingerprint == fp {
                    peer.name = s(name.clone());
                }
            }
            for peer in guard.grid.iter_mut() {
                if peer.fingerprint == fp {
                    peer.name = s(name.clone());
                }
            }
            for device in guard.devices.iter_mut() {
                if device.fingerprint == fp {
                    device.name = name.clone();
                }
            }
            apply_models(&ui, &guard);
            set_notice(&ui, &format!("Renamed to {name} (mock)"));
        });
    }
    {
        let weak = ui.as_weak();
        let state = Arc::clone(&state);
        ui.on_revoke_by_fingerprint(move |fp: SharedString| {
            let Some(ui) = weak.upgrade() else { return };
            let fp = fp.to_string();
            let mut guard = state.lock().unwrap();
            if guard.trusted.iter().any(|p| p.fingerprint == fp) {
                ui.set_revoke_fingerprint(s(""));
                remove_trusted(&ui, &mut guard, &fp);
            } else {
                set_notice(&ui, "No trusted computer with that fingerprint");
            }
        });
    }
    {
        let weak = ui.as_weak();
        let state = Arc::clone(&state);
        ui.on_move_grid_peer(move |fp: SharedString, col: i32, row: i32| {
            let Some(ui) = weak.upgrade() else { return };
            let fp = fp.to_string();
            let mut guard = state.lock().unwrap();
            let occupied = guard
                .grid
                .iter()
                .any(|p| p.col == col && p.row == row && p.fingerprint != fp);
            if occupied {
                set_notice(&ui, "That cell is already occupied (mock)");
                return;
            }
            let mut moved = None;
            for peer in guard.grid.iter_mut() {
                if peer.fingerprint == fp {
                    peer.col = col;
                    peer.row = row;
                    moved = Some(peer.name.to_string());
                }
            }
            recompute_edges(&mut guard.grid);
            apply_models(&ui, &guard);
            if let Some(name) = moved {
                set_notice(&ui, &format!("Moved {name} (mock layout push)"));
            }
        });
    }
    {
        let weak = ui.as_weak();
        let state = Arc::clone(&state);
        ui.on_select_grid_peer(move |fp: SharedString| {
            let Some(ui) = weak.upgrade() else { return };
            let fp = fp.to_string();
            let guard = state.lock().unwrap();
            ui.set_selected_peer_fp(s(fp.clone()));
            ui.set_selected_peer_name(s(
                guard
                    .grid
                    .iter()
                    .find(|p| p.fingerprint == fp)
                    .map(|p| p.name.to_string())
                    .unwrap_or_default(),
            ));
        });
    }
    {
        let weak = ui.as_weak();
        let state = Arc::clone(&state);
        ui.on_pick_grid_peer(move |fp: SharedString| {
            let Some(ui) = weak.upgrade() else { return };
            let fp = fp.to_string();
            let guard = state.lock().unwrap();
            ui.set_selected_peer_fp(s(fp.clone()));
            let name = guard
                .grid
                .iter()
                .find(|p| p.fingerprint == fp)
                .map(|p| p.name.to_string())
                .unwrap_or_default();
            ui.set_selected_peer_name(s(name.clone()));
            if ui.get_grid_pick_fp() == fp {
                ui.set_grid_pick_fp(s(""));
                ui.set_grid_pick_name(s(""));
            } else {
                ui.set_grid_pick_fp(s(fp));
                ui.set_grid_pick_name(s(name));
            }
        });
    }
    {
        let weak = ui.as_weak();
        ui.on_refresh_logs(move || {
            let Some(ui) = weak.upgrade() else { return };
            ui.set_logs_text(s(mock_logs(ui.get_log_level())));
        });
    }

    // ---- optional landing view (handy for screenshots / smoke tests) ----
    for arg in std::env::args().skip(1) {
        match arg.as_str() {
            "onboarding" => {
                ui.set_view(s("onboarding".to_string()));
                ui.set_scanning(true);
            }
            "guide" => ui.set_view(s("guide".to_string())),
            "devices" => ui.set_view(s("devices".to_string())),
            "settings" => ui.set_view(s("settings".to_string())),
            "settings-devices" => {
                ui.set_view(s("settings".to_string()));
                ui.set_settings_tab(s("devices".to_string()));
            }
            "settings-advanced" => {
                ui.set_view(s("settings".to_string()));
                ui.set_settings_tab(s("advanced".to_string()));
            }
            "grid" => {
                ui.set_view(s("devices".to_string()));
                ui.set_grid_open(true);
            }
            "manual" => ui.set_manual_enabled(true),
            "connected" => {
                let mut guard = state.lock().unwrap();
                if let Some(device) = guard.devices.first().cloned() {
                    mark_connected(&ui, &mut guard, &device.name, &device.address, &device.fingerprint);
                }
            }
            "pairing" | "incoming" | "link" => {
                let kind = match arg.as_str() {
                    "incoming" => "incoming-pairing",
                    "link" => "incoming-link",
                    _ => "outgoing",
                };
                let mut guard = state.lock().unwrap();
                if let Some(device) = guard.devices.first().cloned() {
                    open_dialog(&ui, &mut guard, kind, &device.name, &device.address, &device.fingerprint);
                }
            }
            _ => {}
        }
    }

    ui.run().expect("running the UI");
}
