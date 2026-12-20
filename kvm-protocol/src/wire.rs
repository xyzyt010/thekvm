//! Length-delimited application messages carried over QUIC streams.

use kvm_core::{ClientKind, InputEvent, InputPacket, InputState, Mode, WheelDelta};
use serde::{Deserialize, Serialize};
use std::time::{Duration, Instant};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};

pub const MAX_FRAME_SIZE: usize = 64 * 1024;
pub const MAX_NODE_NAME_BYTES: usize = 128;
const MAX_REJECT_REASON_BYTES: usize = 1024;
/// Text clipboard synchronization stays inside the 64KB framing: small
/// pastes ride one bounded message, large ones stream as 48KB chunks
/// (see ClipboardStart/Chunk/End). Rich/file payloads belong to a future
/// transfer protocol. The absolute per-update ceiling lives here so no
/// peer can force unbounded buffering; the per-link cap is configured
/// (see Config::clipboard_max_bytes) and always <= this.
pub const MAX_CLIPBOARD_TEXT_BYTES: usize = 48 * 1024;
/// Largest single clipboard update any peer may announce, in bytes. Must
/// stay in sync with Config::MAX_CLIPBOARD_MAX_MB (currently 128 MiB):
/// a lower wire ceiling silently rejected configured file transfers
/// between the cap the sender allowed and the validator accepted.
pub const MAX_CLIPBOARD_UPDATE_BYTES: u64 = 128 * 1024 * 1024;

/// Maximum entries (files + directory markers) in one recursive clipboard
/// tree transfer on new peers. Legacy peers still enforce the old 64-entry
/// cap; the sender downgrades when a peer does not advertise
/// `clipboard_tree`.
pub const MAX_CLIPBOARD_FILES: usize = 2048;
/// Keep motion datagrams below the usual QUIC path-MTU budget. Key/button
/// transitions remain on the reliable stream; motion and wheel updates may be
/// dropped when the network is congested.
pub const MAX_DATAGRAM_SIZE: usize = 1200;

const DATAGRAM_MOUSE_MOVE: u8 = 1;
const DATAGRAM_WHEEL: u8 = 2;
const DATAGRAM_SMOOTH_WHEEL: u8 = 3;
const DATAGRAM_VERSION: u8 = 1;
const DATAGRAM_MOUSE_MOVE_SIZE: usize = 1 + 1 + 8 + 4 + 4;
const DATAGRAM_WHEEL_SIZE: usize = 1 + 1 + 8 + 2 + 2;
const DATAGRAM_SMOOTH_WHEEL_SIZE: usize = 1 + 1 + 8 + 4 + 4;

#[derive(Debug, Clone, Copy, Serialize, Deserialize)]
pub struct DatagramInput {
    pub sequence: u64,
    pub event: InputEvent,
}

pub fn encode_input_datagram(packet: DatagramInput) -> std::io::Result<Vec<u8>> {
    // Pointer updates are the hottest part of a KVM session. Keep them
    // deliberately smaller than the reliable JSON control frames so QUIC can
    // carry many updates without allocator or parser overhead. The format is:
    // version (u8), kind (u8), sequence (u64 BE), then signed big-endian
    // event fields. A version byte lets a future receiver reject or migrate
    // a datagram format without guessing from its length.
    let mut payload = Vec::with_capacity(DATAGRAM_MOUSE_MOVE_SIZE);
    payload.extend_from_slice(&[
        DATAGRAM_VERSION,
        match packet.event {
            InputEvent::MouseMove { .. } => DATAGRAM_MOUSE_MOVE,
            InputEvent::Wheel(_) => DATAGRAM_WHEEL,
            InputEvent::SmoothWheel { .. } => DATAGRAM_SMOOTH_WHEEL,
            _ => {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::InvalidInput,
                    "only pointer motion and wheel events may use datagrams",
                ))
            }
        },
    ]);
    payload.extend_from_slice(&packet.sequence.to_be_bytes());
    match packet.event {
        InputEvent::MouseMove { dx, dy } => {
            payload.extend_from_slice(&dx.to_be_bytes());
            payload.extend_from_slice(&dy.to_be_bytes());
        }
        InputEvent::Wheel(WheelDelta { x, y }) => {
            payload.extend_from_slice(&x.to_be_bytes());
            payload.extend_from_slice(&y.to_be_bytes());
        }
        InputEvent::SmoothWheel { x, y } => {
            payload.extend_from_slice(&x.to_be_bytes());
            payload.extend_from_slice(&y.to_be_bytes());
        }
        _ => unreachable!("event kind was validated above"),
    }
    debug_assert!(payload.len() <= MAX_DATAGRAM_SIZE);
    Ok(payload)
}

pub fn decode_input_datagram(payload: &[u8]) -> std::io::Result<DatagramInput> {
    if payload.len() > MAX_DATAGRAM_SIZE {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            "invalid input datagram size",
        ));
    }
    let version = *payload.first().ok_or_else(|| {
        std::io::Error::new(std::io::ErrorKind::InvalidData, "empty input datagram")
    })?;
    if version != DATAGRAM_VERSION {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            "unsupported input datagram version",
        ));
    }
    let kind = *payload.get(1).ok_or_else(|| {
        std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            "missing input datagram kind",
        )
    })?;
    let (expected_size, sequence) = match kind {
        DATAGRAM_MOUSE_MOVE if payload.len() == DATAGRAM_MOUSE_MOVE_SIZE => {
            (DATAGRAM_MOUSE_MOVE_SIZE, read_u64(&payload[2..10]))
        }
        DATAGRAM_WHEEL if payload.len() == DATAGRAM_WHEEL_SIZE => {
            (DATAGRAM_WHEEL_SIZE, read_u64(&payload[2..10]))
        }
        DATAGRAM_SMOOTH_WHEEL if payload.len() == DATAGRAM_SMOOTH_WHEEL_SIZE => {
            (DATAGRAM_SMOOTH_WHEEL_SIZE, read_u64(&payload[2..10]))
        }
        _ => {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                "invalid input datagram kind or size",
            ))
        }
    };
    debug_assert_eq!(payload.len(), expected_size);
    let event = match kind {
        DATAGRAM_MOUSE_MOVE => InputEvent::MouseMove {
            dx: read_i32(&payload[10..14]),
            dy: read_i32(&payload[14..18]),
        },
        DATAGRAM_WHEEL => InputEvent::Wheel(WheelDelta {
            x: read_i16(&payload[10..12]),
            y: read_i16(&payload[12..14]),
        }),
        DATAGRAM_SMOOTH_WHEEL => InputEvent::SmoothWheel {
            x: read_i32(&payload[10..14]),
            y: read_i32(&payload[14..18]),
        },
        _ => unreachable!("datagram kind was validated above"),
    };
    Ok(DatagramInput { sequence, event })
}

fn read_u64(bytes: &[u8]) -> u64 {
    u64::from_be_bytes(bytes.try_into().expect("validated u64 field size"))
}

fn read_i32(bytes: &[u8]) -> i32 {
    i32::from_be_bytes(bytes.try_into().expect("validated i32 field size"))
}

