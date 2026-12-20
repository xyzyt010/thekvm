//! Local daemon-control protocol shared by the daemon and the desktop UI.

use crate::pairing::Peer;
use kvm_core::{ClientKind, Config, DoubleEdgeStyle, EdgeMode, Layout, Mode, TransportProtocol};
use serde::{Deserialize, Serialize};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};

pub const MAX_CONTROL_FRAME_SIZE: usize = 64 * 1024;
#[cfg(target_os = "windows")]
pub const WINDOWS_CONTROL_PIPE: &str = r"\\.\pipe\thekvm-control";

/// Return the local Windows control pipe. Production uses the fixed default;
/// the override lets isolated test/service instances coexist on one host.
#[cfg(target_os = "windows")]
pub fn windows_control_pipe() -> String {
    std::env::var("THEKVM_CONTROL_PIPE")
        .ok()
        .filter(|pipe| !pipe.trim().is_empty())
        .unwrap_or_else(|| WINDOWS_CONTROL_PIPE.to_owned())
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub enum ControlRequest {
    Status,
    GetConfig,
    Pair {
        address: String,
        expected_fingerprint_hex: String,
    },
    /// Return the daemon-owned trusted peer list.
    ListPeers,
    /// Revoke one daemon-owned peer fingerprint.
    Unpair {
        fingerprint_hex: String,
    },
    /// Pin a peer directly into the daemon-owned peer book without a network
    /// ceremony. This mirrors trust the local user already established (the
    /// desktop UI's code ceremony, which pins the user book): only a local
    /// control-socket caller — the logged-in user or an administrator — can
    /// invoke it, and every pin lands in the audit trail. It exists so both
    /// directions of an edge-control pair can open sessions: the initiator's
    /// daemon book would otherwise stay empty forever.
    PinPeer {
        fingerprint_hex: String,
        /// Display name; the existing name is kept when omitted.
        #[serde(default)]
        node_name: Option<String>,
        /// Last known address; the existing address is kept when omitted.
        #[serde(default)]
        address: Option<String>,
    },
    /// Set one peer's pointer/scroll speed sliders (legacy 1..=10 steps
    /// and/or fine hundredths 20..=400; omitted fields keep their current
    /// values). Applies last-writer-wins against the peer book and, for a
    /// live episode, is forwarded to the other machine by the daemon.
    SetPeerSpeeds {
        fingerprint_hex: String,
        #[serde(default)]
        pointer: Option<u8>,
        #[serde(default)]
        scroll: Option<u8>,
        /// Fine pointer multiplier in hundredths (100 = 1.00x); takes
        /// precedence over `pointer` when present.
        #[serde(default)]
        pointer_fine: Option<u16>,
        /// Fine scroll multiplier in hundredths.
        #[serde(default)]
        scroll_fine: Option<u16>,
        /// Explicit revision for adoption writes (the other machine's
        /// winning values); omitted for a fresh local slider change,
        /// which stamps wall-clock-now.
        #[serde(default)]
        revision: Option<u64>,
    },
    /// Return incoming network pairing requests waiting for local approval.
    ListPendingPairings,
    /// Approve one incoming pairing request by certificate fingerprint.
    ApprovePairing {
        fingerprint_hex: String,
    },
    /// Reject one incoming pairing request by certificate fingerprint.
    RejectPairing {
        fingerprint_hex: String,
    },
    /// Return inbound LINK requests waiting for local approval: a paired
    /// peer dialed a fresh link epoch this machine never approved. The
    /// session waits (no input flows) until the local user allows or
    /// denies it — no computer drives this one unapproved.
    ListPendingLinks,
    /// Approve one inbound link by certificate fingerprint and epoch: the
    /// waiting session proceeds, and the epoch is remembered so retries
    /// and the dial-back on the same epoch never prompt again. The link
    /// still ends on Disconnect/ban like any other.
    ApproveLink {
        fingerprint_hex: String,
        #[serde(default)]
        link_id: Option<u64>,
    },
    /// Deny one inbound link: the dialer is told this computer declined,
    /// and repeated denials freeze that device for a minute (the same
    /// rule as pairing denials).
    RejectLink {
        fingerprint_hex: String,
        #[serde(default)]
        link_id: Option<u64>,
    },
    /// Drop one live INBOUND input session by peer fingerprint, without
    /// touching trust. The dialer's side notices the closed connection and
    /// tears down with it, so one Disconnect ends the whole link — this is
    /// how the station side hangs up a link it never dialed.
    DropSession {
        fingerprint_hex: String,
    },
    /// SOFT station reclaim: ask the daemon to end ONE live inbound
    /// input session from this peer (the dialer's side sees its episode
    /// close and restores local control) WITHOUT banning the epoch,
    /// revoking approvals, pausing controllers or otherwise ending the
    /// link — the peer may drive again on its next edge push. Sent by a
    /// supervised `connect` child when the native human at this machine
    /// takes back the cursor from a peer drive (see NativeReclaim):
    /// presence wins, presence at the foreign machine does not end the
    /// link. `DropSession` remains the deliberate full Disconnect.
    /// Local control-socket callers only. The reply is `Applied` when a
    /// session was signaled, `Error` when none is live.
    DropInboundSession {
        fingerprint_hex: String,
    },
    /// Ban one administrative link epoch: afterwards this daemon rejects
    /// every session carrying that `link_id` (see `Hello`), so a stale
    /// redial can never resurrect a link the local user ended. Trust is
    /// untouched — a fresh Connect mints a fresh epoch and works. One side's
    /// Disconnect bans + drops; the peer learns from the rejection and its
    /// child exits instead of retrying forever.
    EndLink {
        link_id: u64,
    },
    /// Deliver our Disconnect to the peer's daemon: open a bare stream to
    /// the paired peer and send `LinkEnded`, so THEIR side bans the epoch
    /// and drops sessions too — one Disconnect ends the link on both
    /// computers even with no live episode to close. Best-effort (a peer
    /// that is already gone learns nothing, and needs nothing): failures
    /// report `PeerNotifyFailed`, never block local teardown.
    NotifyPeerEnded {
        fingerprint_hex: String,
        link_id: Option<u64>,
        /// Dialable peer address when the caller already knows it (an
        /// outbound child's lease carries it). Skips the peer-book
        /// lookup, which can miss when the book holds a stale entry.
        #[serde(default)]
        address: Option<String>,
    },
    /// End one whole link from this computer in a single call: ban the
    /// epoch, drop live inbound sessions from the peer, revoke its link
    /// approvals, forget its recent-inbound row, and deliver our
    /// Disconnect to the peer — everything the Disconnect button and
    /// app quit used to orchestrate with three separate requests. Local
    /// teardown is synchronous; the peer notification runs in the
    /// background, so an unreachable peer never delays the UI.
    DisconnectLink {
        /// Peer fingerprint when known (live inbound sessions carry it).
        #[serde(default)]
        fingerprint_hex: Option<String>,
        /// Dialable peer address when known (the child dialed one; the
        /// daemon's lease record carries it too).
        #[serde(default)]
        address: Option<String>,
        /// Administrative link epoch.
        #[serde(default)]
        link_id: Option<u64>,
    },
    /// Stop auto-dialing one peer until a fresh, explicit Connect: recorded
    /// by the Disconnect button and by app quit so the daemon's controllers
    /// (Windows service, Linux pre-login) never resurrect a link the user
    /// just ended. The reply is `Applied`.
    PausePeerController {
        fingerprint_hex: String,
    },
    /// Push a whole multi-node arrangement to every pinned peer: the daemon
    /// opens a fresh pinned connection to each, sends `MeshConfig`, and each
    /// receiver rebuilds its layout from the shared 5x3 grid.
    PushMesh {
        mesh: crate::wire::MeshConfig,
    },
    /// Lift the inbound "locally disconnected" latch for one peer. Sent by
    /// the desktop app when the user explicitly clicks Connect again in the
    /// same app run. A fresh app launch clears all latches instead.
    ClearDisconnect {
        fingerprint_hex: String,
    },
    /// Clear every controller pause: the desktop app just launched, which is
    /// explicit user intent to use the links again. The reply is `Applied`.
    ResumeControllers,
    /// Full teardown requested by the user's "Quit TheKVM": end every link
    /// this machine could carry (ban epochs, drop inbound sessions, notify
    /// peers), stand this daemon's controllers down, then STOP AND DISABLE
    /// the machine's background service so nothing on this machine can
    /// drive or be driven until the service is installed/started again.
    /// Local control-socket callers only (the logged-in app's Quit path).
    /// The reply is `Applied`; the service stops in the background.
    StopService,
    /// Hold a daemon-side lease on one outbound link for this process's
    /// lifetime: the supervised child opens this persistent control
    /// connection right after its verify and keeps it open with
    /// [`ControlRequest::LinkLeasePing`]. If the child dies for any
    /// reason — the UI was killed, Task Manager ended it, it crashed —
    /// the daemon sees EOF and hangs the whole link up (ban epoch, drop
    /// sessions, tell the peer) with no help from the UI. The reply is
    /// `Applied`.
    LinkLease {
        fingerprint_hex: String,
        address: String,
        #[serde(default)]
        link_id: Option<u64>,
    },
    /// Keepalive on an open [`ControlRequest::LinkLease`] connection.
    /// Silence past the lease window means the child is wedged (SIGSTOP,
    /// frozen VM), and the daemon ends the link exactly as if the
    /// process had died.
    LinkLeasePing,
    /// Ask the daemon to spawn ONE SYSTEM-integrity capture helper
    /// (`--capture-helper`) on the interactive Default desktop, dialing
    /// back to `127.0.0.1:port` and authenticating with `token`. The reply
    /// is `Applied` once the process exists; the caller then awaits the
    /// helper's loopback connection itself.
    ///
    /// Why: Windows UIPI stops a medium-integrity process's low-level
    /// hooks and RawInput sink from receiving input while a HIGHER
    /// integrity window (an elevated terminal, Task Manager) is
    /// foreground — edge crossings silently die until a medium window is
    /// focused. A SYSTEM helper observes every desktop window regardless
    /// of foreground integrity, so the supervised `connect` child asks
    /// the service (the only process that may duplicate the winlogon
    /// token) to spawn one and streams its events home. Local pipe only:
    /// callers already hold full local trust (see `ExportIdentity`), and
    /// the helper authenticates back with the caller-minted token, so
    /// the pipe gains no new boundary. A daemon that cannot spawn (a
    /// portable user-session daemon without SYSTEM) replies `Error` and
    /// the caller falls back to in-process capture.
    SpawnCaptureHelper {
        port: u16,
        token: String,
        desktop: String,
    },
    /// Hold a daemon-side lease on the desktop app itself for this
    /// process's lifetime, kept alive with [`ControlRequest::PresencePing`].
    /// While the lease is fresh this machine advertises itself on the
    /// LAN and accepts new incoming links; when the app exits or is
    /// killed the lease ends, so no other computer keeps listing a
    /// device that cannot answer a link request. The reply is `Applied`.
    PresenceLease,
    /// Keepalive on an open [`ControlRequest::PresenceLease`] connection.
    PresencePing,
    /// Return the daemon-owned identity (certificate + key, hex-encoded) so
    /// a UI-supervised `connect` child can wear the SAME face as the
    /// service. Without this the child loads the interactive user's files
    /// and presents a second fingerprint for the same machine; the peer
    /// book then holds two "ghost" identities that flap the link (adopt
    /// churn, sibling-address redials, input-permit races). Local
    /// control-socket callers only — never sent over the network.
    ExportIdentity,
    SetConfig {
        /// Optional for compatibility with older desktop UIs. When supplied,
        /// it becomes the node name advertised and sent in handshakes.
        #[serde(default)]
        device_name: Option<String>,
        /// Replace the operating mode when supplied; omission preserves the
        /// daemon's current mode so partial CLI/UI updates are safe.
        #[serde(default)]
        mode: Option<Mode>,
        /// Replace lock-screen policy when supplied; omission preserves the
        /// current policy. The local CLI exposes explicit enable/disable
        /// switches for this field.
        #[serde(default)]
        allow_lock_screen_control: Option<bool>,
        /// Replace pre-login (boot/greeter) control policy when supplied;
        /// omission preserves the current policy. When true together with
        /// `allow_lock_screen_control`, a pinned peer may open a control
        /// channel while nobody is logged in. Opt-in kiosk stations set
        /// this; the default stays off.
        #[serde(default)]
        allow_prelogin_auto_connect: Option<bool>,
        listen_port: Option<u16>,
        /// Replace the validated screen topology when supplied.
        #[serde(default)]
        layout: Option<Layout>,
        /// Set a fixed boot-time controller peer when supplied. Omit to keep
        /// the existing value; set `clear_auto_connect` to remove it.
        #[serde(default)]
        auto_connect_address: Option<String>,
        #[serde(default)]
        clear_auto_connect: bool,
        /// Set or preserve normal logged-in text clipboard synchronization.
        #[serde(default)]
        clipboard_enabled: Option<bool>,
        /// Largest single clipboard update (MiB, 1..=16); omission
        /// preserves the current limit so partial CLI/UI updates are safe.
        #[serde(default)]
        clipboard_max_mb: Option<u32>,
        /// Replace the edge-crossing discipline when supplied (Single =
        /// arranged facing edge only; Double = both horizontal outer edges
        /// on a two-machine link); omission preserves the current one so
        /// partial CLI/UI updates are safe.
        #[serde(default)]
        edge_mode: Option<EdgeMode>,
        /// Preferred outbound transport (Quic/Udp); omission preserves the
        /// current value. The listener always serves both.
        #[serde(default)]
        transport: Option<TransportProtocol>,
        /// Reverse outbound scroll from this machine (see
        /// `Config::reverse_scroll`); omission preserves the current value
        /// so partial CLI/UI updates are safe.
        #[serde(default)]
        reverse_scroll: Option<bool>,
        /// Automatic LAN discovery listing (see `Config::auto_discover`);
        /// omission preserves the current value so partial CLI/UI updates
        /// are safe.
        #[serde(default)]
        auto_discover: Option<bool>,
        /// Double-edge entry discipline (see `Config::double_edge_style`);
        /// omission preserves the current value so partial CLI/UI updates
        /// are safe.
        #[serde(default)]
        double_edge_style: Option<DoubleEdgeStyle>,
        /// Automatically connect to paired peers on startup (see
        /// `Config::auto_connect_enabled`); omission preserves the current
        /// value.
        #[serde(default)]
        auto_connect_enabled: Option<bool>,
        /// Manual control (see `Config::manual_control_enabled`); omission
        /// preserves the current value.
        #[serde(default)]
        manual_control_enabled: Option<bool>,
        /// Instant computer switching with Ctrl+Shift+1..9 (see
        /// `Config::hotkey_switch_enabled`); omission preserves the
        /// current value.
        #[serde(default)]
        hotkey_switch_enabled: Option<bool>,
    },
    /// Take one chunk of the latest peer paste stashed for this
    /// logged-in session (see [`ClipboardUpdate`]): the headless
    /// service cannot touch the OS clipboard, so the UI takes the
    /// relay and applies it with its own session clipboard. Chunked
    /// because screenshots exceed the control frame ceiling.
    ClipboardPoll {
        /// Newest revision the UI already applied; the daemon answers
        /// empty when the slot holds nothing newer.
        last_seen_revision: u64,
        /// Chunk index to take (the UI walks 0..total_chunks).
        next_index: u32,
        /// How long the daemon may hold this request waiting for a new
        /// paste before answering "nothing new" (milliseconds; 0 answers
        /// at once). Long-polling lands a peer paste the instant it
        /// arrives instead of on the next UI tick, and removes idle poll
        /// traffic. Older daemons ignore the field and answer instantly.
        #[serde(default)]
        wait_ms: u32,
    },
    /// One chunk of a local copy the logged-in UI is offering to the
    /// daemon. The headless service cannot read the OS clipboard, so
    /// this is how a copy on the machine being driven still reaches the
    /// peer. `generation` is monotonic per UI process; a new generation
    /// starts a new paste, and the daemon publishes it once every chunk
    /// has arrived. Chunked for the same reason as [`ClipboardPoll`].
    ClipboardOffer {
        generation: u64,
        kind: ClipboardKind,
        total_chunks: u32,
        index: u32,
        data: String,
        width: u32,
        height: u32,
    },
    /// Stash an inbound peer paste received by a supervised `connect` child
    /// into the daemon's `CLIPBOARD_RELAY` slot so the logged-in UI's
    /// `ClipboardPoll` long-poll receives and applies it immediately.
    ClipboardStash {
        generation: u64,
        kind: ClipboardKind,
        total_chunks: u32,
        index: u32,
        data: String,
        width: u32,
        height: u32,
    },
}

/// Which flavor a relayed clipboard paste carries. Text travels as
/// UTF-8; images travel PNG-encoded and base64-wrapped (JSON-safe).
/// Files travel as one JSON payload `{"files":[{"name","b64"}]}` split
/// into chunk strings by the existing offer assembly (CB-04 via relay).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum ClipboardKind {
    Text,
    ImagePng,
    Files,
}

