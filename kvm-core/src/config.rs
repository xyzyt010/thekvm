use crate::layout::DoubleEdgeStyle;
use serde::{Deserialize, Serialize};
use std::io::Write;
use std::path::PathBuf;

pub const MAX_DEVICE_NAME_BYTES: usize = 128;

/// Default clipboard update limit (MiB) when the config predates the
/// field. Matches the in-app default shown in Settings.
/// 16 MiB covers ordinary photos, PDFs and documents; the old 2 MiB
/// default silently refused most real file copies (every copy-paste /
/// drag-and-drop of a normal file failed), and even 8 MiB refused a
/// single modern phone photo. Larger limits stay configurable up to the
/// wire ceiling, but a copy rides the same link as input, so a very
/// large transfer can briefly pause clicks/typing.
pub const DEFAULT_CLIPBOARD_MAX_MB: u32 = 16;
/// Absolute clipboard update limit (MiB): the wire protocol hard-caps
/// here regardless of configuration (see MAX_CLIPBOARD_TEXT_BYTES).
/// Bounded by the in-memory transfer shape (a sender loads the files
/// and base64-encodes them), so deliberately not unbounded.
pub const MAX_CLIPBOARD_MAX_MB: u32 = 128;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Config {
    pub device_name: String,
    pub listen_port: u16,
    pub mode: Mode,
    /// Preferred dial transport. Cemented to UDP: the daemon always
    /// listens on both QUIC and UDP, and outbound sessions always offer
    /// the UDP motion fast path (with automatic per-packet QUIC fallback).
    /// There is no QUIC option anywhere — no UI selector, no CLI switch.
    /// Old config files without this field load as Udp; files that still
    /// carry `"transport":"Quic"` are migrated to Udp on load.
    #[serde(default)]
    pub transport: TransportProtocol,
    /// Which screen edges may open a crossing. Double (the default) opens
    /// both horizontal outer edges to the lone peer on a two-machine link
    /// (top/bottom always clamp; grids stay facing-only in every mode).
    /// Single crosses only the arranged facing edge. Old config files
    /// without this field load as Double.
    #[serde(default)]
    pub edge_mode: EdgeMode,
    #[serde(default)]
    pub layout: crate::layout::Layout,
    #[serde(default = "default_allow_lock_screen_control")]
    pub allow_lock_screen_control: bool,
    /// Pre-login / lock-screen unattended auto-connect. When a machine
    /// boots at the greeter with nobody logged in, the background service
    /// may dial its paired peer and serve the login/lock screen. Default
    /// ON (matching the Settings "Control login, lock and startup screens"
    /// switch): lock-screen control works out of the box; either side can
    /// still switch it off in Settings.
    #[serde(default = "default_allow_prelogin_auto_connect")]
    pub allow_prelogin_auto_connect: bool,
    /// Optional fixed peer for the boot-time / startup controller path.
    /// Automatically populated when pairing or connecting while
    /// `auto_connect_enabled` is true.
    #[serde(default)]
    pub auto_connect_address: Option<String>,
    /// Automatically connect to paired peers at startup (including across
    /// restarts, shutdowns, and lockscreens). Default on for all devices.
    #[serde(default = "default_auto_connect_enabled")]
    pub auto_connect_enabled: bool,
    /// Seconds of no local input after which a drive parks itself and
    /// control returns home automatically (default 0 = disabled). A drive
    /// the local user stopped touching must never hold this machine's
    /// keyboard and mouse hostage; when set, the next push re-drives
    /// instantly on the parked stream. It defaults OFF: reading or watching
    /// on the peer screen is not abandonment, and the old 10s default yanked
    /// control home mid-use (the reported "my cursor is suddenly back home").
    #[serde(default = "default_idle_home_secs")]
    pub idle_home_secs: u32,
    /// Synchronize plain text clipboard contents for ordinary logged-in
    /// sessions. Default on: both machines sync while linked. Clipboard
    /// data is user content, so either side can still switch it off in
    /// Settings; privileged pre-login input never needs it.
    #[serde(default = "default_clipboard_enabled")]
    pub clipboard_enabled: bool,
    /// Largest single clipboard update synchronized, in MiB (default 2,
    /// adjustable in Settings). Anything larger stays local. Old config
    /// files without this field load as the default.
    #[serde(default = "default_clipboard_max_mb")]
    pub clipboard_max_mb: u32,
    /// Reverse the scroll direction for outbound drive sessions from THIS
    /// machine: when true, wheel deltas captured here are negated before
    /// they reach the wire, so driving the peer scrolls the opposite way.
    /// Local scrolling is untouched; the peer needs nothing. Old config
    /// files without this field load as false (normal scroll).
    #[serde(default)]
    pub reverse_scroll: bool,
    /// Automatically scan the LAN for other TheKVM machines and list them
    /// under Devices. Default on: discovery is metadata-only (name, role,
    /// address, fingerprint) and never pairs or connects by itself — the
    /// user still picks a device and both sides still approve. Old config
    /// files without this field load as true.
    #[serde(default = "default_auto_discover")]
    pub auto_discover: bool,
    /// Double-edge entry discipline (see [`DoubleEdgeStyle`]): Mirror
    /// inverts every crossing (exit Left enters the peer at its Right
    /// edge and back), Fixed pins all entries — and returns — to one
    /// peer edge. Only matters in Double mode on a lone-peer link; old
    /// config files without this field load as Mirror.
    #[serde(default)]
    pub double_edge_style: DoubleEdgeStyle,
    /// Manual control (see `Config::manual_control_enabled`): when off,
    /// this machine may not connect via manually-typed address and
    /// pairing code at all — only auto-discovery may bring machines in.
    /// Off by default; the Settings switch opts in.
    #[serde(default)]
    pub manual_control_enabled: bool,
    /// Instant computer switching with Ctrl+Shift+1..9 (digit row or
    /// numpad), consumed by the daemon in its capture path.
    /// Number 1 always returns control to this computer; 2..N drive the
    /// Nth trusted computer in Devices order. Works in a two-node link
    /// and in multi-node topology because the daemon resolves the number
    /// to a placed peer screen and opens a normal drive episode. Default
    /// on; Settings can turn it off.
    #[serde(default = "default_hotkey_switch_enabled")]
    pub hotkey_switch_enabled: bool,
    /// Persisted schema revision for one-time config migrations. Files that
    /// predate the field load as 0 and are upgraded in [`Config::load`];
    /// every save persists the current [`CONFIG_VERSION`].
    #[serde(default)]
    pub config_version: u32,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
pub enum TransportProtocol {
    /// Legacy QUIC-only marker. Kept deserializable so old config files
    /// still load — never takes effect (load migrates to Udp, and every
    /// dial offers UDP motion). There is no way to select this.
    Quic,
    /// The only transport. Pointer motion rides encrypted UDP datagrams
    /// with no stream head-of-line blocking; the key is derived from the
    /// authenticated QUIC verify handshake, so UDP sessions carry the same
    /// pairing trust without a second ceremony. Falls back to QUIC
    /// per packet automatically when blocked.
    #[default]
    Udp,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum Mode {
    /// Both machines can control each other.
    Bidirectional,
    /// This node is a controller only; it accepts no incoming input sessions.
    ServerClient,
    /// This node is a receiver only; it may not initiate input sessions.
    #[serde(alias = "Client")]
    ClientOnly,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
pub enum EdgeMode {
    /// Cross only the arranged facing edge (strict Deskflow/MWB parity).
    Single,
    /// Two-machine link: both horizontal outer edges lead to the lone
    /// peer; top/bottom still clamp. Grids are unaffected (facing-only).
    /// The default: most two-computer desks want both edges live.
    #[default]
    Double,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            device_name: hostname().unwrap_or_else(|| "unknown".into()),
            listen_port: 42110,
            mode: Mode::Bidirectional,
            transport: TransportProtocol::Udp,
            edge_mode: EdgeMode::Double,
            layout: Default::default(),
            allow_lock_screen_control: true,
            allow_prelogin_auto_connect: true,
            auto_connect_address: None,
            auto_connect_enabled: true,
            idle_home_secs: default_idle_home_secs(),
            clipboard_enabled: true,
            clipboard_max_mb: DEFAULT_CLIPBOARD_MAX_MB,
            reverse_scroll: false,
            auto_discover: true,
            double_edge_style: DoubleEdgeStyle::Mirror,
            manual_control_enabled: false,
            hotkey_switch_enabled: true,
            config_version: CONFIG_VERSION,
        }
    }
}

/// Instant switching is a convenience, not a safety policy: default on so
/// the requested Ctrl+Shift+number gesture works out of the box, with a
/// Settings switch to turn it off for users who bind those keys elsewhere.
fn default_hotkey_switch_enabled() -> bool {
    true
}

fn default_allow_lock_screen_control() -> bool {
    true
}

fn default_allow_prelogin_auto_connect() -> bool {
    true
}

fn default_auto_connect_enabled() -> bool {
    true
}

/// Current persisted config schema revision (see
/// [`Config::config_version`]).
const CONFIG_VERSION: u32 = 3;
/// The idle auto-home default before schema revision 1, migrated to 0
/// (disabled): a stored 10 could only ever be that old default because no
/// UI or CLI ever set the field.
const LEGACY_IDLE_HOME_SECS: u32 = 10;
/// The clipboard limit default before schema revision 3. Every stored 2
/// came from that default (the Slint Settings field also shipped with "2"),
/// so file copy-paste and drag-and-drop silently refused every file over
/// two megabytes. Revision 3 lifts those to the current default.
const LEGACY_CLIPBOARD_MAX_MB: u32 = 2;

/// Idle auto-home is OFF by default: a drive is only returned home by a
/// deliberate gesture, never by a timer. Reading or watching on the peer
/// screen must not yank the cursor back to this machine mid-use. Settings
/// can opt into a finite timeout.
fn default_idle_home_secs() -> u32 {
    0
}

/// Auto-discovery defaults on: it only lists machines, never connects, so
/// there is nothing to opt out of for safety — only for quiet networks.
fn default_auto_discover() -> bool {
    true
}

/// Fresh installs sync clipboard by default. Config files that already
/// carry an explicit value keep it; only files predating the field
/// (which never opted out) pick up the new default.
fn default_clipboard_enabled() -> bool {
    true
}

/// Default clipboard update limit for configs that predate the field.
fn default_clipboard_max_mb() -> u32 {
    DEFAULT_CLIPBOARD_MAX_MB
}

impl Config {
    pub fn default_path() -> Option<PathBuf> {
        dirs_next()
    }

    pub fn load(path: &std::path::Path) -> std::io::Result<Self> {
        let raw = std::fs::read_to_string(path)?;
        let mut config: Self = serde_json::from_str(&raw)?;
        // Transport is cemented to UDP (no QUIC option anywhere): old
        // config files may still carry `"transport":"Quic"` — the variant
        // stays deserializable for that reason, but it never takes effect.
        config.transport = TransportProtocol::Udp;
        // Double edge is the only switching discipline (product rule):
        // both horizontal edges always cross, wraparound-style. A stored
        // Single is never honoured — there is no Single/Double choice in
        // the UI anymore (the Guide alone explains how switching works).
        config.edge_mode = EdgeMode::Double;
        config.double_edge_style = crate::layout::DoubleEdgeStyle::Mirror;
        // Legacy files predating the auto-connect field default ON. The
        // lock-screen opt-in also defaults ON when its key is absent (via
        // serde's field default), but an explicit stored `false` is the
        // user's policy and must never be overwritten just because the
        // unrelated auto-connect key is missing.
        if !raw.contains("\"auto_connect_enabled\"") {
            config.auto_connect_enabled = true;
        }
        // Schema revision 1: the old 10-second idle auto-home default is
        // turned off. The drive used to yank control back to this machine
        // after ten seconds of reading on the peer, which read as "my cursor
        // is suddenly back home". No UI or CLI ever wrote the field, so any
        // stored 10 is the old default, never a deliberate choice.
        if config.config_version < CONFIG_VERSION {
            if config.idle_home_secs == LEGACY_IDLE_HOME_SECS {
                config.idle_home_secs = 0;
            }
            // Schema revision 2: the Settings toggle ties lock-screen and
            // pre-login control together, but pre-v2 files could carry the
            // old pre-login-off default beside lock-screen on. Upgrade that
            // combination to the new default-on policy so lock/startup
            // control works after updating. An explicit off (both flags
            // off) or a v2 file's explicit false is preserved.
            if config.config_version < 2 && config.allow_lock_screen_control {
                config.allow_prelogin_auto_connect = true;
            }
            // Schema revision 3: the old 2 MiB clipboard limit default is
            // lifted. Nothing ever deliberately set 2 in the UI (the
            // Settings field shipped with "2" as its initial value), and
            // any stored 2 refused every file copy/paste and drag-and-drop
            // over two megabytes with no visible reason.
            if config.config_version < 3 && config.clipboard_max_mb == LEGACY_CLIPBOARD_MAX_MB {
                config.clipboard_max_mb = DEFAULT_CLIPBOARD_MAX_MB;
            }
            config.config_version = CONFIG_VERSION;
        }
        config.validate().map_err(std::io::Error::other)?;
        Ok(config)
    }

    pub fn save(&self, path: &std::path::Path) -> std::io::Result<()> {
        self.validate().map_err(std::io::Error::other)?;
        atomic_write(path, &serde_json::to_vec_pretty(self)?)
    }

    /// Adopt the machine (system service) config's connection policy:
    /// pre-login auto-connect, lock-screen control, auto-connect enable,
    /// and its address. A UI-spawned user-session daemon serves from the
    /// per-user config, which can be stale (written by an older pairing
    /// flow with pre-login/auto-connect off) — without this overlay the
    /// fallback daemon silently never auto-starts a link at sign-in or
    /// the lock screen even though the machine service was configured
    /// for exactly that. Identity, layout, and mode stay this config's.
    /// Pure for tests.
    pub fn overlay_machine_connection_flags(&mut self, machine: &Config) {
        self.allow_prelogin_auto_connect = machine.allow_prelogin_auto_connect;
        self.allow_lock_screen_control = machine.allow_lock_screen_control;
        self.auto_connect_enabled = machine.auto_connect_enabled;
        // A receiver-only copy must never gain an auto-connect address
        // (validate() rejects that combination).
        if self.mode != Mode::ClientOnly && machine.auto_connect_address.is_some() {
            self.auto_connect_address = machine.auto_connect_address.clone();
        }
    }

    pub fn validate(&self) -> Result<(), String> {
        let device_name = self.device_name.trim();
        if device_name.is_empty() {
            return Err("device name cannot be empty".into());
        }
        if device_name.len() > MAX_DEVICE_NAME_BYTES {
            return Err(format!(
                "device name exceeds {MAX_DEVICE_NAME_BYTES} UTF-8 bytes"
            ));
        }
        if device_name.chars().any(char::is_control) {
            return Err("device name cannot contain control characters".into());
        }
        if self.listen_port == 0 {
            return Err("listen port must be non-zero".into());
        }
        if self
            .auto_connect_address
            .as_deref()
            .is_some_and(|address| address.trim().is_empty())
        {
            return Err("auto-connect address cannot be empty".into());
        }
        if self.mode == Mode::ClientOnly && self.auto_connect_address.is_some() {
            return Err("receiver-only mode cannot have an auto-connect controller peer".into());
        }
        if self.clipboard_max_mb == 0 || self.clipboard_max_mb > MAX_CLIPBOARD_MAX_MB {
            return Err(format!(
                "clipboard limit must be 1..={MAX_CLIPBOARD_MAX_MB} MB"
            ));
        }
        self.layout.validate()
    }

    /// Largest single clipboard update synchronized, in bytes. Clamped to
    /// the valid range so a hand-edited config can never widen the wire.
    pub fn clipboard_max_bytes(&self) -> usize {
        (self.clipboard_max_mb.clamp(1, MAX_CLIPBOARD_MAX_MB) as usize) * 1024 * 1024
    }
}

/// Replace a small state file through a flushed temporary file. Configuration
/// is read during every daemon start, so a truncated file after a crash would
/// otherwise prevent the service from coming back up.
fn atomic_write(path: &std::path::Path, bytes: &[u8]) -> std::io::Result<()> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let nonce = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos();
    let temporary = path.with_extension(format!("tmp-{}-{nonce}", std::process::id()));
    let result = (|| {
        let mut file = std::fs::OpenOptions::new()
            .create_new(true)
            .write(true)
            .open(&temporary)?;
        file.write_all(bytes)?;
        file.sync_all()?;
        drop(file);
        replace_file(&temporary, path)
    })();
    if result.is_err() {
        let _ = std::fs::remove_file(&temporary);
    }
    result
}