fn read_i16(bytes: &[u8]) -> i16 {
    i16::from_be_bytes(bytes.try_into().expect("validated i16 field size"))
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct ScreenGeometry {
    pub screen_id: u32,
    pub width: u32,
    pub height: u32,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Hello {
    pub node_name: String,
    pub mode: Mode,
    /// Controller-only Android clients never capture local input. Defaults
    /// to Desktop so older peers stay compatible.
    #[serde(default)]
    pub client_kind: ClientKind,
    /// Requests permission to operate while the receiver is locked or at the
    /// login greeter. The receiver must independently enable this locally.
    pub lock_screen_requested: bool,
    /// Negotiates normal logged-in text clipboard synchronization. Both ends
    /// must opt in; this capability is independent of lock-screen input.
    #[serde(default)]
    pub clipboard_enabled: bool,
    /// This peer can receive recursive clipboard folder trees: relative
    /// paths + explicit directory entries in `ClipboardFileStart`. Absent
    /// on older peers, which receive the legacy flat-basename file transfer.
    #[serde(default)]
    pub clipboard_tree: bool,
    /// Logical coordinate space advertised by the sending desktop. This is
    /// optional so older peers can still establish an input session.
    #[serde(default)]
    pub screen_geometry: Option<ScreenGeometry>,
    /// The sender captures and understands high-resolution touchpad scroll
    /// (`InputEvent::SmoothWheel`). Absent/false on older peers, which only
    /// ever see downgraded detent `Wheel` events.
    #[serde(default)]
    pub smooth_scroll: bool,
    /// The sender may emit raw `InputEvent::Pinch`/`PinchEnd` gestures.
    /// Absent/false on older peers, for which the sender expands every
    /// gesture into Ctrl+wheel before sending.
    #[serde(default)]
    pub pinch_zoom: bool,
    /// The sender opens a second stream per episode carrying only
    /// `MouseMove` frames, so pointer floods (and their loss stalls) can
    /// never queue behind — or stall — keys, buttons, and wheel on the
    /// main episode stream. Absent/false on older peers: everything rides
    /// the one episode stream, as before.
    #[serde(default)]
    pub motion_lane: bool,
    /// Administrative link epoch both sides share for this link: the UI that
    /// the user pressed Connect on mints it, and the station side learns it
    /// from the inbound session and dials back with the same value. Either
    /// side's Disconnect bans the epoch locally, so a stale redial is
    /// rejected instead of resurrecting a dead link as a zombie. Absent on
    /// older peers (no banning possible across versions).
    #[serde(default)]
    pub link_id: Option<u64>,
    /// The sender can emit pointer motion over the low-latency UDP fast
    /// path (same pairing trust, key derived from the QUIC verify). Absent/
    /// false on older peers, which stay on the episode stream. The receiver
    /// enables it by replying with `udp_motion` in Accepted.
    #[serde(default)]
    pub udp_motion: bool,
    /// The sender computes handoff wirepoints with the Deskflow overshoot
    /// model: wire = peer edge pixel, remainder delta carries the tracked
    /// cursor to the overshoot-derived landing (sender virtual == receiver
    /// tracked). The receiver must NOT edge-snap such wirepoints. Absent/
    /// false on older peers, which send the legacy fixed-inset wirepoint
    /// (receiver snaps + hop debit applies). Enabled by replying with
    /// `overshoot_entry` in Accepted.
    #[serde(default)]
    pub overshoot_entry: bool,
    /// The sender can drive the drag-and-drop bridge control plane
    /// (DragBegin/Position/Feedback/Leave/Drop/Cancel) on the episode
    /// stream. Absent/false on older peers and until the OS-level
    /// OLE/XDND impersonation lands (phase 2); the receiver enables it
    /// by replying with `drag_bridge` in Accepted.
    #[serde(default)]
    pub drag_bridge: bool,
    /// Per-peer pointer-speed slider (1..=10) this sender last set for
    /// the peer, with its last-writer-wins revision. Absent on older
    /// peers (neutral 5 implied). The receiver adopts the newer
    /// revision; Accepted echoes the winner back.
    #[serde(default)]
    pub pointer_speed: Option<u8>,
    /// Per-peer scroll-speed slider (1..=10); see `pointer_speed`.
    #[serde(default)]
    pub scroll_speed: Option<u8>,
    /// Fine pointer-speed multiplier in hundredths (20..=400 = 0.20x..=4.00x,
    /// 100 = 1.00x); additive over the legacy 1..=10 step. Absent on older
    /// peers and when unset (neutral 100 implied).
    #[serde(default)]
    pub pointer_speed_fine: Option<u16>,
    /// Fine scroll-speed multiplier in hundredths; see `pointer_speed_fine`.
    #[serde(default)]
    pub scroll_speed_fine: Option<u16>,
    /// Revision of the speed values above (wall-clock ms of the last
    /// change on whichever machine made it). 0 = never set.
    #[serde(default)]
    pub speeds_revision: u64,
    /// This sender applies pointer/scroll speed scaling to its own outgoing
    /// events (and tracks its virtual cursor in the same scaled space as the
    /// receiver's visible cursor). New receivers reply with
    /// `receiver_skips_speed_scale` and do not scale again; older receivers
    /// ignore this and keep their scaling, so the sender leaves its deltas
    /// raw when the reply lacks the acknowledgement.
    #[serde(default)]
    pub sender_scales_speeds: bool,
}

/// One machine placed in the multi-node grid. `col`/`row` are 0-based
/// cells in the 5x3 grid; a fingerprint may occur only once.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct MeshScreen {
    pub fingerprint_hex: String,
    pub node_name: String,
    pub col: i32,
    pub row: i32,
    /// Dialable address for this machine, when the pusher's book has
    /// one (additive; older pushers omit it). Receivers pin it so
    /// direct/chained spatial crossings to this neighbour can dial.
    #[serde(default)]
    pub address: Option<String>,
}

/// Distribute an entire multi-node arrangement to a linked desktop.
/// The receiver rebuilds its layout from these placements: adjacent cells
/// face each other, the rightmost cell wraps to the leftmost cell on the
/// same row, and the local machine occupies the cell carrying its own
/// fingerprint (so it needs no peer entry for itself).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct MeshConfig {
    /// kvm_core::Mode as its snake-case name: bidirectional / server_client
    /// / client_only. The receiver derives its own effective role from it.
    pub mode: String,
    #[serde(default)]
    pub screens: Vec<MeshScreen>,
    /// Spatial axis gates (default ON for older pushers): horizontal
    /// (left/right) and vertical (top/bottom) crossings, plus outer
    /// edge wrap-around vs bare clamp.
    #[serde(default = "default_mesh_true")]
    pub horizontal_edges: bool,
    #[serde(default = "default_mesh_true")]
    pub vertical_edges: bool,
    #[serde(default = "default_mesh_true")]
    pub wrap_edges: bool,
}