/// One chunk of a relayed peer paste for
/// [`ControlRequest::ClipboardPoll`]. `revision == 0` means "nothing
/// new" (the slot is empty or the UI already saw it); otherwise the UI
/// collects `total_chunks` in order and applies the assembled paste,
/// then advances `last_seen_revision` so the next poll goes quiet.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ClipboardUpdate {
    pub revision: u64,
    pub kind: ClipboardKind,
    /// Payload bytes (UTF-8 text, or base64 PNG for images).
    pub total_bytes: u64,
    pub total_chunks: u32,
    pub index: u32,
    pub data: String,
    /// Decoded image dimensions (0 for text): lets the UI size the
    /// paste without decoding first.
    pub width: u32,
    pub height: u32,
    /// Whether clipboard sync is enabled locally, carried on every poll
    /// so the UI needs no separate Status round-trip per tick. `None`
    /// from older daemons that predate the field: the UI then keeps
    /// using the last value it saw and refreshes it via Status, so a
    /// disabled setting is never bypassed.
    #[serde(default)]
    pub enabled: Option<bool>,
}

/// Default clipboard cap for status frames from older daemons.
fn default_clipboard_max_mb() -> u32 {
    kvm_core::config::DEFAULT_CLIPBOARD_MAX_MB
}

/// Discovery lists default on for status frames from older daemons.
fn default_hotkey_switch_enabled() -> bool {
    true
}