#[cfg(not(windows))]
fn replace_file(source: &std::path::Path, destination: &std::path::Path) -> std::io::Result<()> {
    std::fs::rename(source, destination)
}

#[cfg(windows)]
fn replace_file(source: &std::path::Path, destination: &std::path::Path) -> std::io::Result<()> {
    use std::os::windows::ffi::OsStrExt;

    const MOVEFILE_REPLACE_EXISTING: u32 = 0x0000_0001;
    const MOVEFILE_WRITE_THROUGH: u32 = 0x0000_0008;

    #[link(name = "Kernel32")]
    unsafe extern "system" {
        fn MoveFileExW(
            existing_file_name: *const u16,
            new_file_name: *const u16,
            flags: u32,
        ) -> i32;
    }

    let source = source
        .as_os_str()
        .encode_wide()
        .chain(std::iter::once(0))
        .collect::<Vec<_>>();
    let destination = destination
        .as_os_str()
        .encode_wide()
        .chain(std::iter::once(0))
        .collect::<Vec<_>>();
    let result = unsafe {
        MoveFileExW(
            source.as_ptr(),
            destination.as_ptr(),
            MOVEFILE_REPLACE_EXISTING | MOVEFILE_WRITE_THROUGH,
        )
    };
    if result == 0 {
        Err(std::io::Error::last_os_error())
    } else {
        Ok(())
    }
}