fn default_mesh_true() -> bool {
    true
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub enum WireMessage {
    Hello(Hello),
    MeshConfig(MeshConfig),
    PairRequest {
        node_name: String,
        fingerprint_hex: String,
        #[serde(default)]
        client_kind: ClientKind,
        /// Typed station code (the digits shown on the other computer's
        /// screen), when the user entered one. Absent for classic
        /// compare-codes pairing and for older peers. The station verifies
        /// it against its rotating code; a wrong code simply falls back to
        /// the compare flow instead of failing.
        #[serde(default)]
        pairing_code: Option<String>,
    },
    PairChallenge {
        node_name: String,
        fingerprint_hex: String,
        /// Six-digit numeric-comparison code the initiating side can verify
        /// against its own derivation of the same two fingerprints. Absent
        /// when the peer predates this field; present peers must agree.
        #[serde(default)]
        verification_code: Option<String>,
        /// True when the station already approved this exact request because
        /// the initiator typed the station's rotating pairing code. The
        /// initiator must then finish WITHOUT showing a compare screen:
        /// nobody on the station side needs to click anything. Absent/false
        /// for classic compare-codes pairings and older peers.
        #[serde(default)]
        pre_approved: bool,
    },
    PairConfirm {
        server_fingerprint_hex: String,
    },
    Accepted {
        lock_screen_enabled: bool,
        #[serde(default)]
        clipboard_enabled: bool,
        /// This receiver can apply recursive clipboard folder trees (see
        /// Hello `clipboard_tree`). Absent/false on older peers.
        #[serde(default)]
        clipboard_tree: bool,
        /// Logical coordinate space used by this receiver's local screen.
        #[serde(default)]
        screen_geometry: Option<ScreenGeometry>,
        /// The receiver injects high-resolution touchpad scroll. The sender
        /// downgrades to detent `Wheel` when this is absent/false.
        #[serde(default)]
        smooth_scroll: bool,
        /// The receiver handles raw `InputEvent::Pinch`/`PinchEnd` — natively
        /// (OS-level gesture injection) or via a local Ctrl+wheel fallback —
        /// so the sender passes gestures through. Absent/false on older
        /// peers, which only ever see sender-expanded Ctrl+wheel.
        #[serde(default)]
        pinch_zoom: bool,
        /// The receiver accepts the per-episode motion lane (see Hello):
        /// `MouseMove` arrives on its own stream while everything else
        /// stays ordered on the episode stream. Absent/false on older
        /// peers, which read all input off the one stream.
        #[serde(default)]
        motion_lane: bool,
        /// The receiver accepts UDP fast-path pointer motion for this link
        /// (see Hello `udp_motion`). Absent/false on older peers.
        #[serde(default)]
        udp_motion: bool,
        /// The receiver accepts overshoot-model handoff wirepoints (see
        /// Hello `overshoot_entry`): no edge snap, no hop debit.
        /// Absent/false on older peers.
        #[serde(default)]
        overshoot_entry: bool,
        /// The receiver accepts Drag* bridge messages for this link
        /// (see Hello `drag_bridge`). Absent/false on older peers, and
        /// while the bridge is control-plane-only (phase 1).
        #[serde(default)]
        drag_bridge: bool,
        /// Winning per-peer pointer-speed slider after episode-open
        /// revision arbitration (see Hello). Absent on older peers.
        #[serde(default)]
        pointer_speed: Option<u8>,
        /// Winning per-peer scroll-speed slider; see `pointer_speed`.
        #[serde(default)]
        scroll_speed: Option<u8>,
        /// Revision of the winning speed values.
        #[serde(default)]
        speeds_revision: u64,
        /// Fine pointer-speed multiplier in hundredths; see Hello.
        #[serde(default)]
        pointer_speed_fine: Option<u16>,
        /// Fine scroll-speed multiplier in hundredths; see Hello.
        #[serde(default)]
        scroll_speed_fine: Option<u16>,
        /// The sender announced `sender_scales_speeds`; this receiver skips
        /// its own scaling so deltas are scaled exactly once, in the same
        /// coordinate space as the driver's virtual cursor/edge logic.
        #[serde(default)]
        receiver_skips_speed_scale: bool,
    },
    Input(InputPacket),
    /// Arbitrary Unicode text from a controller-only client (the Android
    /// typing bar). `paste` selects the injection method: false = synthesize
    /// real keystrokes at the cursor, true = put the text on the desktop
    /// clipboard for an explicit paste. New variant; desktop peers built
    /// before this field simply never send it.
    TextInput {
        text: String,
        #[serde(default)]
        paste: bool,
        /// Sender sequence for the delivery acknowledgement. 0 (legacy
        /// senders) means fire-and-forget: no `TextResult` is owed.
        #[serde(default)]
        seq: u64,
    },
    /// Delivery verdict for one `TextInput`: `ok` is true only when the
    /// text was actually injected on the receiver. Controller-only
    /// clients (Android) hold their field text until this arrives, so a
    /// failed injection never silently eats what the user typed.
    TextResult {
        #[serde(default)]
        seq: u64,
        ok: bool,
    },
    /// Reliable sender state snapshot, sent before the first event on every
    /// newly established input session.
    StateSync(InputState),
    /// Bounded plain-text clipboard update for normal logged-in sessions.
    /// Single-shot path for small pastes; larger ones use the
    /// Start/Chunk/End stream below (same revision across all three).
    ClipboardText {
        revision: u64,
        text: String,
    },
    /// Single-shot image paste (PNG bytes as base64 — JSON carries only
    /// UTF-8, so binary rides base64; the receiver decodes and enforces
    /// the caps on the DECODED bytes). Larger screenshots use the
    /// ImageStart/Chunk/End stream below (same revision throughout).
    ClipboardImage {
        revision: u64,
        width: u32,
        height: u32,
        /// PNG-encoded image bytes, base64.
        png_base64: String,
    },
    /// Large-paste header: total UTF-8 bytes and chunk count. The receiver
    /// buffers only up to its configured cap and drops anything larger
    /// before the first chunk arrives.
    ClipboardStart {
        revision: u64,
        total_bytes: u64,
        chunks: u32,
    },
    /// Large image-paste header: total base64 bytes and chunk count, plus
    /// the decoded dimensions for the UI to size the paste. Same
    /// buffering caps as the text header below.
    ClipboardImageStart {
        revision: u64,
        total_bytes: u64,
        chunks: u32,
        width: u32,
        height: u32,
    },
    /// One chunk of a large paste (UTF-8, split on char boundaries,
    /// `index` from 0). Ordered with everything else on the episode
    /// stream, so the receiver appends in arrival order.
    ClipboardChunk {
        revision: u64,
        index: u32,
        data: String,
    },
    /// One chunk of a large image paste (base64 slice, `index` from 0).
    /// Base64 is ASCII, so any split point is safe — unlike text, no
    /// char-boundary walk is needed. Ordered with everything else on
    /// the episode stream; the receiver concatenates in arrival order
    /// and decodes once at End.
    ClipboardImageChunk {
        revision: u64,
        index: u32,
        data: String,
    },
    /// End of a large paste: the receiver applies the buffer only when
    /// the revision matches an open assembly and the received bytes equal
    /// the declared total (truncation fails closed, like Deskflow's
    /// DataEnd).
    ClipboardEnd {
        revision: u64,
    },
    /// End of a large image paste: same byte-exactness rule as the text
    /// End above, then base64-decode, PNG-decode, and cap-check before
    /// the paste lands anywhere.
    ClipboardImageEnd {
        revision: u64,
    },
    /// Start of a file-list clipboard transfer (CB-04): announced before
    /// one FileStart/Chunk/End per file. `total_bytes` is the aggregate
    /// decoded size so the receiver refuses over-cap BEFORE allocating.
    /// `files` is the file count; FilesEnd recompares it (fail-closed).
    ClipboardFilesStart {
        revision: u64,
        total_bytes: u64,
        files: u32,
    },
    /// One entry inside a file-list transfer. `name` is a bare basename
    /// (never a path); sizes are counted AFTER base64 decode. New peers add
    /// `relative_path` for nested/folder entries and `is_directory` for
    /// directory markers (zero bytes, zero chunks); older peers ignore the
    /// extra fields and only ever receive the legacy flat format.
    ClipboardFileStart {
        revision: u64,
        name: String,
        total_bytes: u64,
        chunks: u32,
        #[serde(default)]
        relative_path: Option<String>,
        #[serde(default)]
        is_directory: bool,
    },
    /// One base64 slice of the current file (ASCII; any split is safe).
    ClipboardFileChunk {
        revision: u64,
        index: u32,
        data: String,
    },
    /// End of one file inside the transfer.
    ClipboardFileEnd {
        revision: u64,
    },
    /// End of the whole file-list transfer: the receiver stages the files
    /// it accumulated and applies them as a file-list clipboard only when
    /// every announced file arrived.
    ClipboardFilesEnd {
        revision: u64,
        files: u32,
    },
    /// Drag-and-drop bridge control plane, phase 1 (state machine,
    /// timeouts, cancel safety; OS impersonation in phase 2). Only
    /// sent when both sides negotiated `drag_bridge`. `transfer_id`
    /// ties one whole drag together; `formats` are MIME types
    /// (v1: files only, `text/uri-list`).
    DragBegin {
        transfer_id: u64,
        formats: Vec<String>,
    },
    /// Driver pointer position over the receiver's screen, in the
    /// receiver's logical coordinates.
    DragPosition {
        transfer_id: u64,
        x: i32,
        y: i32,
    },
    /// Receiver verdict for the last position: a drop target there
    /// accepts this drag (its highlight is on).
    DragFeedback {
        transfer_id: u64,
        accepted: bool,
    },
    /// Driver pointer left the receiver's screen mid-drag. The drag
    /// itself continues driver-side; the remote target disarms.
    DragLeave {
        transfer_id: u64,
    },
    /// Driver released over an accepting target: drop now.
    DragDrop {
        transfer_id: u64,
    },
    /// Either side aborted the drag (timeout, Escape, link loss).
    /// Receivers must end the drag and force-release held buttons.
    DragCancel {
        transfer_id: u64,
    },
    /// Live per-peer pointer/scroll speed change (either side may
    /// send; sliders are 1..=10, 5 = 1.0x). Last-writer-wins by
    /// `revision` (wall-clock ms of the change): the receiver
    /// applies strictly newer revisions and persists them into its
    /// peer book, so a change made on the controller side reaches
    /// the controlled side mid-episode and vice versa.
    PointerSettings {
        pointer: u8,
        scroll: u8,
        revision: u64,
        /// Fine pointer-speed multiplier in hundredths; absent from older
        /// peers -> derive from `pointer`.
        #[serde(default)]
        pointer_fine: Option<u16>,
        /// Fine scroll-speed multiplier in hundredths; absent -> legacy.
        #[serde(default)]
        scroll_fine: Option<u16>,
    },
    /// One file of the drag payload, announced before its chunks
    /// (mirrors ClipboardFileStart). `name` is a bare basename —
    /// receivers reject anything path-like. Sent by the driver right
    /// after DragBegin, before any position can be accepted.
    DragFileStart {
        transfer_id: u64,
        name: String,
        total_bytes: u64,
        chunks: u32,
    },
    /// One base64 slice of the current drag file (`index` from 0,
    /// arrival order; ASCII so any split point is safe).
    DragFileChunk {
        transfer_id: u64,
        name: String,
        index: u32,
        data: String,
    },
    /// End of one drag file (receiver validates byte count, then the
    /// file joins the staging set a drop may offer).
    DragFileEnd {
        transfer_id: u64,
        name: String,
    },
    /// End of the whole drag payload: staging is complete (and the
    /// receiver may start accepting positions) only when every
    /// announced file arrived byte-exact.
    DragFilesEnd {
        transfer_id: u64,
        files: u32,
    },
    ReleaseAll,
    /// Administrative link teardown: the sender's user pressed Disconnect
    /// for `link_id`. The receiver bans the epoch (like a local Disconnect
    /// would), drops the peer's live inbound sessions, and audits — so one
    /// Disconnect ends the link on BOTH computers even when no episode
    /// stream is live to close. First-frame only (like Hello); only a
    /// paired peer's association can deliver it, and the epoch still has
    /// to be served (unknown epochs audit-and-ignore... see receiver).
    /// Absent (None) on older peers, which never send it.
    LinkEnded {
        link_id: Option<u64>,
    },
    Ping {
        nonce: u64,
    },
    Pong {
        nonce: u64,
    },
    /// Establish the logical pointer position when control crosses a screen
    /// edge. The receiver may use this for a future absolute-pointer backend;
    /// relative input remains the authoritative event stream in this slice.
    ///
    /// MWB parity: screens are named by DEVICE NAME, never by number.
    /// Both sides number their own screens locally (self is always 1, first
    /// peer 2, …) and those numbers must never cross the wire as identity —
    /// one mirrored config once made every handoff in both directions fail
    /// closed with "peer handed off to screen 1, but this node is 2".
    /// `target_name` is authoritative; `screen_id` stays populated for
    /// debuggability and mixed-version fallback.
    PointerHandoff {
        screen_id: u32,
        /// Device name of the machine being driven (its own device_name).
        /// Empty on frames from older peers, which fall back to screen_id.
        #[serde(default)]
        target_name: String,
        x: u32,
        y: u32,
        /// Coordinate space in which x/y were calculated. The receiver maps
        /// it to its own configured screen when the dimensions differ.
        #[serde(default)]
        screen_geometry: Option<ScreenGeometry>,
    },
    /// Ask the controller to activate the screen reached from the receiver's
    /// edge. The controller may return locally when this is its self screen.
    /// Named like PointerHandoff: `target_name` (the controller-side screen
    /// name) is authoritative, `screen_id` is fallback for older peers.
    HandoffRequest {
        screen_id: u32,
        /// Screen name on the controller side to activate.
        #[serde(default)]
        target_name: String,
        x: u32,
        y: u32,
        /// Relative motion that crossed the edge, to be applied after the
        /// next peer establishes the target cursor position.
        #[serde(default)]
        dx: i32,
        #[serde(default)]
        dy: i32,
        /// Coordinate space in which x/y were calculated. The controller maps
        /// it to its own configured screen when the dimensions differ.
        #[serde(default)]
        screen_geometry: Option<ScreenGeometry>,
    },
    Reject {
        reason: String,
    },
}

/// Serialize one length-delimited frame (4-byte BE length + JSON payload).
/// Pure: callers that need frame-atomic bounded writes serialize once and
/// hand the bytes to `write_frame_bytes_bounded`.
pub fn frame_bytes(message: &WireMessage) -> std::io::Result<Vec<u8>> {
    validate_message(message)?;
    let mut frame = Vec::with_capacity(128);
    frame.extend_from_slice(&[0u8; 4]);
    serde_json::to_writer(&mut frame, message)
        .map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidData, e))?;
    let payload_len = frame.len() - 4;
    if payload_len > MAX_FRAME_SIZE {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "wire message exceeds maximum frame size",
        ));
    }
    frame[..4].copy_from_slice(&(payload_len as u32).to_be_bytes());
    Ok(frame)
}