fn default_auto_discover() -> bool {
    true
}

fn default_auto_connect_enabled() -> bool {
    true
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DaemonStatus {
    pub node_name: String,
    pub fingerprint_hex: String,
    pub listen_port: u16,
    pub mode: Mode,
    pub allow_lock_screen_control: bool,
    /// Pre-login control opt-in (see `Config::allow_prelogin_auto_connect`).
    /// The lock-screen opt-in and this one are set together; exposing both
    /// lets the UI and diagnostics tell a half-configured station from a
    /// deliberately disabled one. Defaults to false on older daemons.
    #[serde(default)]
    pub allow_prelogin_auto_connect: bool,
    /// Epoch and peer fingerprint of the live pre-login auto-connect
    /// child, when one is running. The desktop app dials back on this
    /// epoch so its lease replaces the child's instead of opening a
    /// second link (the login handoff). Older daemons omit both.
    #[serde(default)]
    pub prelogin_link_id: Option<u64>,
    #[serde(default)]
    pub prelogin_peer_fingerprint: Option<String>,
    pub auto_connect_address: Option<String>,
    #[serde(default = "default_auto_connect_enabled")]
    pub auto_connect_enabled: bool,
    /// Peers this daemon refuses to auto-dial until a fresh explicit
    /// Connect (a deliberate Disconnect, or a LinkEnded that peer sent us).
    #[serde(default)]
    pub controller_paused_peers: Vec<String>,
    pub clipboard_enabled: bool,
    /// Largest single clipboard update (MiB). Defaults to 2 for older
    /// daemons that predate the field.
    #[serde(default = "default_clipboard_max_mb")]
    pub clipboard_max_mb: u32,
    /// The daemon's current edge-crossing discipline. Defaults to Single
    /// for older daemons that predate the field.
    #[serde(default)]
    pub edge_mode: EdgeMode,
    /// Cemented transport. Always Udp; defaults to Udp for older daemons.
    #[serde(default)]
    pub transport: TransportProtocol,
    /// Reverse outbound scroll (see `Config::reverse_scroll`). Defaults to
    /// false for older daemons that predate the field.
    #[serde(default)]
    pub reverse_scroll: bool,
    /// Effective idle auto-home timeout in seconds (see
    /// `Config::idle_home_secs`); `0` means disabled. Defaults to 0 for older
    /// daemons that predate the field.
    #[serde(default)]
    pub idle_home_secs: u32,
    /// Automatic LAN discovery listing (see `Config::auto_discover`).
    /// Defaults to true for older daemons that predate the field.
    #[serde(default = "default_auto_discover")]
    pub auto_discover: bool,
    /// Double-edge entry discipline (see `Config::double_edge_style`).
    /// Defaults to Mirror for older daemons that predate the field.
    #[serde(default)]
    pub double_edge_style: DoubleEdgeStyle,
    /// Manual control (see `Config::manual_control_enabled`). Defaults to
    /// false for older daemons that predate the field.
    #[serde(default)]
    pub manual_control_enabled: bool,
    /// Instant Ctrl+Shift+number computer switching is enabled. Defaults to
    /// true for older daemons that predate the field (the shortcut is a
    /// convenience, not a policy).
    #[serde(default = "default_hotkey_switch_enabled")]
    pub hotkey_switch_enabled: bool,
    pub peer_count: usize,
    pub active_session_count: usize,
    pub uptime_seconds: u64,
    /// This machine's current 30-minute station pairing code, so the UI can
    /// display it for typing on the other computer. Empty when the responder
    /// predates this field.
    #[serde(default)]
    pub pairing_code: String,
    /// Live INBOUND input sessions right now (verified, driving-capable).
    /// The station UI watches this to arm its side of a link it never
    /// dialed — and to hang it up. Empty on older daemons.
    #[serde(default)]
    pub sessions: Vec<ActiveSession>,
    /// Link epochs the PEER ended via Disconnect (their `LinkEnded`
    /// reached us). The poll loop ends our side too, so one Disconnect
    /// lands on both computers. Empty on older daemons; bounded like the
    /// ban set (recent epochs only).
    #[serde(default)]
    pub peer_ended_links: Vec<u64>,
    /// Recently seen inbound peers (link half THEY dialed), live session
    /// or not. The station UI dials its half back from this when no live
    /// session is visible — a UI that starts late, polls slowly, or
    /// missed the brief verify blip still syncs both directions within a
    /// poll or two instead of staying one-way until the next drive.
    /// Banned epochs never appear here, and entries older than a few
    /// minutes expire daemon-side. Empty on older daemons.
    #[serde(default)]
    pub recent_inbound: Vec<RecentInbound>,
}

/// One live inbound input session: who dialed in, from where.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ActiveSession {
    pub fingerprint_hex: String,
    pub node_name: String,
    pub address: String,
    /// Administrative link epoch from the dialer's Hello. The station UI
    /// dials its half back with the same value; absent on older daemons.
    #[serde(default)]
    pub link_id: Option<u64>,
    /// Peer device kind. Android controllers never listen on a daemon
    /// port: consumers must not dial them back or arrange them into
    /// the screen grid. Absent on older daemons (defaults to Desktop).
    #[serde(default)]
    pub kind: ClientKind,
    /// Input events (motion/keys/buttons/wheel, stream plus datagram)
    /// received from this peer on this session. Monotonic per
    /// registration; resets when the session is replaced. Zero on older
    /// daemons that predate the field — treat zero as "no signal", never
    /// as "idle", so mixed-version links keep the pre-activity behavior.
    #[serde(default)]
    pub input_events: u64,
    /// True once this peer has taken the cursor (PointerHandoff received)
    /// on this session: the peer IS driving us, not merely linked. False
    /// for a linked-but-idle dial-back, and on older daemons that predate
    /// the field. The outbound drive loop reads it (via Status) to break
    /// the dual-drive idle standoff: both sides driving with no input
    /// flowing either way would otherwise sit suppressed forever.
    ///
    /// STICKY by construction: the flag clears when the session ends, not
    /// when the peer's user stops moving. Auto-yield must therefore never
    /// read it alone — a two-way-edge dial-back keeps the session open for
    /// hours, so after one takeover the flag would read "peer is driving
    /// us" forever and yank every later crossing home. Pair it with
    /// `last_input_age_ms`.
    #[serde(default)]
    pub driving: bool,
    /// Milliseconds since this peer last sent input OR took the cursor on
    /// this session (freshness stamp for `driving`, see above). `None`
    /// when the peer has sent nothing since it dialed, and on older
    /// daemons that predate the field: consumers must then treat the peer
    /// as "not provably driving right now" — a link we cannot time-stamp
    /// is exactly the link we must not pre-empt on.
    #[serde(default)]
    pub last_input_age_ms: Option<u64>,
}