fn hostname() -> Option<String> {
    std::env::var("COMPUTERNAME")
        .or_else(|_| std::env::var("HOSTNAME"))
        .ok()
}

fn dirs_next() -> Option<PathBuf> {
    #[cfg(target_os = "windows")]
    return std::env::var("APPDATA")
        .ok()
        .map(|p| PathBuf::from(p).join("TheKVM"));
    #[cfg(not(target_os = "windows"))]
    return std::env::var("HOME")
        .ok()
        .map(|p| PathBuf::from(p).join(".config/thekvm"));
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn default_config_is_valid() {
        assert!(Config::default().validate().is_ok());
    }

    #[test]
    fn rejects_zero_port() {
        let config = Config {
            listen_port: 0,
            ..Config::default()
        };
        assert!(config.validate().is_err());
    }

    #[test]
    fn rejects_empty_auto_connect_address() {
        let config = Config {
            auto_connect_address: Some("  ".into()),
            ..Config::default()
        };
        assert!(config.validate().is_err());
    }

    #[test]
    fn rejects_invalid_device_names() {
        let empty = Config {
            device_name: "  ".into(),
            ..Config::default()
        };
        assert!(empty.validate().is_err());

        let too_long = Config {
            device_name: "x".repeat(MAX_DEVICE_NAME_BYTES + 1),
            ..Config::default()
        };
        assert!(too_long.validate().is_err());

        let control = Config {
            device_name: "office\ncontroller".into(),
            ..Config::default()
        };
        assert!(control.validate().is_err());
    }

    #[test]
    fn receiver_only_mode_cannot_auto_connect() {
        let config = Config {
            mode: Mode::ClientOnly,
            auto_connect_address: Some("127.0.0.1:42110".into()),
            ..Config::default()
        };
        assert!(config.validate().is_err());
    }

    #[test]
    fn mode_names_preserve_one_way_role_compatibility() {
        assert_eq!(
            serde_json::from_str::<Mode>(r#""ClientOnly""#).unwrap(),
            Mode::ClientOnly
        );
        assert_eq!(
            serde_json::from_str::<Mode>(r#""Client""#).unwrap(),
            Mode::ClientOnly
        );
        assert_eq!(
            serde_json::to_string(&Mode::ClientOnly).unwrap(),
            r#""ClientOnly""#
        );
    }

    #[test]
    fn loads_pre_topology_config_without_layout() {
        let config: Config = serde_json::from_str(
            r#"{
                "device_name": "old-node",
                "listen_port": 42110,
                "mode": "Bidirectional"
            }"#,
        )
        .unwrap();
        assert!(config.layout.screens.is_empty());
        assert!(config.allow_lock_screen_control);
        assert!(config.auto_connect_enabled);
        assert!(config.auto_connect_address.is_none());
        // Files predating the clipboard field never opted out, so they
        // pick up the current default-on.
        assert!(config.clipboard_enabled);
        assert_eq!(config.clipboard_max_mb, DEFAULT_CLIPBOARD_MAX_MB);
        assert_eq!(
            config.clipboard_max_bytes(),
            DEFAULT_CLIPBOARD_MAX_MB as usize * 1024 * 1024
        );
        assert_eq!(config.edge_mode, EdgeMode::Double);
        assert_eq!(config.transport, TransportProtocol::Udp);
        // Predates the toggles: scroll stays normal, discovery is on,
        // double-edge entry mirrors.
        assert!(!config.reverse_scroll);
        assert!(config.auto_discover);
        assert_eq!(config.double_edge_style, DoubleEdgeStyle::Mirror);
        // A config without the manual-control field never opts in.
        assert!(!config.manual_control_enabled);
        // Lock/login-screen control is on by default, including the
        // pre-login flag paired with it.
        assert!(config.allow_prelogin_auto_connect);
        assert!(config.validate().is_ok());
    }

    #[test]
    fn machine_connection_flags_overlay_the_user_fallback() {
        // The stale per-user copy (pairing-era defaults) vs the machine
        // service config the user actually configured.
        let mut user: Config = serde_json::from_str(
            r#"{
                "device_name": "station",
                "listen_port": 42110,
                "mode": "Bidirectional",
                "allow_prelogin_auto_connect": false,
                "allow_lock_screen_control": false,
                "auto_connect_enabled": false
            }"#,
        )
        .unwrap();
        let machine: Config = serde_json::from_str(
            r#"{
                "device_name": "station",
                "listen_port": 42110,
                "mode": "Bidirectional",
                "allow_prelogin_auto_connect": true,
                "allow_lock_screen_control": true,
                "auto_connect_enabled": true,
                "auto_connect_address": "192.168.1.12:42110"
            }"#,
        )
        .unwrap();
        user.overlay_machine_connection_flags(&machine);
        assert!(user.allow_prelogin_auto_connect);
        assert!(user.allow_lock_screen_control);
        assert!(user.auto_connect_enabled);
        assert_eq!(
            user.auto_connect_address.as_deref(),
            Some("192.168.1.12:42110")
        );
        assert!(user.validate().is_ok());
        // A receiver-only copy never gains an auto-connect address.
        let mut receiver: Config = serde_json::from_str(
            r#"{
                "device_name": "station",
                "listen_port": 42110,
                "mode": "ClientOnly"
            }"#,
        )
        .unwrap();
        receiver.overlay_machine_connection_flags(&machine);
        assert!(receiver.auto_connect_address.is_none());
        assert!(receiver.validate().is_ok());
    }

    #[test]
    fn lock_screen_and_prelogin_default_on_with_explicit_opt_out() {
        // Default without the field is ON — a fresh install can control
        // and be controlled at the login/lock screen out of the box.
        let config: Config = serde_json::from_str(
            r#"{
                "device_name": "station",
                "listen_port": 42110,
                "mode": "Bidirectional"
            }"#,
        )
        .unwrap();
        assert!(config.allow_lock_screen_control);
        assert!(config.allow_prelogin_auto_connect);
        assert!(Config::default().allow_prelogin_auto_connect);
        // A pre-v2 file with lock-screen on but the old pre-login false
        // migrates to the paired default-on policy.
        let dir = std::env::temp_dir().join(format!(
            "thekvm-lock-migrate-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap_or_default()
                .as_nanos()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("config.json");
        std::fs::write(
            &path,
            r#"{"device_name":"station","listen_port":42110,"mode":"Bidirectional","allow_lock_screen_control":true,"allow_prelogin_auto_connect":false,"auto_connect_enabled":true}"#,
        )
        .unwrap();
        let migrated = Config::load(&path).unwrap();
        assert!(migrated.allow_lock_screen_control);
        assert!(migrated.allow_prelogin_auto_connect);
        // A current-schema explicit false keeps the user's choice.
        std::fs::write(
            &path,
            r#"{"device_name":"station","listen_port":42110,"mode":"Bidirectional","allow_lock_screen_control":true,"allow_prelogin_auto_connect":false,"config_version":2}"#,
        )
        .unwrap();
        let explicit = Config::load(&path).unwrap();
        assert!(!explicit.allow_prelogin_auto_connect);
        // A fully disabled lock-screen config stays disabled.
        std::fs::write(
            &path,
            r#"{"device_name":"station","listen_port":42110,"mode":"Bidirectional","allow_lock_screen_control":false,"allow_prelogin_auto_connect":false,"auto_connect_enabled":true}"#,
        )
        .unwrap();
        let disabled = Config::load(&path).unwrap();
        assert!(!disabled.allow_lock_screen_control);
        assert!(!disabled.allow_prelogin_auto_connect);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn legacy_migration_preserves_explicit_lock_screen_opt_out() {
        let dir = std::env::temp_dir().join(format!(
            "thekvm-lock-optout-migrate-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap_or_default()
                .as_nanos()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("config.json");
        // Old config without `auto_connect_enabled` that explicitly opted
        // out of lock-screen control: the legacy default-on block must not
        // clobber the stored false.
        std::fs::write(
            &path,
            r#"{"device_name":"station","listen_port":42110,"mode":"Bidirectional","allow_lock_screen_control":false,"allow_prelogin_auto_connect":false}"#,
        )
        .unwrap();
        let opted_out = Config::load(&path).unwrap();
        assert!(!opted_out.allow_lock_screen_control);
        assert!(!opted_out.allow_prelogin_auto_connect);
        assert!(opted_out.auto_connect_enabled);
        // Absent keys still get the documented default-on policy.
        std::fs::write(
            &path,
            r#"{"device_name":"station","listen_port":42110,"mode":"Bidirectional"}"#,
        )
        .unwrap();
        let absent = Config::load(&path).unwrap();
        assert!(absent.allow_lock_screen_control);
        assert!(absent.allow_prelogin_auto_connect);
        assert!(absent.auto_connect_enabled);
        // Current-schema configs keep explicit values untouched.
        std::fs::write(
            &path,
            r#"{"device_name":"station","listen_port":42110,"mode":"Bidirectional","allow_lock_screen_control":false,"allow_prelogin_auto_connect":false,"auto_connect_enabled":false,"config_version":3}"#,
        )
        .unwrap();
        let existing = Config::load(&path).unwrap();
        assert!(!existing.allow_lock_screen_control);
        assert!(!existing.allow_prelogin_auto_connect);
        assert!(!existing.auto_connect_enabled);
        std::fs::write(
            &path,
            r#"{"device_name":"station","listen_port":42110,"mode":"Bidirectional","allow_lock_screen_control":true,"allow_prelogin_auto_connect":true,"auto_connect_enabled":true,"config_version":3}"#,
        )
        .unwrap();
        let existing_on = Config::load(&path).unwrap();
        assert!(existing_on.allow_lock_screen_control);
        assert!(existing_on.allow_prelogin_auto_connect);
        assert!(existing_on.auto_connect_enabled);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn legacy_two_megabyte_clipboard_limit_migrates_to_default() {
        // Every stored 2 came from the old shipped default (the Settings
        // field's initial value was "2"), and it silently refused every
        // file copy/paste or drag-and-drop over two megabytes.
        let dir = std::env::temp_dir().join(format!(
            "thekvm-clipboard-migrate-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap_or_default()
                .as_nanos()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("config.json");
        std::fs::write(
            &path,
            r#"{"device_name":"station","listen_port":42110,"mode":"Bidirectional","clipboard_max_mb":2,"config_version":2}"#,
        )
        .unwrap();
        let migrated = Config::load(&path).unwrap();
        assert_eq!(migrated.clipboard_max_mb, DEFAULT_CLIPBOARD_MAX_MB);
        assert_eq!(migrated.config_version, CONFIG_VERSION);
        // A current-schema explicit 12 is the user's choice: preserved.
        std::fs::write(
            &path,
            format!(
                r#"{{"device_name":"station","listen_port":42110,"mode":"Bidirectional","clipboard_max_mb":12,"config_version":{CONFIG_VERSION}}}"#
            ),
        )
        .unwrap();
        let explicit = Config::load(&path).unwrap();
        assert_eq!(explicit.clipboard_max_mb, 12);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn pre_style_single_configs_upgrade_to_double_mirror() {
        // Files written before the entry-style field existed carry the old
        // implicit Single default — upgrade them so both edges cross from
        // the first link after update.
        let dir = std::env::temp_dir().join(format!(
            "thekvm-edge-migrate-{}",
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap_or_default()
                .as_nanos()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("config.json");
        std::fs::write(
            &path,
            r#"{"device_name":"n","listen_port":42110,"mode":"Bidirectional","edge_mode":"Single"}"#,
        )
        .unwrap();
        let config = Config::load(&path).unwrap();
        assert_eq!(config.edge_mode, EdgeMode::Double);
        assert_eq!(config.double_edge_style, DoubleEdgeStyle::Mirror);
        // A legacy Fixed* value from a pre-upgrade config loads as Mirror.
        std::fs::write(
            &path,
            r#"{"device_name":"n","listen_port":42110,"mode":"Bidirectional","edge_mode":"Single","double_edge_style":"FixedLeft"}"#,
        )
        .unwrap();
        let config = Config::load(&path).unwrap();
        // Double edge is unconditional now: even an explicit stored
        // Single loads as Double/Mirror.
        assert_eq!(config.edge_mode, EdgeMode::Double);
        assert_eq!(config.double_edge_style, DoubleEdgeStyle::Mirror);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn legacy_idle_home_default_migrates_to_disabled() {
        // A stored 10 is the pre-revision-1 default (no UI/CLI ever set the
        // field), so loading it turns idle auto-home off. A hand-set finite
        // value survives once the revision is current.
        let dir = std::env::temp_dir().join(format!(
            "thekvm-idle-migrate-{}",
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap_or_default()
                .as_nanos()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("config.json");
        std::fs::write(
            &path,
            r#"{"device_name":"n","listen_port":42110,"mode":"Bidirectional","idle_home_secs":10}"#,
        )
        .unwrap();
        let config = Config::load(&path).unwrap();
        assert_eq!(config.idle_home_secs, 0);
        assert_eq!(config.config_version, CONFIG_VERSION);
        // Round-trip: with the revision current, an explicit finite timeout
        // is preserved.
        let mut saved = config.clone();
        saved.idle_home_secs = 45;
        saved.save(&path).unwrap();
        let reloaded = Config::load(&path).unwrap();
        assert_eq!(reloaded.idle_home_secs, 45);
        // A fresh config also defaults to disabled.
        assert_eq!(Config::default().idle_home_secs, 0);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn clipboard_limit_defaults_and_rejects_out_of_range() {
        assert_eq!(
            Config::default().clipboard_max_mb,
            DEFAULT_CLIPBOARD_MAX_MB
        );
        let zero = Config {
            clipboard_max_mb: 0,
            ..Config::default()
        };
        assert!(zero.validate().is_err());
        let huge = Config {
            clipboard_max_mb: MAX_CLIPBOARD_MAX_MB + 1,
            ..Config::default()
        };
        assert!(huge.validate().is_err());
        let max = Config {
            clipboard_max_mb: MAX_CLIPBOARD_MAX_MB,
            ..Config::default()
        };
        assert!(max.validate().is_ok());
    }

    #[test]
    fn edge_mode_defaults_double_and_roundtrips() {
        assert_eq!(Config::default().edge_mode, EdgeMode::Double);
        let double = Config {
            edge_mode: EdgeMode::Double,
            ..Config::default()
        };
        assert!(double.validate().is_ok());
        let raw = serde_json::to_string(&double).unwrap();
        assert!(raw.contains("\"Double\""));
        let back: Config = serde_json::from_str(&raw).unwrap();
        assert_eq!(back.edge_mode, EdgeMode::Double);
    }

    #[test]
    fn transport_defaults_udp_and_roundtrips() {
        assert_eq!(Config::default().transport, TransportProtocol::Udp);
        let quic = Config {
            transport: TransportProtocol::Quic,
            ..Config::default()
        };
        assert!(quic.validate().is_ok());
        let raw = serde_json::to_string(&quic).unwrap();
        assert!(raw.contains("\"Quic\""));
        let back: Config = serde_json::from_str(&raw).unwrap();
        assert_eq!(back.transport, TransportProtocol::Quic);
    }
}