pub async fn write_frame<W>(writer: &mut W, message: &WireMessage) -> std::io::Result<()>
where
    W: AsyncWrite + Unpin,
{
    let frame = frame_bytes(message)?;
    writer.write_all(&frame).await?;
    writer.flush().await
}

/// Bounded, frame-atomic write for the hot input path.
///
/// A plain `tokio::time::timeout(write_frame(..))` is NOT atomic: if the
/// writer accepted part of a frame and then pended on flow control, the
/// timeout drops the future with those bytes already in the stream, and
/// the next frame is appended after a partial one — the length-prefixed
/// stream desyncs and the episode dies (and a timed-out button press is
/// silently lost). This bounded variant writes in single `write` slices:
/// a slice that times out as *pending* has accepted zero bytes, so it is
/// safely retried; progress is tracked explicitly.
///
/// Outcomes:
/// - `Ok(true)` — the whole frame was accepted by the writer.
/// - `Ok(false)` — the overall deadline expired with **zero** bytes
///   accepted. The caller may drop or retry the frame; the stream is
///   still aligned.
/// - `Err(InvalidData)` — the deadline expired after a partial accept.
///   The stream is poisoned: the caller MUST abandon it (end the
///   episode) rather than reuse it. This never discards a begun frame
///   silently.
pub async fn write_frame_bounded<W>(
    writer: &mut W,
    message: &WireMessage,
    overall: Duration,
) -> std::io::Result<bool>
where
    W: AsyncWrite + Unpin,
{
    let bytes = frame_bytes(message)?;
    let deadline = Instant::now() + overall;
    let mut offset = 0usize;
    while offset < bytes.len() {
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            return if offset == 0 {
                Ok(false)
            } else {
                Err(std::io::Error::new(
                    std::io::ErrorKind::InvalidData,
                    "wire frame partially written before deadline; stream must be abandoned",
                ))
            };
        }
        let slice = remaining.min(Duration::from_millis(25));
        match tokio::time::timeout(slice, writer.write(&bytes[offset..])).await {
            Ok(Ok(0)) => {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::WriteZero,
                    "failed to write wire frame",
                ));
            }
            Ok(Ok(accepted)) => {
                offset += accepted;
            }
            Ok(Err(error)) => return Err(error),
            // Pending past the slice: this poll accepted nothing, so the
            // same slice is retried until the overall deadline.
            Err(_) => continue,
        }
    }
    // All bytes are accepted by the writer (QUIC buffers them); the flush
    // is advisory, so one short attempt is enough and its timeout does
    // not affect framing.
    let _ = tokio::time::timeout(Duration::from_millis(25), writer.flush()).await;
    Ok(true)
}

/// A clipboard tree relative path: forward-slash separated, relative only,
/// no empty/dot/dotdot components, no backslash/NUL/control, bounded length.
fn clipboard_relative_path_ok(path: &str) -> bool {
    if path.is_empty()
        || path.len() > 1024
        || path.starts_with('/')
        || path.ends_with('/')
        || path.contains('\\')
        || path.contains('\0')
        || path.chars().any(char::is_control)
    {
        return false;
    }
    path.split('/').all(|component| {
        !component.is_empty()
            && component != "."
            && component != ".."
            && component.len() <= 255
    })
}