/// A recently seen inbound peer: dialed us, session since ended (or
/// still live — live ones also appear in `sessions`). Lets a late UI
/// dial its half back without waiting for the next drive episode.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RecentInbound {
    pub fingerprint_hex: String,
    pub node_name: String,
    pub address: String,
    /// Administrative link epoch from the dialer's Hello, if any.
    #[serde(default)]
    pub link_id: Option<u64>,
    /// Peer device kind (see ActiveSession.kind); defaults to Desktop
    /// on older daemons.
    #[serde(default)]
    pub kind: ClientKind,
    /// Seconds since this peer last held a live inbound session.
    pub last_seen_secs_ago: u64,
}

/// A remote identity that completed the network half of pairing and is
/// waiting for this machine's explicit local approval.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PendingPairing {
    pub node_name: String,
    pub fingerprint_hex: String,
    pub address: String,
    /// Six-digit numeric-comparison code derived from both endpoints'
    /// fingerprints. Both machines display the same value so the two users
    /// can compare digits instead of 128 hexadecimal characters.
    #[serde(default)]
    pub verification_code: String,
}

/// A paired peer dialing a fresh link epoch, waiting for this machine's
/// explicit local approval before any input flows. Pairing trust alone
/// never auto-opens a link: every new epoch is a deliberate human
/// decision on the driven side.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PendingLink {
    pub node_name: String,
    pub fingerprint_hex: String,
    pub address: String,
    /// Administrative link epoch from the dialer's Hello.
    #[serde(default)]
    pub link_id: Option<u64>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub enum ControlResponse {
    Status(DaemonStatus),
    Config(Config),
    Paired {
        fingerprint_hex: String,
    },
    Peers(Vec<Peer>),
    Unpaired {
        fingerprint_hex: String,
    },
    PendingPairings(Vec<PendingPairing>),
    PairingApproved {
        fingerprint_hex: String,
    },
    PairingRejected {
        fingerprint_hex: String,
    },
    PendingLinks(Vec<PendingLink>),
    LinkApproved {
        fingerprint_hex: String,
        #[serde(default)]
        link_id: Option<u64>,
    },
    LinkRejected {
        fingerprint_hex: String,
        #[serde(default)]
        link_id: Option<u64>,
    },
    Pinned {
        fingerprint_hex: String,
    },
    Applied {
        restart_required: bool,
    },
    SessionDropped {
        fingerprint_hex: String,
    },
    LinkEnded {
        link_id: u64,
    },
    /// One link ended locally in a single [`ControlRequest::DisconnectLink`]
    /// call (ban + session drop + peer notify scheduled).
    Disconnected {
        #[serde(default)]
        fingerprint_hex: Option<String>,
        #[serde(default)]
        link_id: Option<u64>,
    },
    /// The peer's daemon acknowledged our Disconnect (`NotifyPeerEnded`
    /// sent `LinkEnded` to it). Local teardown proceeds regardless.
    PeerNotified {
        fingerprint_hex: String,
    },
    /// The daemon-owned identity for [`ControlRequest::ExportIdentity`].
    /// Hex-encoded DER (see `pairing::hex_encode`); empty on older daemons.
    Identity {
        cert_der_hex: String,
        key_der_hex: String,
    },
    /// One chunk of the latest relayed peer paste (see [`ClipboardUpdate`]).
    /// Older daemons answer `Error` for the unknown `ClipboardPoll`
    /// request instead — the UI then simply skips clipboard relay.
    ClipboardUpdate(ClipboardUpdate),
    Error {
        message: String,
    },
}

pub async fn write_request<W>(writer: &mut W, request: &ControlRequest) -> std::io::Result<()>
where
    W: AsyncWrite + Unpin,
{
    write_json_frame(writer, request).await
}

pub async fn read_request<R>(reader: &mut R) -> std::io::Result<Option<ControlRequest>>
where
    R: AsyncRead + Unpin,
{
    read_json_frame(reader).await
}

pub async fn write_response<W>(writer: &mut W, response: &ControlResponse) -> std::io::Result<()>
where
    W: AsyncWrite + Unpin,
{
    write_json_frame(writer, response).await
}

pub async fn read_response<R>(reader: &mut R) -> std::io::Result<Option<ControlResponse>>
where
    R: AsyncRead + Unpin,
{
    read_json_frame(reader).await
}

async fn write_json_frame<W, T>(writer: &mut W, value: &T) -> std::io::Result<()>
where
    W: AsyncWrite + Unpin,
    T: Serialize,
{
    let mut frame = Vec::with_capacity(256);
    frame.extend_from_slice(&[0u8; 4]);
    serde_json::to_writer(&mut frame, value)
        .map_err(|error| std::io::Error::new(std::io::ErrorKind::InvalidData, error))?;
    let payload_len = frame.len() - 4;
    if payload_len == 0 || payload_len > MAX_CONTROL_FRAME_SIZE {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "control message exceeds maximum frame size",
        ));
    }
    frame[..4].copy_from_slice(&(payload_len as u32).to_be_bytes());
    writer.write_all(&frame).await?;
    writer.flush().await
}