pub fn validate_message(message: &WireMessage) -> std::io::Result<()> {
    let geometry = match message {
        WireMessage::Hello(hello) => {
            validate_node_name(&hello.node_name)?;
            hello.screen_geometry.as_ref()
        }
        WireMessage::Accepted {
            screen_geometry, ..
        }
        | WireMessage::PointerHandoff {
            screen_geometry, ..
        }
        | WireMessage::HandoffRequest {
            screen_geometry, ..
        } => screen_geometry.as_ref(),
        WireMessage::PairRequest {
            node_name,
            fingerprint_hex,
            pairing_code,
            ..
        } => {
            validate_node_name(node_name)?;
            validate_fingerprint(fingerprint_hex)?;
            // Lenient on purpose: a malformed typed code is a user typo,
            // and typos must fall back to the compare-codes flow — not kill
            // the whole request. The station semantic-checks the digits.
            if let Some(code) = pairing_code {
                if code.len() > 16 || code.chars().any(char::is_control) {
                    return Err(std::io::Error::new(
                        std::io::ErrorKind::InvalidInput,
                        "pairing code is too long or contains control characters",
                    ));
                }
            }
            None
        }
        WireMessage::PairChallenge {
            node_name,
            fingerprint_hex,
            verification_code,
            ..
        } => {
            validate_node_name(node_name)?;
            validate_fingerprint(fingerprint_hex)?;
            if let Some(code) = verification_code {
                if code.len() != 6 || !code.bytes().all(|byte| byte.is_ascii_digit()) {
                    return Err(std::io::Error::new(
                        std::io::ErrorKind::InvalidInput,
                        "pairing verification code must contain exactly six digits",
                    ));
                }
            }
            None
        }
        WireMessage::PairConfirm {
            server_fingerprint_hex,
        } => {
            validate_fingerprint(server_fingerprint_hex)?;
            None
        }
        WireMessage::Reject { reason } => {
            if reason.len() > MAX_REJECT_REASON_BYTES || reason.chars().any(char::is_control) {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::InvalidInput,
                    "rejection reason is empty, too long, or contains control characters",
                ));
            }
            None
        }
        _ => None,
    };
    if let Some(geometry) = geometry {
        if geometry.width == 0 || geometry.height == 0 {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                "screen geometry cannot have zero width or height",
            ));
        }
        if geometry.width > 1_000_000 || geometry.height > 1_000_000 {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                "screen geometry exceeds maximum dimension",
            ));
        }
    }
    // Speed sliders ride Hello/Accepted as options and live changes
    // as PointerSettings: legacy steps must stay inside 1..=10 and fine
    // hundredths inside 0.20x..=4.00x.
    let speed_values: [(Option<u8>, &str); 2] = match message {
        WireMessage::Hello(hello) => [
            (hello.pointer_speed, "pointer speed"),
            (hello.scroll_speed, "scroll speed"),
        ],
        WireMessage::Accepted {
            pointer_speed,
            scroll_speed,
            ..
        } => [
            (*pointer_speed, "pointer speed"),
            (*scroll_speed, "scroll speed"),
        ],
        WireMessage::PointerSettings {
            pointer, scroll, ..
        } => [(Some(*pointer), "pointer speed"), (Some(*scroll), "scroll speed")],
        _ => [(None, ""), (None, "")],
    };
    for (value, label) in speed_values {
        if let Some(step) = value {
            if !(crate::pairing::SPEED_STEP_MIN..=crate::pairing::SPEED_STEP_MAX).contains(&step) {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::InvalidInput,
                    format!("{label} slider step out of range"),
                ));
            }
        }
    }
    let speed_fine_values: [(Option<u16>, &str); 2] = match message {
        WireMessage::Hello(hello) => [
            (hello.pointer_speed_fine, "pointer fine speed"),
            (hello.scroll_speed_fine, "scroll fine speed"),
        ],
        WireMessage::Accepted {
            pointer_speed_fine,
            scroll_speed_fine,
            ..
        } => [
            (*pointer_speed_fine, "pointer fine speed"),
            (*scroll_speed_fine, "scroll fine speed"),
        ],
        WireMessage::PointerSettings {
            pointer_fine,
            scroll_fine,
            ..
        } => [
            (*pointer_fine, "pointer fine speed"),
            (*scroll_fine, "scroll fine speed"),
        ],
        _ => [(None, ""), (None, "")],
    };
    for (value, label) in speed_fine_values {
        if let Some(fine) = value {
            if !(crate::pairing::SPEED_FINE_MIN..=crate::pairing::SPEED_FINE_MAX).contains(&fine) {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::InvalidInput,
                    format!("{label} multiplier out of range"),
                ));
            }
        }
    }
    if let WireMessage::TextInput { text, .. } = message {
        if text.is_empty() || text.len() > MAX_CLIPBOARD_TEXT_BYTES {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                "text input is empty or exceeds maximum size",
            ));
        }
        if text.chars().any(|c| c == '\0') {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                "text input contains a NUL byte",
            ));
        }
    }
    if let WireMessage::ClipboardText { text, .. } = message {
        if text.len() > MAX_CLIPBOARD_TEXT_BYTES {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                "clipboard text exceeds maximum size",
            ));
        }
    }
    if let WireMessage::ClipboardImage {
        width,
        height,
        png_base64,
        ..
    } = message
    {
        if png_base64.len() > MAX_CLIPBOARD_TEXT_BYTES {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                "clipboard image exceeds maximum single-shot size",
            ));
        }
        validate_image_dims(*width, *height)?;
    }
    if let WireMessage::ClipboardChunk { data, .. }
    | WireMessage::ClipboardImageChunk { data, .. }
    | WireMessage::ClipboardFileChunk { data, .. } = message
    {
        if data.len() > MAX_CLIPBOARD_TEXT_BYTES {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                "clipboard chunk exceeds maximum size",
            ));
        }
    }
    if let WireMessage::ClipboardFilesStart {
        total_bytes, files, ..
    } = message
    {
        if *total_bytes > MAX_CLIPBOARD_UPDATE_BYTES
            || *files == 0
            || *files as usize > MAX_CLIPBOARD_FILES
        {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                "clipboard files header is empty or exceeds maximum size",
            ));
        }
    }
    if let WireMessage::ClipboardFileStart {
        name,
        relative_path,
        is_directory,
        total_bytes,
        chunks,
        ..
    } = message
    {
        if name.trim().is_empty()
            || name.len() > 255
            || name.contains('/')
            || name.contains('\\')
            || name.contains('\0')
        {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                "clipboard file header is invalid",
            ));
        }
        if let Some(path) = relative_path.as_deref() {
            if !clipboard_relative_path_ok(path) {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::InvalidInput,
                    "clipboard file relative path is invalid",
                ));
            }
        }
        if *is_directory {
            if relative_path.is_none() || *total_bytes != 0 || *chunks != 0 {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::InvalidInput,
                    "clipboard directory header is invalid",
                ));
            }
        } else {
            if *total_bytes > MAX_CLIPBOARD_UPDATE_BYTES || *chunks == 0 {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::InvalidInput,
                    "clipboard file header is invalid",
                ));
            }
            let min_chunks = total_bytes.div_ceil(MAX_CLIPBOARD_TEXT_BYTES as u64);
            if u64::from(*chunks) < min_chunks {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::InvalidInput,
                    "clipboard file header undercounts its chunks",
                ));
            }
        }
    }
    if let WireMessage::ClipboardStart {
        total_bytes,
        chunks,
        ..
    } = message
    {
        if *total_bytes > MAX_CLIPBOARD_UPDATE_BYTES || *chunks == 0 {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                "clipboard transfer header is empty or exceeds maximum size",
            ));
        }
        // Chunks are capped above, so the count must cover the total:
        // a header promising 1GB in two chunks is a lie either way.
        let min_chunks = total_bytes.div_ceil(MAX_CLIPBOARD_TEXT_BYTES as u64);
        if u64::from(*chunks) < min_chunks {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                "clipboard transfer header undercounts its chunks",
            ));
        }
    }
    if let WireMessage::ClipboardImageStart {
        total_bytes,
        chunks,
        width,
        height,
        ..
    } = message
    {
        if *total_bytes > MAX_CLIPBOARD_UPDATE_BYTES || *chunks == 0 {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                "clipboard image transfer header is empty or exceeds maximum size",
            ));
        }
        validate_image_dims(*width, *height)?;
        let min_chunks = total_bytes.div_ceil(MAX_CLIPBOARD_TEXT_BYTES as u64);
        if u64::from(*chunks) < min_chunks {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                "clipboard image transfer header undercounts its chunks",
            ));
        }
    }
    Ok(())
}

/// Pasted-image dimensions must be positive and sane: they size the
/// receiver's decode buffer, so a hostile peer must not promise
/// gigapixel geometry. 16384px per side caps the worst case well under
/// the byte ceilings enforced elsewhere.
fn validate_image_dims(width: u32, height: u32) -> std::io::Result<()> {
    if width == 0 || height == 0 || width > 16384 || height > 16384 {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "clipboard image dimensions are empty or exceed maximum size",
        ));
    }
    Ok(())
}

fn validate_node_name(name: &str) -> std::io::Result<()> {
    if name.trim().is_empty()
        || name.len() > MAX_NODE_NAME_BYTES
        || name.chars().any(char::is_control)
    {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "node name is empty, too long, or contains control characters",
        ));
    }
    Ok(())
}

fn validate_fingerprint(fingerprint: &str) -> std::io::Result<()> {
    if fingerprint.len() != 64 || !fingerprint.bytes().all(|byte| byte.is_ascii_hexdigit()) {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "fingerprint must contain 64 hexadecimal characters",
        ));
    }
    Ok(())
}

pub async fn read_frame<R>(reader: &mut R) -> std::io::Result<Option<WireMessage>>
where
    R: AsyncRead + Unpin,
{
    let mut header = [0u8; 4];
    match reader.read_exact(&mut header).await {
        Ok(_) => {}
        Err(e) if e.kind() == std::io::ErrorKind::UnexpectedEof => return Ok(None),
        Err(e) => return Err(e),
    }
    let size = u32::from_be_bytes(header) as usize;
    if size == 0 || size > MAX_FRAME_SIZE {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            format!("invalid wire frame size: {size}"),
        ));
    }
    let mut payload = vec![0u8; size];
    reader.read_exact(&mut payload).await?;
    let message = serde_json::from_slice::<WireMessage>(&payload)
        .map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidData, e))?;
    validate_message(&message)
        .map_err(|error| std::io::Error::new(std::io::ErrorKind::InvalidData, error.to_string()))?;
    Ok(Some(message))
}

#[cfg(test)]
mod tests {
    use super::*;
    use kvm_core::{InputEvent, InputState, KeyEvent, MouseButton};

    #[tokio::test]
    async fn frames_are_length_delimited() {
        let (mut left, mut right) = tokio::io::duplex(1024);
        let expected = WireMessage::Input(InputPacket {
            sequence: 7,
            event: InputEvent::Key(KeyEvent {
                usage: 0x04,
                pressed: true,
                repeat: false,
            }),
        });
        let sender = tokio::spawn(async move {
            write_frame(&mut left, &expected).await.unwrap();
        });
        let actual = read_frame(&mut right).await.unwrap().unwrap();
        sender.await.unwrap();
        assert!(matches!(actual, WireMessage::Input(packet) if packet.sequence == 7));
    }

    /// Fake writer that accepts up to `accept_limit` bytes total, then
    /// pends forever (a flow-controlled stream). Records what it took so
    /// tests can prove exactly how many bytes reached the stream.
    struct PendAfterWriter {
        accepted: Vec<u8>,
        accept_limit: usize,
    }

    impl tokio::io::AsyncWrite for PendAfterWriter {
        fn poll_write(
            mut self: std::pin::Pin<&mut Self>,
            _cx: &mut std::task::Context<'_>,
            buf: &[u8],
        ) -> std::task::Poll<std::io::Result<usize>> {
            if self.accepted.len() < self.accept_limit {
                let take = buf.len().min(self.accept_limit - self.accepted.len());
                self.accepted.extend_from_slice(&buf[..take]);
                std::task::Poll::Ready(Ok(take))
            } else {
                std::task::Poll::Pending
            }
        }

        fn poll_flush(
            self: std::pin::Pin<&mut Self>,
            _cx: &mut std::task::Context<'_>,
        ) -> std::task::Poll<std::io::Result<()>> {
            std::task::Poll::Ready(Ok(()))
        }

        fn poll_shutdown(
            self: std::pin::Pin<&mut Self>,
            _cx: &mut std::task::Context<'_>,
        ) -> std::task::Poll<std::io::Result<()>> {
            std::task::Poll::Ready(Ok(()))
        }
    }

    /// Fake writer that pends the first `pend_polls` write polls, then
    /// accepts everything (a briefly stalled stream that recovers).
    struct PendTimesWriter {
        accepted: Vec<u8>,
        pend_polls: usize,
    }