async fn read_json_frame<R, T>(reader: &mut R) -> std::io::Result<Option<T>>
where
    R: AsyncRead + Unpin,
    T: for<'de> Deserialize<'de>,
{
    let mut header = [0u8; 4];
    match reader.read_exact(&mut header).await {
        Ok(_) => {}
        Err(error) if error.kind() == std::io::ErrorKind::UnexpectedEof => return Ok(None),
        Err(error) => return Err(error),
    }
    let size = u32::from_be_bytes(header) as usize;
    if size == 0 || size > MAX_CONTROL_FRAME_SIZE {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            format!("invalid control frame size: {size}"),
        ));
    }
    let mut payload = vec![0u8; size];
    reader.read_exact(&mut payload).await?;
    serde_json::from_slice(&payload)
        .map(Some)
        .map_err(|error| std::io::Error::new(std::io::ErrorKind::InvalidData, error))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn control_frames_round_trip() {
        let (mut left, mut right) = tokio::io::duplex(1024);
        let request = ControlRequest::SetConfig {
            device_name: Some("office-controller".into()),
            mode: Some(Mode::ServerClient),
            allow_lock_screen_control: Some(true),
            allow_prelogin_auto_connect: Some(true),
            listen_port: Some(42110),
            layout: None,
            auto_connect_address: Some("127.0.0.1:42110".into()),
            clear_auto_connect: false,
            clipboard_enabled: Some(true),
            clipboard_max_mb: Some(2),
            edge_mode: Some(EdgeMode::Double),
            transport: Some(TransportProtocol::Udp),
            reverse_scroll: None,
            auto_discover: Some(true),
            double_edge_style: None,
            auto_connect_enabled: Some(true),
            manual_control_enabled: Some(false),
            hotkey_switch_enabled: Some(true),
        };
        let expected_address = "127.0.0.1:42110".to_owned();
        let sender = tokio::spawn(async move {
            write_request(&mut left, &request).await.unwrap();
        });
        let Some(ControlRequest::SetConfig {
            device_name,
            mode,
            allow_lock_screen_control,
            allow_prelogin_auto_connect,
            listen_port,
            layout,
            auto_connect_address,
            clear_auto_connect,
            clipboard_enabled,
            clipboard_max_mb,
            edge_mode,
            transport,
            reverse_scroll,
            auto_discover,
            double_edge_style,
            auto_connect_enabled,
            manual_control_enabled,
            hotkey_switch_enabled,
        }) = read_request(&mut right).await.unwrap()
        else {
            panic!("expected SetConfig request");
        };
        assert_eq!(device_name.as_deref(), Some("office-controller"));
        assert_eq!(mode, Some(Mode::ServerClient));
        assert_eq!(allow_lock_screen_control, Some(true));
        assert_eq!(allow_prelogin_auto_connect, Some(true));
        assert_eq!(listen_port, Some(42110));
        assert!(layout.is_none());
        assert_eq!(
            auto_connect_address.as_deref(),
            Some(expected_address.as_str())
        );
        assert!(!clear_auto_connect);
        assert_eq!(clipboard_enabled, Some(true));
        assert_eq!(clipboard_max_mb, Some(2));
        assert_eq!(edge_mode, Some(EdgeMode::Double));
        assert_eq!(transport, Some(TransportProtocol::Udp));
        assert_eq!(reverse_scroll, None);
        assert_eq!(auto_discover, Some(true));
        assert_eq!(double_edge_style, None);
        assert_eq!(auto_connect_enabled, Some(true));
        assert_eq!(manual_control_enabled, Some(false));
        assert_eq!(hotkey_switch_enabled, Some(true));
        sender.await.unwrap();
    }

    #[test]
    fn older_set_config_frames_default_device_name_to_preserve() {
        let request: ControlRequest = serde_json::from_str(
            r#"{
                "SetConfig": {
                    "mode": "Bidirectional",
                    "allow_lock_screen_control": false,
                    "listen_port": null,
                    "layout": null,
                    "auto_connect_address": null,
                    "clear_auto_connect": false,
                    "clipboard_enabled": null
                }
            }"#,
        )
        .unwrap();
        let ControlRequest::SetConfig { device_name, .. } = request else {
            panic!("expected SetConfig request");
        };
        assert!(device_name.is_none());
    }

    #[test]
    fn partial_set_config_defaults_policy_fields_to_preserve() {
        let request: ControlRequest = serde_json::from_str(
            r#"{
                "SetConfig": {
                    "device_name": "new-name",
                    "listen_port": null,
                    "layout": null,
                    "auto_connect_address": null,
                    "clear_auto_connect": false,
                    "clipboard_enabled": null
                }
            }"#,
        )
        .unwrap();
        let ControlRequest::SetConfig {
            mode,
            allow_lock_screen_control,
            edge_mode,
            ..
        } = request
        else {
            panic!("expected SetConfig request");
        };
        assert!(mode.is_none());
        assert!(allow_lock_screen_control.is_none());
        assert!(edge_mode.is_none());
    }

    #[test]
    fn older_daemon_status_defaults_edge_mode_to_double() {
        let status: DaemonStatus = serde_json::from_str(
            r#"{
                "node_name": "old",
                "fingerprint_hex": "aa",
                "listen_port": 42110,
                "mode": "Bidirectional",
                "allow_lock_screen_control": false,
                "auto_connect_address": null,
                "clipboard_enabled": false,
                "peer_count": 0,
                "active_session_count": 0,
                "uptime_seconds": 0
            }"#,
        )
        .unwrap();
        assert_eq!(status.edge_mode, EdgeMode::Double);
        assert_eq!(
            status.clipboard_max_mb,
            kvm_core::config::DEFAULT_CLIPBOARD_MAX_MB
        );
        assert!(status.auto_discover);
        assert_eq!(status.double_edge_style, DoubleEdgeStyle::Mirror);
    }

    #[test]
    fn older_daemon_session_defaults_input_events_to_zero() {
        // A 0.9.32-era session object carries no activity counter: it
        // must parse, and zero must mean "no signal" (never "idle").
        let status: DaemonStatus = serde_json::from_str(
            r#"{
                "node_name": "new",
                "fingerprint_hex": "bb",
                "listen_port": 42110,
                "mode": "Bidirectional",
                "allow_lock_screen_control": false,
                "auto_connect_address": null,
                "clipboard_enabled": false,
                "peer_count": 1,
                "active_session_count": 1,
                "uptime_seconds": 1,
                "sessions": [
                    {
                        "fingerprint_hex": "bb",
                        "node_name": "peer",
                        "address": "192.168.1.7:42110",
                        "link_id": 7
                    },
                    {
                        "fingerprint_hex": "cc",
                        "node_name": "peer2",
                        "address": "192.168.1.8:42110",
                        "link_id": 8,
                        "input_events": 41
                    }
                ]
            }"#,
        )
        .unwrap();
        assert_eq!(status.sessions.len(), 2);
        assert_eq!(status.sessions[0].input_events, 0);
        assert_eq!(status.sessions[1].input_events, 41);
        // Pre-driving-flag sessions are merely linked, never driving —
        // the idle-dual arbitration must not read them as drives.
        assert!(!status.sessions[0].driving);
        assert!(!status.sessions[1].driving);
        assert!(status.peer_ended_links.is_empty());
        assert!(status.recent_inbound.is_empty());
    }

    #[test]
    fn recent_inbound_parses_and_defaults() {
        let status: DaemonStatus = serde_json::from_str(
            r#"{
                "node_name": "new",
                "fingerprint_hex": "bb",
                "listen_port": 42110,
                "mode": "Bidirectional",
                "allow_lock_screen_control": false,
                "auto_connect_address": null,
                "clipboard_enabled": false,
                "peer_count": 0,
                "active_session_count": 0,
                "uptime_seconds": 0,
                "recent_inbound": [
                    {
                        "fingerprint_hex": "cc",
                        "node_name": "peer2",
                        "address": "192.168.1.8:42110",
                        "link_id": 8,
                        "last_seen_secs_ago": 3
                    }
                ]
            }"#,
        )
        .unwrap();
        assert_eq!(status.recent_inbound.len(), 1);
        assert_eq!(status.recent_inbound[0].link_id, Some(8));
        assert_eq!(status.recent_inbound[0].last_seen_secs_ago, 3);
    }
}