    impl tokio::io::AsyncWrite for PendTimesWriter {
        fn poll_write(
            mut self: std::pin::Pin<&mut Self>,
            _cx: &mut std::task::Context<'_>,
            buf: &[u8],
        ) -> std::task::Poll<std::io::Result<usize>> {
            if self.pend_polls > 0 {
                self.pend_polls -= 1;
                std::task::Poll::Pending
            } else {
                self.accepted.extend_from_slice(buf);
                std::task::Poll::Ready(Ok(buf.len()))
            }
        }

        fn poll_flush(
            self: std::pin::Pin<&mut Self>,
            _cx: &mut std::task::Context<'_>,
        ) -> std::task::Poll<std::io::Result<()>> {
            std::task::Poll::Ready(Ok(()))
        }

        fn poll_shutdown(
            self: std::pin::Pin<&mut Self>,
            _cx: &mut std::task::Context<'_>,
        ) -> std::task::Poll<std::io::Result<()>> {
            std::task::Poll::Ready(Ok(()))
        }
    }

    fn sample_input_packet() -> WireMessage {
        WireMessage::Input(InputPacket {
            sequence: 41,
            event: InputEvent::Key(KeyEvent {
                usage: 0x04,
                pressed: true,
                repeat: false,
            }),
        })
    }

    #[tokio::test]
    async fn bounded_write_reports_unsent_when_nothing_was_accepted() {
        // Deadline expires with zero bytes accepted: Ok(false) — the
        // caller may drop/retry and the stream stays aligned.
        let mut writer = PendAfterWriter {
            accepted: Vec::new(),
            accept_limit: 0,
        };
        let sent = write_frame_bounded(
            &mut writer,
            &sample_input_packet(),
            std::time::Duration::from_millis(60),
        )
        .await
        .unwrap();
        assert!(!sent);
        assert!(writer.accepted.is_empty());
    }

    #[tokio::test]
    async fn bounded_write_errors_on_partial_frame_instead_of_desyncing() {
        // Deadline expires after a partial accept: a plain timeout here
        // would silently desync the stream. The bounded writer must
        // surface an error so the caller abandons the stream.
        let mut writer = PendAfterWriter {
            accepted: Vec::new(),
            accept_limit: 3,
        };
        let result = write_frame_bounded(
            &mut writer,
            &sample_input_packet(),
            std::time::Duration::from_millis(80),
        )
        .await;
        let error = result.expect_err("partial frame must error, not silently drop");
        assert_eq!(error.kind(), std::io::ErrorKind::InvalidData);
        assert_eq!(writer.accepted.len(), 3);
    }

    #[tokio::test]
    async fn bounded_write_retries_pending_slices_until_the_frame_lands() {
        // A briefly-stalled writer: pending slices accept nothing and
        // are retried; the frame that eventually lands is intact and
        // parses back to the original message.
        let message = sample_input_packet();
        let mut writer = PendTimesWriter {
            accepted: Vec::new(),
            pend_polls: 3,
        };
        let sent = write_frame_bounded(&mut writer, &message, std::time::Duration::from_secs(2))
            .await
            .unwrap();
        assert!(sent);
        assert_eq!(writer.accepted, frame_bytes(&message).unwrap());
        let mut cursor = std::io::Cursor::new(writer.accepted);
        let decoded = read_frame(&mut cursor).await.unwrap().unwrap();
        assert!(matches!(decoded, WireMessage::Input(packet) if packet.sequence == 41));
    }

    #[tokio::test]
    async fn state_sync_is_reliable_and_preserves_held_controls() {
        let (mut left, mut right) = tokio::io::duplex(2048);
        let expected = WireMessage::StateSync(InputState {
            pressed_keys: vec![0xe0, 0x04],
            pressed_buttons: vec![MouseButton::Left],
        });
        let sender = tokio::spawn(async move {
            write_frame(&mut left, &expected).await.unwrap();
        });
        let actual = read_frame(&mut right).await.unwrap().unwrap();
        sender.await.unwrap();
        assert!(
            matches!(actual, WireMessage::StateSync(state) if state.pressed_keys == vec![0xe0, 0x04] && state.pressed_buttons == vec![MouseButton::Left])
        );
    }

    #[tokio::test]
    async fn handoff_frames_carry_the_target_device_name() {
        let (mut left, mut right) = tokio::io::duplex(2048);
        let expected = WireMessage::PointerHandoff {
            screen_id: 99, // meaningless number: the name decides
            target_name: "hs01-Lenovo-YOGA-730-15IKB".into(),
            x: 10,
            y: 20,
            screen_geometry: None,
        };
        let sender = tokio::spawn(async move {
            write_frame(&mut left, &expected).await.unwrap();
        });
        let actual = read_frame(&mut right).await.unwrap().unwrap();
        sender.await.unwrap();
        assert!(
            matches!(actual, WireMessage::PointerHandoff { target_name, x: 10, y: 20, .. } if target_name == "hs01-Lenovo-YOGA-730-15IKB")
        );
    }

    #[tokio::test]
    async fn legacy_handoff_frames_without_a_name_still_decode() {
        // Mixed-version grace: an older peer sends no target_name; the
        // field defaults to empty and the numeric fallback applies.
        let raw = r#"{"PointerHandoff":{"screen_id":1,"x":5,"y":6}}"#;
        let message: WireMessage = serde_json::from_str(raw).unwrap();
        assert!(
            matches!(message, WireMessage::PointerHandoff { screen_id: 1, ref target_name, .. } if target_name.is_empty())
        );
        let raw = r#"{"HandoffRequest":{"screen_id":2,"x":7,"y":8}}"#;
        let message: WireMessage = serde_json::from_str(raw).unwrap();
        assert!(
            matches!(message, WireMessage::HandoffRequest { screen_id: 2, ref target_name, .. } if target_name.is_empty())
        );
    }

    #[test]
    fn drag_bridge_variants_roundtrip_and_old_peers_default_off() {
        // Every Drag variant survives a JSON round-trip unchanged.
        let messages = [
            WireMessage::DragBegin {
                transfer_id: 42,
                formats: vec!["text/uri-list".into()],
            },
            WireMessage::DragPosition {
                transfer_id: 42,
                x: 640,
                y: -12,
            },
            WireMessage::DragFeedback {
                transfer_id: 42,
                accepted: true,
            },
            WireMessage::DragLeave { transfer_id: 42 },
            WireMessage::DragDrop { transfer_id: 42 },
            WireMessage::DragCancel { transfer_id: 42 },
            WireMessage::DragFileStart {
                transfer_id: 42,
                name: "a.txt".into(),
                total_bytes: 3,
                chunks: 1,
            },
            WireMessage::DragFileChunk {
                transfer_id: 42,
                name: "a.txt".into(),
                index: 0,
                data: "YWJj".into(),
            },
            WireMessage::DragFileEnd {
                transfer_id: 42,
                name: "a.txt".into(),
            },
            WireMessage::DragFilesEnd {
                transfer_id: 42,
                files: 1,
            },
        ];
        for message in &messages {
            let raw = serde_json::to_string(message).unwrap();
            let back: WireMessage = serde_json::from_str(&raw).unwrap();
            assert_eq!(
                serde_json::to_string(&back).unwrap(),
                raw,
                "round-trip mismatch for {message:?}"
            );
        }
        // Older peers omit drag_bridge entirely: it must decode false
        // in both Hello and Accepted (capability stays off).
        let hello: WireMessage = serde_json::from_str(
            r#"{"Hello":{"node_name":"x","mode":"Bidirectional","lock_screen_requested":false}}"#,
        )
        .unwrap();
        assert!(matches!(hello, WireMessage::Hello(ref h) if !h.drag_bridge));
        let accepted: WireMessage =
            serde_json::from_str(r#"{"Accepted":{"lock_screen_enabled":false}}"#).unwrap();
        assert!(matches!(accepted, WireMessage::Accepted { drag_bridge: false, .. }));
    }

    #[tokio::test]
    async fn rejects_oversized_clipboard_frames_before_writing() {
        let (mut left, _right) = tokio::io::duplex(1024);
        let message = WireMessage::ClipboardText {
            revision: 1,
            text: "x".repeat(MAX_CLIPBOARD_TEXT_BYTES + 1),
        };
        assert!(write_frame(&mut left, &message).await.is_err());
    }

    #[test]
    fn clipboard_chunk_protocol_rejects_lies() {
        // Oversized chunk.
        assert!(validate_message(&WireMessage::ClipboardChunk {
            revision: 1,
            index: 0,
            data: "x".repeat(MAX_CLIPBOARD_TEXT_BYTES + 1),
        })
        .is_err());
        // Empty or over-ceiling header.
        assert!(validate_message(&WireMessage::ClipboardStart {
            revision: 1,
            total_bytes: 0,
            chunks: 0,
        })
        .is_err());
        assert!(validate_message(&WireMessage::ClipboardStart {
            revision: 1,
            total_bytes: MAX_CLIPBOARD_UPDATE_BYTES + 1,
            chunks: u32::MAX,
        })
        .is_err());
        // Header undercounting its chunks (1MB needs 22 chunks of 48KB).
        assert!(validate_message(&WireMessage::ClipboardStart {
            revision: 1,
            total_bytes: 1024 * 1024,
            chunks: 2,
        })
        .is_err());
        // Honest header passes.
        assert!(validate_message(&WireMessage::ClipboardStart {
            revision: 1,
            total_bytes: 1024 * 1024,
            chunks: 22,
        })
        .is_ok());
    }

    #[test]
    fn clipboard_image_protocol_rejects_lies() {
        // Oversized single-shot image.
        assert!(validate_message(&WireMessage::ClipboardImage {
            revision: 1,
            width: 100,
            height: 100,
            png_base64: "x".repeat(MAX_CLIPBOARD_TEXT_BYTES + 1),
        })
        .is_err());
        // Degenerate or gigapixel dimensions.
        for (width, height) in [(0, 100), (100, 0), (16385, 10), (10, 16385)] {
            assert!(validate_message(&WireMessage::ClipboardImage {
                revision: 1,
                width,
                height,
                png_base64: "eA==".into(),
            })
            .is_err());
            assert!(validate_message(&WireMessage::ClipboardImageStart {
                revision: 1,
                total_bytes: 48 * 1024,
                chunks: 1,
                width,
                height,
            })
            .is_err());
        }
        // Oversized image chunk.
        assert!(validate_message(&WireMessage::ClipboardImageChunk {
            revision: 1,
            index: 0,
            data: "x".repeat(MAX_CLIPBOARD_TEXT_BYTES + 1),
        })
        .is_err());
        // Image header undercounting its chunks.
        assert!(validate_message(&WireMessage::ClipboardImageStart {
            revision: 1,
            total_bytes: 1024 * 1024,
            chunks: 2,
            width: 800,
            height: 600,
        })
        .is_err());
        // Honest image frames pass (single-shot and streamed).
        assert!(validate_message(&WireMessage::ClipboardImage {
            revision: 1,
            width: 800,
            height: 600,
            png_base64: "eA==".into(),
        })
        .is_ok());
        assert!(validate_message(&WireMessage::ClipboardImageStart {
            revision: 1,
            total_bytes: 1024 * 1024,
            chunks: 22,
            width: 800,
            height: 600,
        })
        .is_ok());
        assert!(validate_message(&WireMessage::ClipboardImageChunk {
            revision: 1,
            index: 3,
            data: "eA==".into(),
        })
        .is_ok());
        assert!(validate_message(&WireMessage::ClipboardImageEnd { revision: 1 }).is_ok());
    }

    #[tokio::test]
    async fn clipboard_frames_preserve_revision_and_unicode_text() {
        let (mut left, mut right) = tokio::io::duplex(1024);
        let expected = WireMessage::ClipboardText {
            revision: 42,
            text: "TheKVM — साझा clipboard".into(),
        };
        let sender = tokio::spawn(async move {
            write_frame(&mut left, &expected).await.unwrap();
        });
        let actual = read_frame(&mut right).await.unwrap().unwrap();
        sender.await.unwrap();
        assert!(matches!(
            actual,
            WireMessage::ClipboardText { revision: 42, text } if text == "TheKVM — साझा clipboard"
        ));
    }

    #[test]
    fn clipboard_files_transfer_rejects_lies() {
        // Path traversal in a file name must never validate (CB-08).
        assert!(validate_message(&WireMessage::ClipboardFileStart {
            revision: 1,
            name: "../evil.txt".into(),
            total_bytes: 10,
            chunks: 1,
            relative_path: None,
            is_directory: false,
        })
        .is_err());
        // Over-cap header lies about chunk coverage (mirrors text rule).
        assert!(validate_message(&WireMessage::ClipboardFileStart {
            revision: 1,
            name: "note.txt".into(),
            total_bytes: MAX_CLIPBOARD_UPDATE_BYTES + 1,
            chunks: 1,
            relative_path: None,
            is_directory: false,
        })
        .is_err());
        // Aggregate header over the absolute ceiling.
        assert!(validate_message(&WireMessage::ClipboardFilesStart {
            revision: 1,
            total_bytes: MAX_CLIPBOARD_UPDATE_BYTES + 1,
            files: 1,
        })
        .is_err());
        // Valid minimal transfer validates (empty file is refused: every
        // file carries at least one byte; zero-byte files never transfer).
        assert!(validate_message(&WireMessage::ClipboardFilesStart {
            revision: 1,
            total_bytes: 4,
            files: 1,
        })
        .is_ok());
        assert!(validate_message(&WireMessage::ClipboardFileStart {
            revision: 1,
            name: "note.txt".into(),
            total_bytes: 4,
            chunks: 1,
            relative_path: None,
            is_directory: false,
        })
        .is_ok());
        assert!(validate_message(&WireMessage::ClipboardFileChunk {
            revision: 1,
            index: 0,
            data: "YWJj".into(),
        })
        .is_ok());
        assert!(validate_message(&WireMessage::ClipboardFileEnd { revision: 1 }).is_ok());
        assert!(validate_message(&WireMessage::ClipboardFilesEnd {
            revision: 1,
            files: 1,
        })
        .is_ok());
    }

    #[test]
    fn clipboard_tree_fields_validate_and_reject_traversal() {
        assert!(validate_message(&WireMessage::ClipboardFileStart {
            revision: 1,
            name: "note.txt".into(),
            total_bytes: 4,
            chunks: 1,
            relative_path: Some("folder/sub/note.txt".into()),
            is_directory: false,
        })
        .is_ok());
        assert!(validate_message(&WireMessage::ClipboardFileStart {
            revision: 1,
            name: "empty".into(),
            total_bytes: 0,
            chunks: 0,
            relative_path: Some("folder/empty".into()),
            is_directory: true,
        })
        .is_ok());
        for bad in ["../evil", "a/../b", "/abs", "a//b", "a/", "a\\b", "a\0b"] {
            assert!(validate_message(&WireMessage::ClipboardFileStart {
                revision: 1,
                name: "x".into(),
                total_bytes: 1,
                chunks: 1,
                relative_path: Some(bad.into()),
                is_directory: false,
            })
            .is_err(), "path {bad:?} must be rejected");
        }
        assert!(validate_message(&WireMessage::ClipboardFileStart {
            revision: 1,
            name: "dir".into(),
            total_bytes: 1,
            chunks: 1,
            relative_path: Some("dir".into()),
            is_directory: true,
        })
        .is_err());
        assert!(validate_message(&WireMessage::ClipboardFilesStart {
            revision: 1,
            total_bytes: 1,
            files: (MAX_CLIPBOARD_FILES + 1) as u32,
        })
        .is_err());
    }

    #[test]
    fn clipboard_capability_defaults_for_older_hello_and_acceptance_frames() {
        let hello: WireMessage = serde_json::from_str(
            r#"{"Hello":{"node_name":"legacy","mode":"Bidirectional","lock_screen_requested":false}}"#,
        )
        .unwrap();
        assert!(matches!(
            hello,
            WireMessage::Hello(Hello {
                clipboard_enabled: false,
                ..
            })
        ));

        let accepted: WireMessage =
            serde_json::from_str(r#"{"Accepted":{"lock_screen_enabled":false}}"#).unwrap();
        assert!(matches!(
            accepted,
            WireMessage::Accepted {
                clipboard_enabled: false,
                ..
            }
        ));
    }

    #[test]
    fn fine_speed_wire_fields_validate_and_default_for_legacy_peers() {
        // Old frames without fine fields still decode; fine is None.
        let hello: WireMessage = serde_json::from_str(
            r#"{"Hello":{"node_name":"legacy","mode":"Bidirectional","lock_screen_requested":false,"clipboard_enabled":false,"pointer_speed":5,"scroll_speed":5}}"#,
        )
        .unwrap();
        assert!(matches!(
            hello,
            WireMessage::Hello(Hello {
                pointer_speed_fine: None,
                scroll_speed_fine: None,
                sender_scales_speeds: false,
                ..
            })
        ));
        let accepted: WireMessage = serde_json::from_str(
            r#"{"Accepted":{"lock_screen_enabled":false,"pointer_speed":5,"scroll_speed":5}}"#,
        )
        .unwrap();
        assert!(matches!(
            accepted,
            WireMessage::Accepted {
                pointer_speed_fine: None,
                scroll_speed_fine: None,
                receiver_skips_speed_scale: false,
                ..
            }
        ));
        // Fine bounds: 0.20x..=4.00x accepted, outside rejected.
        let settings = WireMessage::PointerSettings {
            pointer: 5,
            scroll: 5,
            revision: 7,
            pointer_fine: Some(20),
            scroll_fine: Some(400),
        };
        assert!(validate_message(&settings).is_ok());
        let too_slow = WireMessage::PointerSettings {
            pointer: 5,
            scroll: 5,
            revision: 7,
            pointer_fine: Some(19),
            scroll_fine: None,
        };
        assert!(validate_message(&too_slow).is_err());
        let too_fast = WireMessage::PointerSettings {
            pointer: 5,
            scroll: 5,
            revision: 7,
            pointer_fine: None,
            scroll_fine: Some(401),
        };
        assert!(validate_message(&too_fast).is_err());
    }

    #[test]
    fn geometry_capability_defaults_for_older_session_frames() {
        let hello: WireMessage = serde_json::from_str(
            r#"{"Hello":{"node_name":"legacy","mode":"Bidirectional","lock_screen_requested":false,"clipboard_enabled":false}}"#,
        )
        .unwrap();
        assert!(matches!(
            hello,
            WireMessage::Hello(Hello {
                screen_geometry: None,
                ..
            })
        ));

        let accepted: WireMessage =
            serde_json::from_str(r#"{"Accepted":{"lock_screen_enabled":false}}"#).unwrap();
        assert!(matches!(
            accepted,
            WireMessage::Accepted {
                screen_geometry: None,
                ..
            }
        ));
    }

    #[test]
    fn smooth_scroll_capability_defaults_for_older_session_frames() {
        let hello: WireMessage = serde_json::from_str(
            r#"{"Hello":{"node_name":"legacy","mode":"Bidirectional","lock_screen_requested":false,"clipboard_enabled":false}}"#,
        )
        .unwrap();
        assert!(matches!(
            hello,
            WireMessage::Hello(Hello {
                smooth_scroll: false,
                pinch_zoom: false,
                motion_lane: false,
                udp_motion: false,
                ..
            })
        ));

        let accepted: WireMessage =
            serde_json::from_str(r#"{"Accepted":{"lock_screen_enabled":false}}"#).unwrap();
        assert!(matches!(
            accepted,
            WireMessage::Accepted {
                smooth_scroll: false,
                pinch_zoom: false,
                motion_lane: false,
                udp_motion: false,
                ..
            }
        ));
    }

    #[test]
    fn link_epoch_defaults_for_older_hello_frames() {
        let hello: WireMessage = serde_json::from_str(
            r#"{"Hello":{"node_name":"legacy","mode":"Bidirectional","lock_screen_requested":false,"clipboard_enabled":false,"smooth_scroll":true}}"#,
        )
        .unwrap();
        assert!(matches!(
            hello,
            WireMessage::Hello(Hello {
                smooth_scroll: true,
                link_id: None,
                ..
            })
        ));
        let linked: WireMessage = serde_json::from_str(
            r#"{"Hello":{"node_name":"n","mode":"Bidirectional","lock_screen_requested":false,"link_id":12345}}"#,
        )
        .unwrap();
        assert!(matches!(
            linked,
            WireMessage::Hello(Hello {
                link_id: Some(12345),
                ..
            })
        ));
    }

    #[test]
    fn invalid_geometry_is_rejected_before_transport() {
        assert!(validate_message(&WireMessage::Hello(Hello {
            node_name: "node".into(),
            mode: Mode::Bidirectional,
            client_kind: ClientKind::Desktop,
            lock_screen_requested: false,
            clipboard_enabled: false,
            clipboard_tree: false,
            screen_geometry: Some(ScreenGeometry {
                screen_id: 1,
                width: 0,
                height: 1080,
            }),
            smooth_scroll: false,
            pinch_zoom: false,
            motion_lane: false,
            link_id: None,
            udp_motion: false,
            overshoot_entry: false,
            drag_bridge: false,
            pointer_speed: None,
            scroll_speed: None,
            speeds_revision: 0,
            pointer_speed_fine: None,
            scroll_speed_fine: None,
            sender_scales_speeds: false,
        }))
        .is_err());
    }

    #[test]
    fn rejects_untrusted_protocol_identity_strings() {
        assert!(validate_message(&WireMessage::Hello(Hello {
            node_name: "bad\nname".into(),
            mode: Mode::Bidirectional,
            client_kind: ClientKind::Desktop,
            lock_screen_requested: false,
            clipboard_enabled: false,
            clipboard_tree: false,
            screen_geometry: None,
            smooth_scroll: false,
            pinch_zoom: false,
            motion_lane: false,
            link_id: None,
            udp_motion: false,
            overshoot_entry: false,
            drag_bridge: false,
            pointer_speed: None,
            scroll_speed: None,
            speeds_revision: 0,
            pointer_speed_fine: None,
            scroll_speed_fine: None,
            sender_scales_speeds: false,
        }))
        .is_err());
        assert!(validate_message(&WireMessage::PairRequest {
            node_name: "node".into(),
            fingerprint_hex: "not-a-fingerprint".into(),
            client_kind: ClientKind::Desktop,
            pairing_code: None,
        })
        .is_err());
        assert!(validate_message(&WireMessage::Reject {
            reason: "bad\rmessage".into(),
        })
        .is_err());
        assert!(validate_message(&WireMessage::PairConfirm {
            server_fingerprint_hex: "ab".repeat(32),
        })
        .is_ok());
    }

    #[test]
    fn link_ended_frame_round_trips_and_validates() {
        // The bilateral-Disconnect frame carries only the epoch (identity
        // comes from the pinned association); it must survive a serde
        // round trip and pass validation with or without the epoch.
        for message in [
            WireMessage::LinkEnded {
                link_id: Some(12345),
            },
            WireMessage::LinkEnded { link_id: None },
        ] {
            assert!(validate_message(&message).is_ok());
            let encoded = serde_json::to_vec(&message).unwrap();
            let decoded: WireMessage = serde_json::from_slice(&encoded).unwrap();
            assert_eq!(
                serde_json::to_vec(&decoded).unwrap(),
                serde_json::to_vec(&message).unwrap()
            );
        }
    }

    #[test]
    fn pair_challenge_verification_code_round_trips_and_validates() {
        let challenge = WireMessage::PairChallenge {
            node_name: "receiver".into(),
            fingerprint_hex: "cd".repeat(32),
            verification_code: Some("123456".into()),
            pre_approved: true,
        };
        assert!(validate_message(&challenge).is_ok());
        let encoded = serde_json::to_vec(&challenge).unwrap();
        let decoded: WireMessage = serde_json::from_slice(&encoded).unwrap();
        assert!(matches!(
            &decoded,
            WireMessage::PairChallenge { verification_code: Some(code), pre_approved: true, .. } if code == "123456"
        ));

        assert!(validate_message(&WireMessage::PairChallenge {
            node_name: "receiver".into(),
            fingerprint_hex: "cd".repeat(32),
            verification_code: Some("12a456".into()),
            pre_approved: false,
        })
        .is_err());
        assert!(validate_message(&WireMessage::PairChallenge {
            node_name: "receiver".into(),
            fingerprint_hex: "cd".repeat(32),
            verification_code: Some("12345".into()),
            pre_approved: false,
        })
        .is_err());

        // Legacy peers without the field keep working.
        let legacy: WireMessage = serde_json::from_str(
            r#"{"PairChallenge":{"node_name":"old","fingerprint_hex":"0000000000000000000000000000000000000000000000000000000000000000"}}"#,
        )
        .unwrap();
        assert!(matches!(
            legacy,
            WireMessage::PairChallenge {
                verification_code: None,
                pre_approved: false,
                ..
            }
        ));
    }

    #[test]
    fn pointer_datagrams_are_bounded_and_round_trip() {
        let expected = DatagramInput {
            sequence: 9,
            event: InputEvent::MouseMove { dx: 12, dy: -4 },
        };
        let encoded = encode_input_datagram(expected).unwrap();
        assert_eq!(encoded.len(), DATAGRAM_MOUSE_MOVE_SIZE);
        assert_eq!(decode_input_datagram(&encoded).unwrap().sequence, 9);
        assert_eq!(
            decode_input_datagram(&encoded).unwrap().event,
            expected.event
        );
        let wheel = DatagramInput {
            sequence: 10,
            event: InputEvent::Wheel(WheelDelta { x: -2, y: 3 }),
        };
        let wheel_encoded = encode_input_datagram(wheel).unwrap();
        assert_eq!(wheel_encoded.len(), DATAGRAM_WHEEL_SIZE);
        assert_eq!(
            decode_input_datagram(&wheel_encoded).unwrap().event,
            wheel.event
        );
        // Touchpad smooth scroll keeps its sub-detent 120ths on the wire.
        let smooth = DatagramInput {
            sequence: 12,
            event: InputEvent::SmoothWheel { x: 18, y: -45 },
        };
        let smooth_encoded = encode_input_datagram(smooth).unwrap();
        assert_eq!(smooth_encoded.len(), DATAGRAM_SMOOTH_WHEEL_SIZE);
        assert_eq!(
            decode_input_datagram(&smooth_encoded).unwrap().event,
            smooth.event
        );
        // Key/button transitions stay off the lossy datagram path.
        assert!(encode_input_datagram(DatagramInput {
            sequence: 11,
            event: InputEvent::Key(KeyEvent {
                usage: 0x04,
                pressed: true,
                repeat: false,
            }),
        })
        .is_err());
        assert!(decode_input_datagram(&[DATAGRAM_MOUSE_MOVE, 0]).is_err());
        assert!(decode_input_datagram(&[99; DATAGRAM_MOUSE_MOVE_SIZE]).is_err());
    }
}
