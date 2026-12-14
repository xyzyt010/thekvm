//! Daemon main loop, pairing flow, and test client.

use anyhow::{bail, Context, Result};
use kvm_core::{
    ClampReason, Config, EdgeRouter, HidUsage, InputEvent, InputPacket, InputState, Layout, Mode,
    MouseButton, RoutedEvent, Screen, ScreenId, WheelDelta,
};
use kvm_platform::inject::Injector;
use kvm_protocol::pairing::{Identity, PeerBook};
use kvm_protocol::transport;
use kvm_protocol::wire::{
    decode_input_datagram, read_frame, write_frame, write_frame_bounded, DatagramInput, Hello,
    MeshConfig, MeshScreen, ScreenGeometry, WireMessage,
};
use kvm_protocol::DEFAULT_PORT;
use std::collections::BTreeSet;
use std::collections::HashMap;
use std::io::Write;
use std::net::SocketAddr;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

#[cfg(target_os = "windows")]
use crate::windows_helper::{ServiceCaptureProxy, ServiceInputProxy};

static SHUTDOWN: std::sync::OnceLock<tokio::sync::Notify> = std::sync::OnceLock::new();

pub(crate) fn shutdown_notifier() -> &'static tokio::sync::Notify {
    SHUTDOWN.get_or_init(tokio::sync::Notify::new)
}

/// One live INBOUND input session: a verified peer drives this machine right
/// now. The station-side desktop UI watches this registry (via Status) to
/// arm its own half of a link it never dialed — MWB arming — and to hang
/// the link up again. Keyed by peer fingerprint; the id guards removal so a
/// dying task can never unregister its own successor's fresh session.
#[derive(Debug, Clone)]
pub(crate) struct InboundLink {
    pub id: u64,
    pub fingerprint_hex: String,
    pub node_name: String,
    pub address: String,
    /// Administrative epoch from the dialer's Hello (None for older peers).
    pub link_id: Option<u64>,
    /// Peer device kind from its Hello: Android peers are display-only
    /// inbound sessions (never dialed back, never arranged).
    pub kind: kvm_core::ClientKind,
    /// Input events (motion/keys/buttons/wheel, stream plus datagram)
    /// received from this peer on this session, bumped by the serve
    /// loop. Shared (not a plain u64) so the drive loop's yield probe
    /// can read live activity through list_inbound_links: with a
    /// two-way edge the dial-back session stays open persistently, so
    /// mere session EXISTENCE is true 100% of connected time and must
    /// never count as "the peer is driving us" — only ADVANCING input
    /// proves an active inbound drive (0.9.32 yielded every crossing
    /// instantly on existence alone).
    pub input_events: std::sync::Arc<std::sync::atomic::AtomicU64>,
    /// Set when this peer takes the cursor (PointerHandoff) on this
    /// session: the peer IS driving us, not merely linked. Shared like
    /// input_events so the Status snapshot (and the outbound drive
    /// loop's idle-dual arbitration) can tell an idle DRIVE from an idle
    /// LINK — the distinction that breaks the both-suppressed freeze.
    ///
    /// STICKY until the session ends, so it is a *claim*, not a
    /// heartbeat: read it together with `last_input` (see
    /// inbound_link_activity).
    pub driving: std::sync::Arc<std::sync::atomic::AtomicBool>,
    /// Monotonic stamp (see `now_millis`) of the newest peer input or
    /// cursor takeover on this session. `NO_INPUT_YET` = nothing seen
    /// yet. This is the heartbeat that makes `driving` decidable: a peer
    /// that took the cursor minutes ago and whose user walked away must
    /// not read as "driving us right now", or every later crossing is
    /// yanked home.
    pub last_input: std::sync::Arc<std::sync::atomic::AtomicU64>,
}

type LinkRegistry =
    Arc<std::sync::Mutex<HashMap<String, (InboundLink, tokio::sync::watch::Sender<bool>)>>>;

static INBOUND_LINKS: std::sync::OnceLock<LinkRegistry> = std::sync::OnceLock::new();
static LINK_IDS: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);

/// True while the Windows service controller's capture stream is live
/// (it owns the SYSTEM capture helpers then). The lock-screen inbound
/// native-reclaim arm consults this to stand down instead of spawning a
/// second, duplicate capture proxy: one capture owner at a time.
#[cfg(target_os = "windows")]
static SERVICE_CONTROLLER_ACTIVE: std::sync::atomic::AtomicBool =
    std::sync::atomic::AtomicBool::new(false);

#[cfg(target_os = "windows")]
fn service_controller_active() -> bool {
    SERVICE_CONTROLLER_ACTIVE.load(std::sync::atomic::Ordering::Relaxed)
}

/// Passive native-capture proxy type for the lock-screen reclaim arm:
/// the SYSTEM capture bridge on Windows; nothing elsewhere (the reclaim
/// arm's future parks forever there, exactly like an absent proxy).
#[cfg(target_os = "windows")]
type NativeCaptureProxy = crate::windows_helper::ServiceCaptureProxy;
#[cfg(not(target_os = "windows"))]
type NativeCaptureProxy = ();
#[cfg(target_os = "windows")]
#[allow(dead_code)]
type NativeCaptureEvent = crate::windows_helper::ServiceCaptureEvent;
#[cfg(not(target_os = "windows"))]
#[allow(dead_code)]
type NativeCaptureEvent = ();

/// Bumped whenever a running daemon publishes a new configuration through
/// the local control plane. Input episodes compare this cheap atomic on
/// their hot path and only touch the shared config lock when it moved, so
/// edge discipline and screen placement changes apply to a LIVE session
/// with no relink. Identity fields (name, role, transport) stay frozen per
/// link: the peer verified this session under them.
pub(crate) static CONFIG_REVISION: std::sync::atomic::AtomicU64 =
    std::sync::atomic::AtomicU64::new(0);

pub(crate) fn bump_config_revision() {
    CONFIG_REVISION.fetch_add(1, std::sync::atomic::Ordering::Release);
}

/// UDP fast-path motion keys: derived from the authenticated QUIC verify
/// (both fingerprints + link epoch) when a Hello negotiates `udp_motion`.
/// The UDP listener decrypts motion with these; each entry also carries the
/// peer identity and lock-screen privilege for injector selection.
/// Bounded (64): a fresh Connect mints a fresh epoch, so old keys are
/// worthless and evicted FIFO.
struct UdpMotionKey {
    key: [u8; 32],
    fingerprint_hex: String,
    #[allow(dead_code)]
    lock_screen_enabled: bool,
    last_seen: std::time::Instant,
}

static UDP_MOTION_KEYS: std::sync::OnceLock<std::sync::Mutex<Vec<UdpMotionKey>>> =
    std::sync::OnceLock::new();

fn udp_motion_keys() -> &'static std::sync::Mutex<Vec<UdpMotionKey>> {
    UDP_MOTION_KEYS.get_or_init(|| std::sync::Mutex::new(Vec::new()))
}

/// Register a UDP motion key after a QUIC Hello accepts `udp_motion`.
/// Returns the derived key for the dialer-side sender.
pub(crate) fn register_udp_motion_key(
    local_fingerprint_hex: &str,
    peer_fingerprint_hex: &str,
    link_id: u64,
    lock_screen_enabled: bool,
) -> [u8; 32] {
    let key =
        kvm_protocol::udp::derive_udp_key(local_fingerprint_hex, peer_fingerprint_hex, link_id);
    if let Ok(mut keys) = udp_motion_keys().lock() {
        keys.retain(|entry| entry.key != key && entry.last_seen.elapsed().as_secs() <= 15 * 60);
        if keys.len() >= 64 {
            keys.remove(0);
        }
        keys.push(UdpMotionKey {
            key,
            fingerprint_hex: peer_fingerprint_hex.to_owned(),
            lock_screen_enabled,
            last_seen: std::time::Instant::now(),
        });
    }
    key
}

/// Decrypt one UDP motion datagram against the active key ring in-place,
/// refreshing `last_seen` on the matching key so long sessions (>15 min)
/// never expire their motion key, and avoiding per-packet Vec/String
/// allocations.
fn decode_udp_motion_from_keyring(datagram: &[u8]) -> Option<([u8; 32], String, UdpMotionFrame)> {
    let mut keys = udp_motion_keys().lock().ok()?;
    if keys.is_empty() {
        return None;
    }
    // Check from newest/most-recently-used to oldest: the active session key
    // is normally at the back, so it matches on the very first attempt.
    for index in (0..keys.len()).rev() {
        let key = keys[index].key;
        if let Ok((_, seq, dx, dy)) =
            kvm_protocol::udp::decode_motion_packet(std::slice::from_ref(&key), datagram)
        {
            keys[index].last_seen = std::time::Instant::now();
            let fp = keys[index].fingerprint_hex.clone();
            return Some((
                key,
                fp,
                UdpMotionFrame {
                    sequence: seq,
                    dx,
                    dy,
                },
            ));
        }
    }
    None
}

/// One authenticated motion delta handed from the process-wide UDP
/// listener to the receiver episode that owns the drive. The listener
/// does not inject: motion must flow through the SAME episode injector,
/// remote-cursor tracker, hop accumulator, and single-driver permit as
/// the QUIC lanes, or the tracked cursor stays pinned at the entry warp
/// while the visible one glides — the first QUIC-fallback delta then
/// hands off mid-screen.
#[derive(Debug, Clone, Copy)]
struct UdpMotionFrame {
    sequence: u64,
    dx: i32,
    dy: i32,
}

type UdpMotionSink = tokio::sync::mpsc::Sender<UdpMotionFrame>;

static UDP_MOTION_SINKS: std::sync::OnceLock<std::sync::Mutex<HashMap<String, UdpMotionSink>>> =
    std::sync::OnceLock::new();

fn udp_motion_sinks() -> &'static std::sync::Mutex<HashMap<String, UdpMotionSink>> {
    UDP_MOTION_SINKS.get_or_init(|| std::sync::Mutex::new(HashMap::new()))
}

/// Register the receiving episode's motion sink for one peer. The UDP
/// listener forwards every authenticated, fresh delta for that
/// fingerprint into this channel (capacity bounds the backlog; motion is
/// loss-tolerant, so a full queue drops the delta rather than stalling
/// the input loop). The guard unregisters on drop, so a dead episode can
/// never keep swallowing its peer's motion.
/// Per-fingerprint sink generation, bumped on every new episode
/// registration. The UDP listener clears that peer's sequence state
/// when the generation changes: a restarted sender child reuses the
/// same derived key (fingerprints + epoch) but restarts its sequence
/// near zero, and without the reset every packet reads as stale
/// forever — a permanent motion black hole with decrypts succeeding.
/// Bump requires an authenticated episode, so replay protection for
/// the live episode is unchanged.
static UDP_SINK_GENERATIONS: std::sync::OnceLock<
    std::sync::Mutex<std::collections::HashMap<String, u64>>,
> = std::sync::OnceLock::new();

fn udp_sink_generations() -> &'static std::sync::Mutex<std::collections::HashMap<String, u64>> {
    UDP_SINK_GENERATIONS.get_or_init(|| std::sync::Mutex::new(std::collections::HashMap::new()))
}

fn udp_sink_generation(fingerprint_hex: &str) -> u64 {
    udp_sink_generations()
        .lock()
        .ok()
        .and_then(|gens| gens.get(fingerprint_hex).copied())
        .unwrap_or(0)
}

fn bump_udp_sink_generation(fingerprint_hex: &str) {
    if let Ok(mut gens) = udp_sink_generations().lock() {
        let entry = gens.entry(fingerprint_hex.to_owned()).or_insert(0);
        *entry = entry.saturating_add(1);
    }
}

fn register_udp_motion_sink(
    fingerprint_hex: &str,
) -> (
    UdpMotionSinkGuard,
    tokio::sync::mpsc::Receiver<UdpMotionFrame>,
) {
    let (sender, receiver) = tokio::sync::mpsc::channel(1024);
    if let Ok(mut sinks) = udp_motion_sinks().lock() {
        sinks.insert(fingerprint_hex.to_owned(), sender.clone());
    }
    bump_udp_sink_generation(fingerprint_hex);
    (
        UdpMotionSinkGuard {
            fingerprint_hex: fingerprint_hex.to_owned(),
            sender,
        },
        receiver,
    )
}

struct UdpMotionSinkGuard {
    fingerprint_hex: String,
    sender: UdpMotionSink,
}

impl Drop for UdpMotionSinkGuard {
    fn drop(&mut self) {
        if let Ok(mut sinks) = udp_motion_sinks().lock() {
            // Compare first: a successor episode may have replaced the
            // entry between our registration and drop.
            if sinks
                .get(&self.fingerprint_hex)
                .is_some_and(|sender| sender.same_channel(&self.sender))
            {
                sinks.remove(&self.fingerprint_hex);
            }
        }
    }
}

/// Route one fresh UDP delta to its episode. No sink (parked or absent
/// session) drops silently: an episode that is not driving must not move
/// the local cursor. Returns whether a live episode took it.
fn forward_udp_motion(fingerprint_hex: &str, frame: UdpMotionFrame) -> bool {
    if let Ok(sinks) = udp_motion_sinks().lock() {
        if let Some(sender) = sinks.get(fingerprint_hex) {
            return sender.try_send(frame).is_ok();
        }
    }
    false
}

/// Bounded motion trace after each handoff: the first forwarded deltas with
/// the virtual cursor before/after, so a phantom jump (or a return fired by
/// the crossing's own tail) is read from exact numbers instead of inferred
/// from the return line alone. Zero cost outside the window.
static MOTION_TRACE_BUDGET: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);

fn arm_motion_trace() {
    MOTION_TRACE_BUDGET.store(60, std::sync::atomic::Ordering::Relaxed);
}

fn motion_trace(dx: i32, dy: i32, before: (u32, u32), after: (u32, u32)) {
    use std::sync::atomic::Ordering;
    let left = MOTION_TRACE_BUDGET.load(Ordering::Relaxed);
    if left == 0 {
        return;
    }
    MOTION_TRACE_BUDGET.store(left - 1, Ordering::Relaxed);
    tracing::info!(
        dx,
        dy,
        before_x = before.0,
        before_y = before.1,
        after_x = after.0,
        after_y = after.1,
        left,
        "motion trace"
    );
}

/// First four key bytes for the journal: enough to compare the sender's and
/// receiver's derived session keys across machines without logging the key.
fn udp_key_prefix(key: &[u8; 32]) -> String {
    format!("{:02x}{:02x}{:02x}{:02x}", key[0], key[1], key[2], key[3])
}

/// Per-listener motion census. A dropped datagram used to be completely
/// silent, so "packets never arrived" and "packets arrived but were
/// rejected (key mismatch / no sink / stale sequence)" looked identical in
/// the field - a live drive had a motionless cursor while tcpdump proved
/// hundreds of packets on the wire. Reported at most every two seconds.
#[derive(Default)]
struct UdpMotionCensus {
    received: u64,
    decode_failed: u64,
    stale: u64,
    no_sink: u64,
    forwarded: u64,
    last_key_prefix: String,
    last_report: Option<std::time::Instant>,
}

impl UdpMotionCensus {
    fn report(&mut self) {
        let due = self
            .last_report
            .map(|at| at.elapsed() >= Duration::from_secs(2))
            .unwrap_or(true);
        if !due {
            return;
        }
        self.last_report = Some(std::time::Instant::now());
        tracing::info!(
            received = self.received,
            decode_failed = self.decode_failed,
            stale = self.stale,
            no_sink = self.no_sink,
            forwarded = self.forwarded,
            key = %self.last_key_prefix,
            "udp motion census"
        );
    }
}

/// Outbound UDP motion sender for ONE episode (one peer, one link
/// epoch). Stored inside `TopologySession` and armed at episode open —
/// never process-global: a global slot armed for peer C silently
/// black-holed peer B's motion (encrypted for C, sent to C) when B's
/// parked session resumed in a chain.
struct UdpMotionSender {
    socket: std::sync::Arc<tokio::net::UdpSocket>,
    peer_addr: std::net::SocketAddr,
    key: [u8; 32],
}

/// Resolve the peer's UDP motion address (same host, `udp_port`) and bind
/// an ephemeral outbound socket. Returns None when the address is
/// unresolvable or the socket cannot bind — the caller falls back to QUIC.
async fn setup_udp_sender(address: &str, key: [u8; 32]) -> Option<UdpMotionSender> {
    let base = normalize_addr(address).ok()?;
    let peer_addr = std::net::SocketAddr::new(base.ip(), kvm_protocol::udp::udp_port(base.port()));
    let socket = tokio::net::UdpSocket::bind("0.0.0.0:0").await.ok()?;
    tracing::info!(peer = %peer_addr, key = %udp_key_prefix(&key), "udp motion sender socket ready");
    Some(UdpMotionSender {
        socket: std::sync::Arc::new(socket),
        peer_addr,
        key,
    })
}

/// Send one coalesced motion delta over UDP on THIS session's sender.
/// Returns true when the packet left on the fast path; false means the
/// caller must use the episode stream instead (no sender, send error).
fn send_motion_udp(sender: Option<&UdpMotionSender>, seq: u64, dx: i32, dy: i32) -> bool {
    let packet = sender.map(|sender| {
        (
            sender.socket.clone(),
            sender.peer_addr,
            kvm_protocol::udp::encode_motion_packet(&sender.key, seq, dx, dy),
        )
    });
    let Some((socket, peer_addr, packet)) = packet else {
        return false;
    };
    // Fire-and-forget: motion is loss-tolerant by design (the next delta
    // supersedes a dropped one). try_send never blocks the drive task;
    // a full buffer drops this delta instead of stalling input.
    socket.try_send_to(&packet, peer_addr).is_ok()
}

/// Build this episode's UDP motion sender for the peer and link epoch.
/// Called at every episode open (fresh topology open, pre-warm) after
/// the Hello negotiates `udp_motion`; without it ALL motion silently
/// falls back to the QUIC stream — the lag. The sender is stored in the
/// session (never a process-global slot), so a parked session resumed
/// later still sends to its own peer with its own epoch key. Returns
/// None when the socket cannot be set up (motion stays on QUIC).
async fn arm_udp_motion_sender(
    local_fingerprint: &str,
    peer_fingerprint: &str,
    epoch: u64,
    remote: std::net::SocketAddr,
) -> Option<UdpMotionSender> {
    let key = kvm_protocol::udp::derive_udp_key(local_fingerprint, peer_fingerprint, epoch);
    let address = remote.to_string();
    match setup_udp_sender(&address, key).await {
        Some(sender) => {
            tracing::info!(%address, epoch, key = %udp_key_prefix(&key), "udp motion fast path armed");
            Some(sender)
        }
        None => {
            tracing::warn!(%address, "udp motion sender unavailable; motion stays on QUIC");
            None
        }
    }
}

pub(crate) fn inbound_link_registry() -> LinkRegistry {
    INBOUND_LINKS
        .get_or_init(|| Arc::new(std::sync::Mutex::new(HashMap::new())))
        .clone()
}

/// Record a verified inbound session; returns its registration id, a
/// drop-watch the serve loop selects on, the shared input-activity
/// counter the serve loop bumps for every received input event, and the
/// shared driving flag the serve loop sets on PointerHandoff. Replaces
/// any stale entry for the same peer (the old task is already gone —
/// only one input session holds the slot at a time).
pub(crate) fn register_inbound_link(
    fingerprint_hex: &str,
    node_name: &str,
    address: &str,
    kind: kvm_core::ClientKind,
    link_id: Option<u64>,
) -> (
    u64,
    tokio::sync::watch::Receiver<bool>,
    std::sync::Arc<std::sync::atomic::AtomicU64>,
    std::sync::Arc<std::sync::atomic::AtomicBool>,
    std::sync::Arc<std::sync::atomic::AtomicU64>,
) {
    let id = LINK_IDS.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let (drop_tx, drop_rx) = tokio::sync::watch::channel(false);
    let input_events = std::sync::Arc::new(std::sync::atomic::AtomicU64::new(0));
    let driving = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
    // Freshness stamp for the driving claim (see the field): starts at
    // "nothing seen yet" so a fresh dial-back reads idle until the peer
    // actually moves. NOT a plain 0: now_millis() returns 0 during the
    // process's first millisecond, which would make an immediately-active
    // peer look like a silent one (see NO_INPUT_YET).
    let last_input = std::sync::Arc::new(std::sync::atomic::AtomicU64::new(NO_INPUT_YET));
    // Stamp last-seen BEFORE inserting: even a replaced stale entry
    // counts as proof this peer linked (the dial-back trigger).
    note_inbound_seen(fingerprint_hex, node_name, address, kind, link_id);
    if let Ok(mut links) = inbound_link_registry().lock() {
        links.insert(
            fingerprint_hex.to_owned(),
            (
                InboundLink {
                    id,
                    fingerprint_hex: fingerprint_hex.to_owned(),
                    node_name: node_name.to_owned(),
                    address: address.to_owned(),
                    link_id,
                    kind,
                    input_events: input_events.clone(),
                    driving: driving.clone(),
                    last_input: last_input.clone(),
                },
                drop_tx,
            ),
        );
    }
    (id, drop_rx, input_events, driving, last_input)
}

/// Process-monotonic milliseconds since the first call. One base per
/// process keeps the inbound-activity stamps lock-free and comparable
/// inside a session; the Status snapshot converts them to an AGE before
/// they cross a process or machine boundary, so no clock ever has to
/// agree with anything.
fn now_millis() -> u64 {
    static BASE: std::sync::OnceLock<std::time::Instant> = std::sync::OnceLock::new();
    let base = BASE.get_or_init(std::time::Instant::now);
    base.elapsed().as_millis() as u64
}

/// Sentinel for "this session has seen no peer input yet" in
/// `InboundLink::last_input`.
///
/// A plain `0` cannot express that: `now_millis()` legitimately returns
/// `0` for the first millisecond of a process's life, so a peer whose
/// first event lands immediately would be indistinguishable from a peer
/// that never moved, and its freshness age would read as absent (the
/// arbiter then refuses to trust its `driving` flag). `u64::MAX` is
/// unreachable for a real millisecond count, so it is a safe sentinel.
const NO_INPUT_YET: u64 = u64::MAX;

/// Stamp "the peer just drove us" on one inbound session: the freshness
/// half of the driving claim (see InboundLink::last_input). Called for
/// every received input event and for every cursor takeover.
fn note_inbound_activity(
    counter: &std::sync::atomic::AtomicU64,
    stamp: &std::sync::atomic::AtomicU64,
) {
    counter.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    stamp.store(now_millis(), std::sync::atomic::Ordering::Relaxed);
}

/// Registry input freshness for the episode lease (see the lease arm):
/// true when this peer's shared stamp moved within the lease window —
/// via the episode stream, the motion lane, or UDP motion (which
/// bypasses the episode task entirely). Pure apart from the registry
/// read. Never true for an unseen peer.
fn registry_input_recent(fingerprint_hex: &str) -> bool {
    registry_input_recent_at(fingerprint_hex, now_millis())
}

/// Injectable clock behind [`registry_input_recent`]: pure over the
/// stamp for the boundary tests below.
fn registry_input_recent_at(fingerprint_hex: &str, now: u64) -> bool {
    const LEASE_MS: u64 = 45_000;
    inbound_link_registry()
        .lock()
        .ok()
        .and_then(|links| {
            links.get(fingerprint_hex).map(|(link, _)| {
                let stamp = link.last_input.load(std::sync::atomic::Ordering::Relaxed);
                stamp != NO_INPUT_YET && stamp <= now && now - stamp < LEASE_MS
            })
        })
        .unwrap_or(false)
}

/// Remove a registration, but only when the id still matches — a redialed
/// successor must survive its predecessor's cleanup.
pub(crate) fn remove_inbound_link(fingerprint_hex: &str, id: u64) {
    if let Ok(mut links) = inbound_link_registry().lock() {
        if links
            .get(fingerprint_hex)
            .is_some_and(|(link, _)| link.id == id)
        {
            links.remove(fingerprint_hex);
        }
    }
}

/// Ask the serve loop of one inbound session to end (station hang-up). The
/// dialer's side sees the closed connection and tears down with it, so one
/// Disconnect ends the whole link. Trust is untouched.
pub(crate) fn drop_inbound_link(fingerprint_hex: &str) -> bool {
    if let Ok(links) = inbound_link_registry().lock() {
        if let Some((_, drop_tx)) = links.get(fingerprint_hex) {
            return drop_tx.send(true).is_ok();
        }
    }
    false
}

pub(crate) fn list_inbound_links() -> Vec<kvm_protocol::control::ActiveSession> {
    if let Ok(links) = inbound_link_registry().lock() {
        let now = now_millis();
        // Sorted by fingerprint: consumers (UI dial-back) pick sessions
        // positionally, and HashMap iteration order flips as entries
        // insert/remove — with two inbound peers the "first" session
        // must be deterministic across polls, not re-rolled per call.
        let mut sessions: Vec<kvm_protocol::control::ActiveSession> = links
            .values()
            .map(|(link, _)| {
                let last_input = link.last_input.load(std::sync::atomic::Ordering::Relaxed);
                kvm_protocol::control::ActiveSession {
                    fingerprint_hex: link.fingerprint_hex.clone(),
                    node_name: link.node_name.clone(),
                    address: link.address.clone(),
                    link_id: link.link_id,
                    kind: link.kind,
                    input_events: link.input_events.load(std::sync::atomic::Ordering::Relaxed),
                    driving: link.driving.load(std::sync::atomic::Ordering::Relaxed),
                    // Age, not stamp: the consumer may live in another
                    // process (and on another machine) with its own base.
                    last_input_age_ms: (last_input != NO_INPUT_YET)
                        .then(|| now.saturating_sub(last_input)),
                }
            })
            .collect();
        sessions.sort_by(|a, b| a.fingerprint_hex.cmp(&b.fingerprint_hex));
        sessions
    } else {
        Vec::new()
    }
}

/// Panic-safe inbound registration: dropping the guard unregisters, so even
/// a panicking session task can never leave a ghost entry behind. A ghost
/// fools the station UI into dialling a dead link (and showing it) forever.
struct InboundLinkGuard {
    fingerprint_hex: String,
    id: u64,
}

impl Drop for InboundLinkGuard {
    fn drop(&mut self) {
        remove_inbound_link(&self.fingerprint_hex, self.id);
    }
}

/// Live verified associations keyed by peer fingerprint, kept apart from
/// the inbound-session registry: a Disconnect must reach the peer even
/// when the session task is already ending (and even when this machine
/// only holds the peer's dial-back half). Sending `LinkEnded` on this
/// connection reaches the peer's supervised child instantly; the cold
/// QUIC fallback was observed taking ~7 s.
static LIVE_PEER_CONNECTIONS: std::sync::OnceLock<
    std::sync::Mutex<HashMap<String, (quinn::Connection, usize)>>,
> = std::sync::OnceLock::new();

fn live_peer_connections() -> &'static std::sync::Mutex<HashMap<String, (quinn::Connection, usize)>>
{
    LIVE_PEER_CONNECTIONS.get_or_init(|| std::sync::Mutex::new(HashMap::new()))
}

fn remember_peer_connection(fingerprint_hex: &str, conn: &quinn::Connection) {
    let key = fingerprint_hex.to_ascii_lowercase();
    if let Ok(mut live) = live_peer_connections().lock() {
        if live.len() >= 16 && !live.contains_key(&key) {
            if let Some(oldest) = live.keys().next().cloned() {
                live.remove(&oldest);
            }
        }
        live.insert(key, (conn.clone(), conn.stable_id()));
    }
}

fn forget_peer_connection(fingerprint_hex: &str, stable_id: usize) {
    let key = fingerprint_hex.to_ascii_lowercase();
    if let Ok(mut live) = live_peer_connections().lock() {
        if live.get(&key).is_some_and(|(_, id)| *id == stable_id) {
            live.remove(&key);
        }
    }
}

fn live_peer_connection(fingerprint_hex: &str) -> Option<quinn::Connection> {
    live_peer_connections().lock().ok().and_then(|live| {
        live.get(&fingerprint_hex.to_ascii_lowercase())
            .map(|(conn, _)| conn.clone())
    })
}

/// Removes this association from the live map when its accept loop ends,
/// unless a re-association already replaced it (id checked).
struct LiveConnectionGuard {
    fingerprint_hex: String,
    stable_id: usize,
}

impl Drop for LiveConnectionGuard {
    fn drop(&mut self) {
        forget_peer_connection(&self.fingerprint_hex, self.stable_id);
    }
}

/// Link epochs the local user ended via Disconnect. A dial carrying a
/// banned epoch is rejected instead of served, so a stale redial can never
/// resurrect a dead link as a zombie. Bounded: past 32 the set resets (a
/// fresh Connect always mints a fresh epoch, so old bans are worthless).
static ENDED_LINKS: std::sync::OnceLock<std::sync::Mutex<std::collections::HashSet<u64>>> =
    std::sync::OnceLock::new();

fn ended_link_ids() -> &'static std::sync::Mutex<std::collections::HashSet<u64>> {
    ENDED_LINKS.get_or_init(|| std::sync::Mutex::new(std::collections::HashSet::new()))
}

pub(crate) fn end_link(link_id: u64) {
    if let Ok(mut ended) = ended_link_ids().lock() {
        if ended.len() >= 32 {
            ended.clear();
        }
        ended.insert(link_id);
    }
}

/// Link epochs the PEER ended via Disconnect (their `LinkEnded` reached
/// us). Same rejection effect as a local ban (redials stay dead), kept
/// apart so the UI can tell "the other side hung up" (end our side too)
/// from "we hung up" (wait for their fresh dial). Same 32 bound.
static PEER_ENDED_LINKS: std::sync::OnceLock<std::sync::Mutex<std::collections::HashSet<u64>>> =
    std::sync::OnceLock::new();

fn peer_ended_link_ids() -> &'static std::sync::Mutex<std::collections::HashSet<u64>> {
    PEER_ENDED_LINKS.get_or_init(|| std::sync::Mutex::new(std::collections::HashSet::new()))
}

pub(crate) fn peer_end_link(link_id: u64) {
    if let Ok(mut ended) = peer_ended_link_ids().lock() {
        if ended.len() >= 32 {
            ended.clear();
        }
        ended.insert(link_id);
    }
}

fn peer_link_ended(link_id: u64) -> bool {
    peer_ended_link_ids()
        .lock()
        .ok()
        .is_some_and(|ended| ended.contains(&link_id))
}

/// Recently peer-ended epochs, for the Status snapshot the UI poll loop
/// watches: our side ends itself when its link_id shows up here.
pub(crate) fn peer_ended_links() -> Vec<u64> {
    peer_ended_link_ids()
        .lock()
        .ok()
        .map(|ended| ended.iter().copied().collect())
        .unwrap_or_default()
}

pub(crate) fn link_ended(link_id: u64) -> bool {
    ended_link_ids()
        .lock()
        .ok()
        .is_some_and(|ended| ended.contains(&link_id))
        || peer_link_ended(link_id)
}

/// Last-seen verified inbound peer: stamped on every registration and
/// kept after the session ends, so a station UI that starts late (or
/// polls past the brief verify blip) still learns who linked and dials
/// its half back within a poll or two — instead of staying one-way
/// until the next drive episode. Keyed by peer fingerprint.
struct RecentInboundRecord {
    node_name: String,
    address: String,
    link_id: Option<u64>,
    kind: kvm_core::ClientKind,
    last_seen: std::time::Instant,
}

static LAST_INBOUND: std::sync::OnceLock<std::sync::Mutex<HashMap<String, RecentInboundRecord>>> =
    std::sync::OnceLock::new();

fn last_inbound_map() -> &'static std::sync::Mutex<HashMap<String, RecentInboundRecord>> {
    LAST_INBOUND.get_or_init(|| std::sync::Mutex::new(HashMap::new()))
}

/// Seconds a dead inbound stays dial-backable via Status: long enough
/// to cover UI restarts and slow polls, short enough that an ancient
/// link is never resurrected unprompted.
const RECENT_INBOUND_MAX_SECS: u64 = 15 * 60;

fn note_inbound_seen(
    fingerprint_hex: &str,
    node_name: &str,
    address: &str,
    kind: kvm_core::ClientKind,
    link_id: Option<u64>,
) {
    if let Ok(mut seen) = last_inbound_map().lock() {
        // Bounded: one entry per peer, and dead entries older than the
        // window are reaped on write (plus filtered on read).
        seen.retain(|_, record| record.last_seen.elapsed().as_secs() <= RECENT_INBOUND_MAX_SECS);
        if seen.len() >= 64 {
            return;
        }
        seen.insert(
            fingerprint_hex.to_owned(),
            RecentInboundRecord {
                node_name: node_name.to_owned(),
                address: address.to_owned(),
                link_id,
                kind,
                last_seen: std::time::Instant::now(),
            },
        );
    }
}

/// Recently seen inbound peers for the Status snapshot (see
/// `RecentInbound`): banned epochs never appear (a deliberate
/// Disconnect stays dead), expired entries never appear. Pure over the
/// input slice so the expiry/ban rules are unit-tested without the
/// global map.
fn recent_inbound_view(
    records: &[(&str, &RecentInboundRecordView)],
    banned: &dyn Fn(Option<u64>) -> bool,
) -> Vec<kvm_protocol::control::RecentInbound> {
    let mut out = Vec::new();
    for (fingerprint, record) in records {
        if banned(record.link_id) {
            continue;
        }
        if record.age_secs > RECENT_INBOUND_MAX_SECS {
            continue;
        }
        out.push(kvm_protocol::control::RecentInbound {
            fingerprint_hex: (*fingerprint).to_owned(),
            node_name: record.node_name.clone(),
            address: record.address.clone(),
            link_id: record.link_id,
            kind: record.kind,
            last_seen_secs_ago: record.age_secs,
        });
    }
    out.sort_by_key(|entry| entry.last_seen_secs_ago);
    out
}

/// Owned, lock-free snapshot of one recent-inbound record: the view
/// above reads these, never the guarded map, so borrows cannot escape.
struct RecentInboundRecordView {
    node_name: String,
    address: String,
    link_id: Option<u64>,
    kind: kvm_core::ClientKind,
    age_secs: u64,
}

/// Snapshot of recently seen inbound peers (see above): live sessions
/// are included too (the UI prefers them), so one field covers both.
pub(crate) fn recent_inbound_links() -> Vec<kvm_protocol::control::RecentInbound> {
    // Owned snapshot under the lock: borrows must not escape the guard.
    let records: Vec<(String, RecentInboundRecordView)> =
        if let Ok(seen) = last_inbound_map().lock() {
            seen.iter()
                .map(|(key, record)| {
                    (
                        key.clone(),
                        RecentInboundRecordView {
                            node_name: record.node_name.clone(),
                            address: record.address.clone(),
                            link_id: record.link_id,
                            kind: record.kind,
                            age_secs: record.last_seen.elapsed().as_secs(),
                        },
                    )
                })
                .collect()
        } else {
            Vec::new()
        };
    let borrowed = records
        .iter()
        .map(|(key, view)| (key.as_str(), view))
        .collect::<Vec<_>>();
    recent_inbound_view(&borrowed, &|link_id| link_id.is_some_and(link_ended))
}

// ---------------------------------------------------------------------------
// Lifecycle: UI presence and outbound-link leases.
//
// Two leases close the "the app is gone but the link/device lives on"
// class. The desktop UI holds a PRESENCE lease for its whole life: while
// it is fresh this machine advertises itself on the LAN and accepts new
// incoming links, and when it ends (app closed, killed by Task Manager,
// crashed) every inbound session is hung up so the other computer shows
// disconnected and stops listing a device that cannot answer. Each
// supervised `connect` child holds a LINK lease on its daemon: if the
// child dies by any means the daemon sees EOF and hangs that whole link
// up (ban + drop + peer notify) with no help from the UI.
//
// Both are ordinary persistent control connections: EOF is delivered by
// the kernel the instant the process dies, so no polling delay is
// involved. Freshness (TTL) is the backstop for a process that is still
// alive but wedged (SIGSTOP, frozen VM).
// ---------------------------------------------------------------------------

/// Presence older than this means the app is not usable, even if the
/// socket has not reported EOF yet (wedged process). Generous: the UI
/// pings every 2s from a dedicated thread, so a healthy app never comes
/// close.
pub(crate) const PRESENCE_TTL: Duration = Duration::from_secs(12);
/// A presence/link lease connection that says nothing for this long is
/// treated as dead. Pings are 5s (link) / 2s (presence).
const LEASE_SILENCE_LIMIT: Duration = Duration::from_secs(45);

#[derive(Debug, Clone, Copy)]
struct PresenceRecord {
    id: u64,
    last_seen: Instant,
}

static UI_PRESENCE: std::sync::OnceLock<std::sync::Mutex<Option<PresenceRecord>>> =
    std::sync::OnceLock::new();
static PRESENCE_IDS: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);
/// Set once a real presence lease has been seen since this daemon started.
/// Afterwards only leases count: a new app whose heartbeat thread wedges
/// must not stay listed just because its status polling still answers.
static PRESENCE_LEASE_SEEN: std::sync::atomic::AtomicBool =
    std::sync::atomic::AtomicBool::new(false);
/// Last poll of the UI-only request trio (peers, pending pairings, pending
/// links) from a local control client. Apps that predate the presence
/// lease poll those every second; counting that as presence keeps the
/// machine discoverable and linkable until the app itself is updated.
/// Status is deliberately NOT evidence — the daemon polls Status on its
/// own control endpoint while a link runs, and that must never fake an app.
static LAST_UI_CONTACT: std::sync::OnceLock<std::sync::Mutex<Option<Instant>>> =
    std::sync::OnceLock::new();

fn ui_presence_slot() -> &'static std::sync::Mutex<Option<PresenceRecord>> {
    UI_PRESENCE.get_or_init(|| std::sync::Mutex::new(None))
}

fn last_ui_contact_slot() -> &'static std::sync::Mutex<Option<Instant>> {
    LAST_UI_CONTACT.get_or_init(|| std::sync::Mutex::new(None))
}

/// Pure freshness rule behind [`ui_present`]: pings within the TTL keep
/// the app "here"; anything older (or nothing at all) does not.
fn presence_fresh(record: Option<PresenceRecord>, now: Instant) -> bool {
    record.is_some_and(|record| now.duration_since(record.last_seen) < PRESENCE_TTL)
}

/// Pure fallback rule: without any lease ever seen, recent UI polling
/// proves an app is running. Once a lease has been seen the fallback is
/// off for good, so only the lease speaks for the app.
fn legacy_presence_fresh(contact: Option<Instant>, lease_seen: bool, now: Instant) -> bool {
    !lease_seen && contact.is_some_and(|at| now.duration_since(at) < PRESENCE_TTL)
}

/// Record one UI-only control poll as evidence of a running app (see
/// [`legacy_presence_fresh`]). Called by the control handler.
pub(crate) fn note_ui_contact() {
    if let Ok(mut slot) = last_ui_contact_slot().lock() {
        *slot = Some(Instant::now());
    }
}

/// Register the desktop app as present; returns the lease id the
/// connection uses for its pings and its own teardown.
pub(crate) fn presence_begin() -> u64 {
    PRESENCE_LEASE_SEEN.store(true, std::sync::atomic::Ordering::Relaxed);
    let id = PRESENCE_IDS.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    if let Ok(mut slot) = ui_presence_slot().lock() {
        *slot = Some(PresenceRecord {
            id,
            last_seen: Instant::now(),
        });
    }
    tracing::info!("desktop app present: LAN discovery and incoming links enabled");
    id
}

/// Refresh one presence lease. False means a newer lease replaced this
/// one (an app restarted faster than the old socket noticed).
pub(crate) fn presence_touch(id: u64) -> bool {
    if let Ok(mut slot) = ui_presence_slot().lock() {
        if let Some(record) = slot.as_mut().filter(|record| record.id == id) {
            record.last_seen = Instant::now();
            return true;
        }
    }
    false
}

/// End one presence lease. True when this WAS the live lease — the app
/// just went away, so callers hang up everything it was holding.
pub(crate) fn presence_end(id: u64) -> bool {
    if let Ok(mut slot) = ui_presence_slot().lock() {
        if slot.is_some_and(|record| record.id == id) {
            *slot = None;
            return true;
        }
    }
    false
}

/// Whether the desktop app is present (and fresh) right now. Gates LAN
/// advertisement, new incoming links, and the presence janitor.
pub(crate) fn ui_present() -> bool {
    let now = Instant::now();
    let leased = ui_presence_slot()
        .lock()
        .ok()
        .is_some_and(|slot| presence_fresh(*slot, now));
    leased
        || legacy_presence_fresh(
            last_ui_contact_slot().lock().ok().and_then(|slot| *slot),
            PRESENCE_LEASE_SEEN.load(std::sync::atomic::Ordering::Relaxed),
            now,
        )
}

/// One live outbound-link lease: the child that owns this link is alive.
#[derive(Debug, Clone)]
struct OutboundLease {
    id: u64,
    fingerprint_hex: String,
    address: String,
    link_id: Option<u64>,
    last_ping: Instant,
}

/// Facts the teardown needs, resolved from a lease record.
#[derive(Debug, Clone)]
pub(crate) struct LeaseInfo {
    pub fingerprint_hex: String,
    pub address: String,
    pub link_id: Option<u64>,
}

/// One outbound link is identified by peer fingerprint plus the epoch of
/// the child that opened it (None when the child predates link ids).
type OutboundLeaseKey = (String, Option<u64>);

static OUTBOUND_LEASES: std::sync::OnceLock<
    std::sync::Mutex<HashMap<OutboundLeaseKey, OutboundLease>>,
> = std::sync::OnceLock::new();
static LEASE_IDS: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);

fn outbound_lease_slot() -> &'static std::sync::Mutex<HashMap<OutboundLeaseKey, OutboundLease>> {
    OUTBOUND_LEASES.get_or_init(|| std::sync::Mutex::new(HashMap::new()))
}

/// Register the verified facts of one outbound link. A fresh child for
/// the same peer+epoch replaces any stale record (the old connection is
/// already gone; its EOF teardown then finds its id superseded).
pub(crate) fn lease_begin(fingerprint_hex: &str, address: &str, link_id: Option<u64>) -> u64 {
    let id = LEASE_IDS.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    if let Ok(mut leases) = outbound_lease_slot().lock() {
        leases.insert(
            (fingerprint_hex.to_owned(), link_id),
            OutboundLease {
                id,
                fingerprint_hex: fingerprint_hex.to_owned(),
                address: address.to_owned(),
                link_id,
                last_ping: Instant::now(),
            },
        );
    }
    id
}

/// Live lease ids for one link epoch. A desktop dial-back on the same
/// epoch replaces the pre-login child's record (new id), which the login
/// handoff uses as its "the app owns this link now" signal. The epoch is
/// unique, so this works even after the child heals a placeholder address.
#[cfg(target_os = "linux")]
fn outbound_lease_ids(link_id: u64) -> Vec<u64> {
    let Ok(leases) = outbound_lease_slot().lock() else {
        return Vec::new();
    };
    let mut ids: Vec<u64> = leases
        .values()
        .filter(|lease| lease.link_id == Some(link_id))
        .map(|lease| lease.id)
        .collect();
    ids.sort_unstable();
    ids
}

/// Refresh one link lease. False means the record was replaced or removed.
pub(crate) fn lease_touch(fingerprint_hex: &str, link_id: Option<u64>, id: u64) -> bool {
    if let Ok(mut leases) = outbound_lease_slot().lock() {
        if let Some(record) = leases
            .get_mut(&(fingerprint_hex.to_owned(), link_id))
            .filter(|record| record.id == id)
        {
            record.last_ping = Instant::now();
            return true;
        }
    }
    false
}

/// End one link lease. Some(facts) means this connection WAS the live
/// lease for that link and its death must tear the link down.
pub(crate) fn lease_end(fingerprint_hex: &str, link_id: Option<u64>, id: u64) -> Option<LeaseInfo> {
    let mut leases = outbound_lease_slot().lock().ok()?;
    let key = (fingerprint_hex.to_owned(), link_id);
    let record = leases.get(&key).filter(|record| record.id == id)?;
    let info = LeaseInfo {
        fingerprint_hex: record.fingerprint_hex.clone(),
        address: record.address.clone(),
        link_id: record.link_id,
    };
    leases.remove(&key);
    Some(info)
}

/// Fingerprint owning a live outbound lease for this epoch. A locally
/// minted epoch names the exact peer this machine dialed, so the peer's
/// dial-back half is authorized by our own initiation; any OTHER peer
/// presenting the same epoch is not. None means the epoch is not ours to
/// vouch for (a peer-initiated link, which needs the local prompt).
pub(crate) fn outbound_epoch_owner(link_id: u64) -> Option<String> {
    let leases = outbound_lease_slot().lock().ok()?;
    leases
        .values()
        .find(|lease| lease.link_id == Some(link_id))
        .map(|lease| lease.fingerprint_hex.clone())
}

/// True when this exact peer is the one our live supervised child dialed
/// on this epoch. Pairing is still required separately — this only says
/// the link is ours, not that the peer is trusted.
pub(crate) fn outbound_epoch_live(fingerprint_hex: &str, link_id: u64) -> bool {
    outbound_epoch_owner(link_id).is_some_and(|owner| owner.eq_ignore_ascii_case(fingerprint_hex))
}

/// Epoch of the live pre-login child, if any (0 means none). Exposed in
/// `DaemonStatus` so the desktop app dials back on the SAME epoch and its
/// lease replaces the child's instead of opening a second link.
static PRELOGIN_LINK_ID: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
pub(crate) fn set_prelogin_link_id(link_id: Option<u64>) {
    PRELOGIN_LINK_ID.store(link_id.unwrap_or(0), std::sync::atomic::Ordering::Relaxed);
}

pub(crate) fn prelogin_link_id() -> Option<u64> {
    match PRELOGIN_LINK_ID.load(std::sync::atomic::Ordering::Relaxed) {
        0 => None,
        id => Some(id),
    }
}

/// The live pre-login child's epoch and peer fingerprint, resolved from
/// its daemon lease. None when no child or its lease has not registered.
pub(crate) fn prelogin_link() -> Option<(u64, String)> {
    let link_id = prelogin_link_id()?;
    outbound_epoch_owner(link_id).map(|fingerprint| (link_id, fingerprint))
}

/// Remove and return the lease matching an epoch or address (Disconnect
/// path). Removing it here makes the child's later EOF a no-op.
pub(crate) fn take_lease(link_id: Option<u64>, address: Option<&str>) -> Option<LeaseInfo> {
    let mut leases = outbound_lease_slot().lock().ok()?;
    let key = leases
        .iter()
        .find(|(_, record)| {
            link_id.is_some_and(|epoch| record.link_id == Some(epoch))
                || address.is_some_and(|address| record.address == address)
        })
        .map(|(key, _)| key.clone())?;
    let record = leases.remove(&key)?;
    Some(LeaseInfo {
        fingerprint_hex: record.fingerprint_hex,
        address: record.address,
        link_id: record.link_id,
    })
}

/// Drop one peer's recent-inbound row: after an explicit hang-up the
/// station UI must not auto-dial the dead link back.
fn forget_recent_inbound(fingerprint_hex: &str) {
    if let Ok(mut seen) = last_inbound_map().lock() {
        seen.remove(fingerprint_hex);
    }
}

/// One-shot local hang-up shared by Disconnect, app quit, UI death, and
/// child death (see the module comment above this section): ban the
/// epoch, drop live inbound sessions from the peer, revoke its
/// approvals, persist the bans, and deliver our Disconnect to the peer
/// in the background. Idempotent: a second call for the same link only
/// re-sends the courtesy notification. Trust is untouched.
pub(crate) async fn teardown_link(
    dir: &std::path::Path,
    fingerprint_hex: Option<&str>,
    address: Option<&str>,
    link_id: Option<u64>,
    reason: &str,
) {
    let fingerprint_hex = fingerprint_hex.map(|fingerprint| fingerprint.to_ascii_lowercase());
    let fingerprint = fingerprint_hex.as_deref();
    // Courtesy first, while the peer's association is still verifiably
    // live: a new stream on the existing connection lands in milliseconds.
    // The cold dial below is only a fallback (no live association, or a
    // half-open one that cannot accept a stream).
    let mut notified_live = false;
    if let Some(fingerprint) = fingerprint {
        notified_live = notify_peer_ended_live(fingerprint, link_id, dir).await;
    }
    let mut dropped_session = false;
    if let Some(fingerprint) = fingerprint {
        dropped_session = drop_inbound_link(fingerprint);
        crate::control::link_approvals()
            .revoke_peer(fingerprint)
            .await;
        forget_recent_inbound(fingerprint);
    }
    if let Some(link_id) = link_id {
        if !link_ended(link_id) {
            end_link(link_id);
        }
        crate::control::link_approvals().revoke_epoch(link_id).await;
    }
    if link_id.is_some() || fingerprint.is_some() {
        persist_ended_links(dir);
    }
    audit_event(
        dir,
        &format!(
            "link-teardown reason={reason} peer={} link_id={link_id:?} session_dropped={dropped_session}",
            fingerprint.unwrap_or("-"),
        ),
    );
    if let Some(address) = address.filter(|_| !notified_live) {
        let address = address.to_owned();
        let dir = dir.to_owned();
        let reason = reason.to_owned();
        // Courtesy only: local teardown is already complete, so the
        // caller (and the UI) must never wait on a peer that may be gone.
        tokio::spawn(async move {
            match notify_peer_ended_at(&address, link_id, &dir).await {
                Ok(()) => audit_event(
                    &dir,
                    &format!(
                        "link-end-notified peer={address} link_id={link_id:?} reason={reason}"
                    ),
                ),
                Err(error) => audit_event(
                    &dir,
                    &format!(
                        "link-end-notify-failed peer={address} link_id={link_id:?} error={error:#}"
                    ),
                ),
            }
        });
    }
}

/// The desktop app went away (lease ended or lapsed): hang up every
/// live inbound session so no other computer keeps driving — or keeps
/// listing — a machine whose app cannot answer. Epochs are banned like
/// an explicit Disconnect, so a stale redial cannot resurrect them.
#[allow(dead_code)]
pub(crate) async fn on_ui_gone(dir: &std::path::Path) {
    let sessions = list_inbound_links();
    if sessions.is_empty() {
        return;
    }
    tracing::info!(
        count = sessions.len(),
        "desktop app gone: hanging up live inbound sessions"
    );
    for session in sessions {
        teardown_link(
            dir,
            Some(&session.fingerprint_hex),
            Some(&session.address),
            session.link_id,
            "ui-gone",
        )
        .await;
    }
}

/// Open the local daemon control endpoint from a supervised child: the
/// service endpoint first (THEKVM_DAEMON_DIR / system dir), then a
/// user-session daemon (the no-system-service case), mirroring the UI's
/// resolver. Best effort — a child that cannot reach a daemon still
/// drives; it just has no lease backstop.
#[cfg(unix)]
async fn open_daemon_control_stream() -> Result<tokio::net::UnixStream> {
    let mut candidates: Vec<std::path::PathBuf> = Vec::new();
    if let Ok(dir) = std::env::var("THEKVM_DAEMON_DIR") {
        candidates.push(std::path::PathBuf::from(dir));
    }
    candidates.push(system_data_dir());
    candidates.push(data_dir());
    candidates.dedup();
    let mut last_error: Option<anyhow::Error> = None;
    for dir in candidates {
        let path = dir.join("control.sock");
        match tokio::time::timeout(
            Duration::from_secs(2),
            tokio::net::UnixStream::connect(&path),
        )
        .await
        {
            Ok(Ok(stream)) => return Ok(stream),
            Ok(Err(error)) => {
                last_error = Some(
                    anyhow::Error::new(error)
                        .context(format!("connect daemon control socket {}", path.display())),
                )
            }
            Err(_) => {
                last_error = Some(anyhow::anyhow!(
                    "connect daemon control socket {} timed out after 2s",
                    path.display()
                ))
            }
        }
    }
    Err(last_error.unwrap_or_else(|| anyhow::anyhow!("no daemon control socket found")))
}

#[cfg(target_os = "windows")]
async fn open_daemon_control_stream() -> Result<tokio::net::windows::named_pipe::NamedPipeClient> {
    let pipe = kvm_protocol::control::windows_control_pipe();
    let opened = tokio::task::spawn_blocking(move || {
        tokio::net::windows::named_pipe::ClientOptions::new().open(&pipe)
    });
    tokio::time::timeout(Duration::from_secs(3), opened)
        .await
        .context("open daemon control pipe timed out after 3s")?
        .context("control pipe opener failed")?
        .context("open daemon control pipe")
}

/// Hold a daemon-side lease on this outbound link for this child's whole
/// life (see `ControlRequest::LinkLease`). Spawned right after a
/// successful verify — the first moment the peer fingerprint is proven.
/// If this process dies for any reason the lease connection closes and
/// the daemon hangs the link up; until then, pings every 5s prove this
/// child is alive and reading.
fn spawn_link_lease(fingerprint_hex: String, address: String, link_id: Option<u64>) {
    use kvm_protocol::control::{read_response, write_request, ControlRequest, ControlResponse};
    tokio::spawn(async move {
        let result: Result<()> = async {
            let mut stream = open_daemon_control_stream().await?;
            write_request(
                &mut stream,
                &ControlRequest::LinkLease {
                    fingerprint_hex: fingerprint_hex.clone(),
                    address: address.clone(),
                    link_id,
                },
            )
            .await
            .context("send link lease")?;
            match read_response(&mut stream).await? {
                Some(ControlResponse::Applied { .. }) => {}
                other => bail!("daemon refused the link lease: {other:?}"),
            }
            tracing::info!(peer = %fingerprint_hex, "link lease held by the daemon");
            let mut ping = tokio::time::interval_at(
                tokio::time::Instant::now() + Duration::from_secs(5),
                Duration::from_secs(5),
            );
            ping.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
            loop {
                ping.tick().await;
                write_request(&mut stream, &ControlRequest::LinkLeasePing)
                    .await
                    .context("link lease ping write")?;
                read_response(&mut stream)
                    .await
                    .context("link lease ping read")?;
            }
        }
        .await;
        // The lease ending means the daemon can no longer tear this link
        // down on our death. Log loudly (the child keeps driving; the
        // parent-death guards still end it with the app).
        if let Err(error) = result {
            tracing::warn!(peer = %address, %error, "link lease ended; this link is no longer supervised by the daemon");
        }
    });
}

/// Soft-drop one peer's inbound session in the daemon (native reclaim,
/// see NativeReclaim): a bounded control round trip on a short-lived
/// task. Failure is logged, never fatal — the reclaim simply does not
/// take effect and the next sustained native input retries (cooldown
/// permitting). The link itself is untouched (see
/// ControlRequest::DropInboundSession).
fn request_drop_inbound_session(fingerprint_hex: String) {
    use kvm_protocol::control::{read_response, write_request, ControlRequest, ControlResponse};
    tokio::spawn(async move {
        let peer = fingerprint_hex.clone();
        let result: Result<()> = async {
            let mut stream = open_daemon_control_stream().await?;
            write_request(
                &mut stream,
                &ControlRequest::DropInboundSession { fingerprint_hex },
            )
            .await?;
            match tokio::time::timeout(Duration::from_secs(2), read_response(&mut stream)).await {
                Ok(Ok(Some(ControlResponse::Applied { .. }))) => Ok(()),
                Ok(Ok(other)) => anyhow::bail!("daemon answered {other:?}"),
                Ok(Err(error)) => Err(error.into()),
                Err(_) => anyhow::bail!("drop-inbound-session reply timed out"),
            }
        }
        .await;
        match result {
            Ok(()) => {
                tracing::info!(peer = %peer, "native reclaim: daemon ended the peer inbound session");
            }
            Err(error) => {
                tracing::debug!(peer = %peer, %error, "native reclaim drop request failed");
            }
        }
    });
}

/// Presence janitor: tracks when the desktop app presence transitions
/// without banning or dropping links (so lockscreen/reboot/relaunch keep
/// links alive).
pub(crate) fn spawn_presence_janitor(_dir: std::path::PathBuf) {
    tokio::spawn(async move {
        let mut was_present = ui_present();
        let mut tick = tokio::time::interval(Duration::from_secs(5));
        tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        loop {
            tokio::select! {
                _ = shutdown_notifier().notified() => return,
                _ = tick.tick() => {}
            }
            let present = ui_present();
            if was_present && !present {
                tracing::debug!("desktop app presence lease lapsed");
            }
            was_present = present;
        }
    });
}

/// Silence limit for lease connections (see LEASE_SILENCE_LIMIT).
pub(crate) fn lease_silence_limit() -> Duration {
    LEASE_SILENCE_LIMIT
}

/// Persisted resting place of deliberate-Disconnect bans
/// (`ended_links.json` beside the identity): a daemon restart must not
/// resurrect a dead link — especially now that recently seen inbound
/// peers auto-dial-back across UI restarts.
fn ended_links_path(dir: &std::path::Path) -> std::path::PathBuf {
    dir.join("ended_links.json")
}

/// Load persisted bans at startup (idempotent, bounded, best-effort:
/// a corrupt file bans nothing instead of breaking startup).
pub(crate) fn load_ended_links(dir: &std::path::Path) {
    let raw = std::fs::read_to_string(ended_links_path(dir)).unwrap_or_default();
    if raw.trim().is_empty() {
        return;
    }
    let parsed: serde_json::Value = match serde_json::from_str(&raw) {
        Ok(value) => value,
        Err(error) => {
            tracing::warn!(%error, "ignoring corrupt ended-links file; no epochs banned");
            return;
        }
    };
    let take = |key: &str| -> Vec<u64> {
        parsed
            .get(key)
            .and_then(|value| value.as_array())
            .map(|items| {
                items
                    .iter()
                    .filter_map(|item| item.as_u64())
                    .take(32)
                    .collect()
            })
            .unwrap_or_default()
    };
    for id in take("ended") {
        end_link(id);
    }
    for id in take("peer_ended") {
        peer_end_link(id);
    }
}

/// Persist current bans beside the identity (best-effort, never fails
/// the Disconnect it follows).
pub(crate) fn persist_ended_links(dir: &std::path::Path) {
    let ended: Vec<u64> = ended_link_ids()
        .lock()
        .ok()
        .map(|set| set.iter().copied().take(32).collect())
        .unwrap_or_default();
    let peer_ended: Vec<u64> = peer_ended_link_ids()
        .lock()
        .ok()
        .map(|set| set.iter().copied().take(32).collect())
        .unwrap_or_default();
    let body = serde_json::json!({ "ended": ended, "peer_ended": peer_ended });
    if let Err(error) = std::fs::write(ended_links_path(dir), body.to_string()) {
        tracing::warn!(path = %ended_links_path(dir).display(), %error, "cannot persist ended-link bans; a restart may resurrect a dead link");
    }
}

/// Peers this daemon must NOT auto-dial until a fresh, explicit Connect:
/// a deliberate local Disconnect (or a LinkEnded we received) stops the
/// service/pre-login controllers from resurrecting the link seconds later.
/// Persisted beside the identity so a daemon restart stays respectful too.
fn paused_peers_path(dir: &std::path::Path) -> std::path::PathBuf {
    dir.join("paused-peers.json")
}

static PAUSED_PEERS: std::sync::OnceLock<std::sync::Mutex<std::collections::BTreeSet<String>>> =
    std::sync::OnceLock::new();

fn paused_peers() -> &'static std::sync::Mutex<std::collections::BTreeSet<String>> {
    PAUSED_PEERS.get_or_init(|| std::sync::Mutex::new(std::collections::BTreeSet::new()))
}

fn normalize_fingerprint(value: &str) -> Option<String> {
    let trimmed = value.trim();
    (trimmed.len() == 64 && trimmed.bytes().all(|byte| byte.is_ascii_hexdigit()))
        .then(|| trimmed.to_ascii_lowercase())
}

/// Record "do not auto-dial this peer" (Disconnect, or a LinkEnded we
/// received). Best-effort and idempotent.
pub(crate) fn pause_peer_controller(fingerprint_hex: &str) {
    let Some(fingerprint) = normalize_fingerprint(fingerprint_hex) else {
        return;
    };
    if let Ok(mut set) = paused_peers().lock() {
        if set.insert(fingerprint.clone()) {
            drop(set);
            persist_paused_peers(&data_dir());
            tracing::info!(
                peer = %fingerprint,
                "controller paused for this peer; auto-connect stands down until a fresh Connect"
            );
        }
    }
}

/// Clear one peer's pause (a fresh explicit dial from/to them).
pub(crate) fn resume_peer_controller(fingerprint_hex: &str) {
    let Some(fingerprint) = normalize_fingerprint(fingerprint_hex) else {
        return;
    };
    if let Ok(mut set) = paused_peers().lock() {
        if set.remove(&fingerprint) {
            drop(set);
            persist_paused_peers(&data_dir());
            tracing::info!(peer = %fingerprint, "controller resumed for this peer");
        }
    }
}

/// Clear every pause: the desktop app just launched, which is explicit user
/// intent to use the link again.
pub(crate) fn resume_all_controllers() {
    let cleared = match paused_peers().lock() {
        Ok(mut set) => {
            let had = !set.is_empty();
            set.clear();
            had
        }
        Err(_) => false,
    };
    if cleared {
        persist_paused_peers(&data_dir());
        tracing::info!("controller pauses cleared; auto-connect is armed again");
    }
}

/// Snapshot for the status frame (the UI shows it in the auto-connect note).
pub(crate) fn paused_peer_list() -> Vec<String> {
    paused_peers()
        .lock()
        .map(|set| set.iter().cloned().collect())
        .unwrap_or_default()
}

/// Load persisted pauses at startup (corrupt file pauses nothing).
pub(crate) fn load_paused_peers(dir: &std::path::Path) {
    let raw = std::fs::read_to_string(paused_peers_path(dir)).unwrap_or_default();
    if raw.trim().is_empty() {
        return;
    }
    let parsed: serde_json::Value = match serde_json::from_str(&raw) {
        Ok(value) => value,
        Err(error) => {
            tracing::warn!(%error, "ignoring corrupt paused-peers file; no peers paused");
            return;
        }
    };
    let mut loaded = 0usize;
    if let Ok(mut set) = paused_peers().lock() {
        if let Some(items) = parsed.as_array() {
            for item in items.iter().filter_map(|item| item.as_str()) {
                if let Some(fingerprint) = normalize_fingerprint(item) {
                    if set.insert(fingerprint) {
                        loaded += 1;
                    }
                }
            }
        }
    }
    if loaded > 0 {
        tracing::info!(loaded, "controller pauses restored from disk");
    }
}

fn persist_paused_peers(dir: &std::path::Path) {
    let list: Vec<String> = paused_peers()
        .lock()
        .map(|set| set.iter().cloned().collect())
        .unwrap_or_default();
    let body = serde_json::to_string(&list).unwrap_or_else(|_| "[]".to_owned());
    if let Err(error) = std::fs::write(paused_peers_path(dir), body) {
        tracing::debug!(path = %paused_peers_path(dir).display(), %error, "cannot persist controller pauses");
    }
}

/// Peers this machine's user explicitly Disconnected. Inbound control from
/// them is refused until the desktop app is restarted (or the user clicks
/// Connect again). Deliberately process-local: a daemon restart alone must
/// not re-arm a link the user meant to keep dead, while a fresh app launch
/// clears every latch.
static DISCONNECTED_PEERS: std::sync::OnceLock<
    std::sync::Mutex<std::collections::BTreeSet<String>>,
> = std::sync::OnceLock::new();

fn disconnected_peers() -> &'static std::sync::Mutex<std::collections::BTreeSet<String>> {
    DISCONNECTED_PEERS.get_or_init(|| std::sync::Mutex::new(std::collections::BTreeSet::new()))
}

pub(crate) fn mark_disconnected(peer_fingerprint: &str) {
    let Some(fingerprint) = normalize_fingerprint(peer_fingerprint) else {
        return;
    };
    if let Ok(mut set) = disconnected_peers().lock() {
        set.insert(fingerprint.clone());
        tracing::info!(
            peer = %fingerprint,
            "local Disconnect: inbound control stands down until the app restarts"
        );
    }
}

pub(crate) fn clear_disconnect(peer_fingerprint: &str) {
    let Some(fingerprint) = normalize_fingerprint(peer_fingerprint) else {
        return;
    };
    if let Ok(mut set) = disconnected_peers().lock() {
        set.remove(&fingerprint);
    }
}

pub(crate) fn clear_all_disconnects() {
    if let Ok(mut set) = disconnected_peers().lock() {
        set.clear();
    }
}

pub(crate) fn peer_disconnected(peer_fingerprint: &str) -> bool {
    let Some(fingerprint) = normalize_fingerprint(peer_fingerprint) else {
        return false;
    };
    disconnected_peers()
        .lock()
        .map(|set| set.contains(&fingerprint))
        .unwrap_or(false)
}

/// Pinned peer fingerprint that owns a dial address (exact match first, then
/// host-part match so `192.168.1.7` and `192.168.1.7:42110` agree).
fn peer_fingerprint_for_address(peers: &PeerBook, address: &str) -> Option<String> {
    let host = address.split(':').next().unwrap_or(address);
    peers
        .peers
        .iter()
        .find(|peer| peer.address.as_deref() == Some(address))
        .or_else(|| {
            peers.peers.iter().find(|peer| {
                peer.address
                    .as_deref()
                    .is_some_and(|stored| stored.split(':').next() == Some(host))
            })
        })
        .map(|peer| peer.fingerprint_hex.clone())
}

/// True when an interactive desktop user is logged in on this machine.
/// The pre-login controller must only drive while NOBODY is logged in:
/// "the app is closed" while a user sits logged in means the user quit or
/// killed the app, and auto-reconnecting then is exactly the link that
/// refuses to die.
#[cfg(target_os = "windows")]
pub(crate) fn interactive_session_active() -> bool {
    use windows::Win32::System::RemoteDesktop::{
        WTSGetActiveConsoleSessionId, WTSQuerySessionInformationW, WTSUserName,
        WTS_CURRENT_SERVER_HANDLE,
    };
    let session = unsafe { WTSGetActiveConsoleSessionId() };
    if session == u32::MAX {
        return false;
    }
    let mut bytes: windows::core::PWSTR = windows::core::PWSTR::null();
    let mut returned = 0u32;
    let ok = unsafe {
        WTSQuerySessionInformationW(
            WTS_CURRENT_SERVER_HANDLE,
            session,
            WTSUserName,
            &mut bytes,
            &mut returned,
        )
    };
    if ok.is_err() {
        return false;
    }
    let name = if bytes.is_null() || returned < 2 {
        String::new()
    } else {
        let slice = unsafe { std::slice::from_raw_parts(bytes.0, (returned as usize) / 2) };
        let end = slice
            .iter()
            .position(|unit| *unit == 0)
            .unwrap_or(slice.len());
        String::from_utf16_lossy(&slice[..end])
    };
    if !bytes.is_null() {
        unsafe {
            windows::Win32::System::RemoteDesktop::WTSFreeMemory(bytes.0 as *mut _);
        }
    }
    let name = name.trim().to_owned();
    // A console session with no user name is the login screen itself.
    !name.is_empty() && !name.eq_ignore_ascii_case("SYSTEM")
}

#[cfg(target_os = "linux")]
pub(crate) fn interactive_session_active() -> bool {
    use std::os::unix::fs::PermissionsExt;
    // 1. systemd-logind: any active x11/wayland/tty session means a human is
    //    logged in (the greeter counts as nobody logged in).
    let mut logind_answered = false;
    if let Ok(output) = std::process::Command::new("loginctl")
        .args(["list-sessions", "--no-legend"])
        .stderr(std::process::Stdio::null())
        .output()
    {
        if output.status.success() {
            logind_answered = true;
            let text = String::from_utf8_lossy(&output.stdout);
            for line in text.lines() {
                let Some(session_id) = line.split_whitespace().next() else {
                    continue;
                };
                if session_id.is_empty() {
                    continue;
                }
                let info = std::process::Command::new("loginctl")
                    .args([
                        "show-session",
                        session_id,
                        "-p",
                        "State",
                        "-p",
                        "Type",
                        "-p",
                        "Name",
                        "-p",
                        "Remote",
                    ])
                    .stderr(std::process::Stdio::null())
                    .output();
                let Ok(info) = info else { continue };
                if !info.status.success() {
                    continue;
                }
                let fields = String::from_utf8_lossy(&info.stdout);
                let mut state = String::new();
                let mut kind = String::new();
                let mut user = String::new();
                for field in fields.lines() {
                    if let Some(rest) = field.strip_prefix("State=") {
                        state = rest.trim().to_owned();
                    } else if let Some(rest) = field.strip_prefix("Type=") {
                        kind = rest.trim().to_owned();
                    } else if let Some(rest) = field.strip_prefix("Name=") {
                        user = rest.trim().to_owned();
                    }
                }
                // A display-manager greeter session (lightdm/gdm/sddm, or any
                // service account) is NOT a person logged in: the pre-login
                // controller must keep driving at the login screen.
                let greeter = user.is_empty()
                    || user.starts_with('_')
                    || matches!(
                        user.as_str(),
                        "lightdm" | "gdm" | "sddm" | "greeter" | "nobody"
                    );
                if !greeter
                    && state == "active"
                    && matches!(kind.as_str(), "x11" | "wayland" | "tty" | "mirror")
                {
                    return true;
                }
            }
        }
    }
    // 2. Fallback for hosts without logind ONLY (logind answered above
    //    and found no human: trust it — a greeter's own runtime dir has
    //    a bus socket too, and classifying it as a logged-in human
    //    dead-ends pre-login control on GDM/SDDM Wayland greeters).
    //    Even here, only uid>=1000 non-greeter accounts count.
    if !logind_answered {
        if let Ok(entries) = std::fs::read_dir("/run/user") {
            let usernames = linux_uid_usernames();
            for entry in entries.flatten() {
                let Some(uid) = entry
                    .file_name()
                    .to_str()
                    .and_then(|name| name.parse::<u32>().ok())
                else {
                    continue;
                };
                if !run_user_dir_counts_as_human(uid, usernames.get(&uid).map(|s| s.as_str())) {
                    continue;
                }
                let bus = entry.path().join("bus");
                if let Ok(metadata) = std::fs::metadata(&bus) {
                    if metadata.permissions().mode() & 0o600 != 0 {
                        return true;
                    }
                }
            }
        }
    }
    false
}

/// Pure classifier for the `/run/user/<uid>` fallback in
/// [`interactive_session_active`]: human login accounts are uid>=1000
/// and not greeter/system names. (Greeter service accounts — gdm,
/// sddm, lightdm, `_`-prefixed — hold runtime dirs with D-Bus sockets
/// at the login screen and must never count as a logged-in human.)
#[cfg(target_os = "linux")]
fn run_user_dir_counts_as_human(uid: u32, username: Option<&str>) -> bool {
    if uid < 1000 {
        return false;
    }
    match username {
        Some(name) => {
            !(name.starts_with('_')
                || matches!(name, "lightdm" | "gdm" | "sddm" | "greeter" | "nobody"))
        }
        None => true,
    }
}

/// uid -> username from /etc/passwd (for the classifier above).
#[cfg(target_os = "linux")]
fn linux_uid_usernames() -> std::collections::HashMap<u32, String> {
    let mut map = std::collections::HashMap::new();
    if let Ok(passwd) = std::fs::read_to_string("/etc/passwd") {
        for line in passwd.lines() {
            let mut fields = line.split(':');
            let (Some(name), Some(uid)) = (fields.next(), fields.nth(1)) else {
                continue;
            };
            if let Ok(uid) = uid.parse::<u32>() {
                map.insert(uid, name.to_owned());
            }
        }
    }
    map
}

/// True when the console is showing a lock screen (Windows) or a locked
/// user session (Linux). Distinct from [`interactive_session_active`]: at a
/// Windows lock screen a user IS logged in, so the username check alone
/// would suppress the pre-login controller in the very situation the
/// lock-screen opt-in exists for. A locked console has nobody who can
/// approve a link, so both directions must run unattended there.
#[cfg(target_os = "windows")]
pub(crate) fn screen_locked() -> bool {
    use windows::Win32::Foundation::CloseHandle;
    use windows::Win32::System::Diagnostics::ToolHelp::{
        CreateToolhelp32Snapshot, Process32FirstW, Process32NextW, PROCESSENTRY32W,
        TH32CS_SNAPPROCESS,
    };
    let Ok(snapshot) = (unsafe { CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0) }) else {
        return false;
    };
    let mut entry = PROCESSENTRY32W::default();
    entry.dwSize = std::mem::size_of::<PROCESSENTRY32W>() as u32;
    let mut more = unsafe { Process32FirstW(snapshot, &mut entry) }.is_ok();
    let mut locked = false;
    while more {
        let units: Vec<u16> = entry
            .szExeFile
            .iter()
            .copied()
            .take_while(|unit| *unit != 0)
            .collect();
        if String::from_utf16_lossy(&units).eq_ignore_ascii_case("LogonUI.exe") {
            locked = true;
            break;
        }
        more = unsafe { Process32NextW(snapshot, &mut entry) }.is_ok();
    }
    let _ = unsafe { CloseHandle(snapshot) };
    locked
}

#[cfg(target_os = "linux")]
pub(crate) fn screen_locked() -> bool {
    // A greeter is already covered by !interactive_session_active(). Here we
    // only need a locked graphical session.
    //
    // logind's LockedHint is set by systemd-aware lockers (GNOME, KDE,
    // `loginctl lock-session`) but NOT by the ones most Mint/XFCE and
    // lightweight desktops actually run: light-locker never sets it, so a
    // locked XFCE session read as "attended" and the lock-screen opt-in
    // could never engage. Ask the desktops' own lockers as well.
    if linux_desktop_locker_reports_locked() {
        return true;
    }
    let Ok(output) = std::process::Command::new("loginctl")
        .args(["list-sessions", "--no-legend"])
        .stderr(std::process::Stdio::null())
        .output()
    else {
        return false;
    };
    if !output.status.success() {
        return false;
    }
    for line in String::from_utf8_lossy(&output.stdout).lines() {
        let Some(id) = line.split_whitespace().next() else {
            continue;
        };
        let Ok(info) = std::process::Command::new("loginctl")
            .args(["show-session", id, "-p", "LockedHint", "-p", "State"])
            .stderr(std::process::Stdio::null())
            .output()
        else {
            continue;
        };
        let text = String::from_utf8_lossy(&info.stdout);
        let locked = text.lines().any(|f| f.trim() == "LockedHint=yes");
        let active = text.lines().any(|f| f.trim() == "State=active");
        if locked && active {
            return true;
        }
    }
    false
}

/// Ask the running desktop locker directly. `loginctl show-session` only
/// knows LockedHint, which light-locker / xfce4-screensaver /
/// xscreensaver / mate / gnome / cinnamon never write, so the daemon could
/// previously tell an unlocked and a locked Mint apart not at all. Each
/// query command reports its state on stdout; an absent command is simply
/// skipped. Bounded so a hung locker cannot stall the accept loop.
#[cfg(target_os = "linux")]
fn linux_desktop_locker_reports_locked() -> bool {
    // (command, argv): "<cmd> -q" prints "The screensaver is active" when
    // the screen is locked/inactive; xscreensaver-command -time prints
    // "screen non-blanked since ..." / "screen locked since ...".
    const LOCKER_QUERIES: &[(&str, &[&str], &str)] = &[
        // light-locker (XFCE / Mint), mate, gnome, cinnamon, xfce4-
        // screensaver all share this "<cmd> -q" wording.
        ("light-locker-command", &["-q"], "active"),
        ("xfce4-screensaver-command", &["-q"], "active"),
        ("mate-screensaver-command", &["-q"], "active"),
        ("gnome-screensaver-command", &["-q"], "active"),
        ("cinnamon-screensaver-command", &["-q"], "active"),
        // xscreensaver names the state explicitly.
        ("xscreensaver-command", &["-time"], "locked"),
    ];
    for (program, args, locked_word) in LOCKER_QUERIES {
        if std::process::Command::new(program)
            .args(*args)
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::null())
            .status()
            .is_err()
        {
            // Not installed on this desktop: skip it.
            continue;
        }
        // status() above discards stdout, so re-run capturing output. The
        // command is a local, instantaneous query.
        let Ok(output) = std::process::Command::new(program)
            .args(*args)
            .stderr(std::process::Stdio::null())
            .output()
        else {
            continue;
        };
        if !output.status.success() {
            continue;
        }
        let text = String::from_utf8_lossy(&output.stdout);
        if text
            .lines()
            .any(|line| line.to_ascii_lowercase().contains(locked_word))
        {
            return true;
        }
    }
    false
}

#[cfg(not(any(target_os = "windows", target_os = "linux")))]
pub(crate) fn screen_locked() -> bool {
    false
}

#[cfg(not(any(target_os = "windows", target_os = "linux")))]
pub(crate) fn interactive_session_active() -> bool {
    false
}

/// Whether the pre-login/lock-screen service controller must yield the
/// machine to its native user RIGHT NOW: the desktop app is present, or
/// a user is logged in and the screen is unlocked. The controller's
/// 1-second session check, its redial gate and the outer spawn gate all
/// read this one predicate — before it existed, the session check only
/// watched `ui_present()`, so a login whose UI presence lease lagged
/// (slow autostart, killed app) left the controller exclusively
/// capturing and forwarding to the peer until the peer disconnected.
pub(crate) fn prelogin_must_yield() -> bool {
    ui_present() || (interactive_session_active() && !screen_locked())
}

/// What the Linux pre-login auto-connect loop should do with its supervised
/// `connect` child this tick.
///
/// The child owns the live link, so the only safe way to hand control to the
/// desktop app is to let the app's own dial-back replace the child's
/// `LinkLease` first. Killing the child on the login edge (the old behavior)
/// ran the daemon's full link teardown on both sides, then refused the peer's
/// redial until the app registered presence - the reported "connected for a
/// second, disconnected, reconnected after logging in" restart trap.
#[cfg(any(target_os = "linux", test))]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum PreloginChildAction {
    /// Keep driving (unattended, or locked with no app).
    Run,
    /// The app is present: give its poll loop a moment to adopt the live
    /// epoch, then stop the pre-login child.
    Handoff,
    /// A user just logged in but the app has not registered presence yet:
    /// keep the live link up while the desktop starts.
    Bridge,
    /// Pre-login control is disabled or has no target: stop the child now.
    Stop,
}

/// Pure decision behind [`PreloginChildAction`], so the login handoff is
/// tested instead of hoped for.
#[cfg(any(target_os = "linux", test))]
fn prelogin_child_action(
    configured: bool,
    unattended: bool,
    present: bool,
    interactive: bool,
    locked: bool,
) -> PreloginChildAction {
    if !configured {
        return PreloginChildAction::Stop;
    }
    if unattended {
        return PreloginChildAction::Run;
    }
    if present {
        return PreloginChildAction::Handoff;
    }
    if interactive && !locked {
        return PreloginChildAction::Bridge;
    }
    PreloginChildAction::Stop
}

/// Whether a trusted peer may open a control channel while nobody is
/// logged in (the boot greeter). This is the deliberate kiosk opt-in:
/// BOTH flags must be set (pre-login control AND lock-screen control),
/// the peer must be pinned (paired), and the machine must be unattended
/// (no desktop user and no interactive login session). Every other gate
/// still applies downstream (paused, mode, ban). Pure for tests.
fn prelogin_inbound_allowed(config: &Config, pinned: bool, unattended: bool) -> bool {
    config.allow_prelogin_auto_connect && config.allow_lock_screen_control && pinned && unattended
}

/// True when the dial failed because the peer deliberately ended this link
/// epoch (Disconnect there). Callers exit instead of retrying: a banned
/// link must stay dead. Matches only our own ban wording (lowercase), never
/// the UI's display texts.
fn is_link_ended_rejection(error: &anyhow::Error) -> bool {
    error
        .chain()
        .any(|cause| cause.to_string().contains("link ended"))
}

/// True when the dial failed because the peer's human declined this link
/// (or the device is in its 1-minute denial freeze). Callers exit instead
/// of retrying: every retry would re-ring a peer that just said no.
/// Matches only our own decline wording (lowercase), never UI display
/// texts. Pure for tests.
fn is_link_declined_rejection(error: &anyhow::Error) -> bool {
    error.chain().any(|cause| {
        let text = cause.to_string();
        text.contains("declined the link") || text.contains("paused for 1 minute")
    })
}

/// Shared ban-exit status line: `THEKVM_STATUS ended ban <epoch>` so the
/// supervising UI can tell a deliberate remote Disconnect (auto-redial on
/// the peer's fresh epoch) from a crash (report, stay down).
fn ban_ended_status(link_id: Option<u64>) -> String {
    match link_id {
        Some(id) => format!("ended ban {id} (link ended by the other side)"),
        None => "ended ban none (link ended by the other side)".to_owned(),
    }
}

/// Wait for a process-level stop request when the daemon is running outside a
/// service manager. Windows SCM shutdown is delivered through
/// `shutdown_notifier`; Ctrl+C remains useful for foreground development, and
/// Unix SIGTERM is the normal systemd stop path.
async fn process_shutdown_signal() {
    #[cfg(unix)]
    {
        use tokio::signal::unix::{signal, SignalKind};
        let mut interrupt = match signal(SignalKind::interrupt()) {
            Ok(signal) => signal,
            Err(error) => {
                tracing::warn!(%error, "cannot install SIGINT handler");
                std::future::pending::<()>().await;
                return;
            }
        };
        let mut terminate = match signal(SignalKind::terminate()) {
            Ok(signal) => signal,
            Err(error) => {
                tracing::warn!(%error, "cannot install SIGTERM handler");
                std::future::pending::<()>().await;
                return;
            }
        };
        tokio::select! {
            _ = interrupt.recv() => {}
            _ = terminate.recv() => {}
        }
    }

    #[cfg(windows)]
    {
        if let Err(error) = tokio::signal::ctrl_c().await {
            tracing::warn!(%error, "cannot install Ctrl+C handler");
            std::future::pending::<()>().await;
        }
    }

    #[cfg(not(any(unix, windows)))]
    std::future::pending::<()>().await;
}

/// Privileged system state directory, ignoring any THEKVM_DATA_DIR override.
/// Supervised user-session children run with the override pointing at the
/// user directory; station-side edge mode needs to ALSO read the system
/// identity and peer book (same machine, desktop user in the service
/// group), so both paths are available side by side.
fn system_data_dir() -> std::path::PathBuf {
    #[cfg(target_os = "windows")]
    return std::env::var("PROGRAMDATA")
        .map(|p| std::path::PathBuf::from(p).join("TheKVM"))
        .unwrap_or_else(|_| std::path::PathBuf::from("."));
    #[cfg(target_os = "freebsd")]
    return std::path::PathBuf::from("/var/db/thekvm");
    #[cfg(all(not(target_os = "windows"), not(target_os = "freebsd")))]
    return std::path::PathBuf::from("/var/lib/thekvm");
}

fn data_dir() -> std::path::PathBuf {
    if let Ok(path) = std::env::var("THEKVM_DATA_DIR") {
        return std::path::PathBuf::from(path);
    }
    system_data_dir()
}

/// Record security-relevant session boundaries without recording input data.
/// The file lives beside the daemon identity and peer book so a system service
/// can retain a local trail even when its stderr is not collected by the init
/// system. Failure to write an audit record must not take down the input
/// service, but is surfaced through tracing.
pub(crate) fn audit_event(dir: &std::path::Path, event: &str) {
    let path = dir.join("audit.log");
    // Capped like the per-peer link logs: pairing/mode/session lines are
    // low-frequency, but an unbounded file over months of uptime is a
    // leak all the same.
    if std::fs::metadata(&path).is_ok_and(|meta| meta.len() > 512 * 1024) {
        let _ = std::fs::remove_file(&path);
    }
    let result = (|| -> std::io::Result<()> {
        std::fs::create_dir_all(dir)?;
        let mut options = std::fs::OpenOptions::new();
        options.create(true).append(true).write(true);
        let mut file = options.open(&path)?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            file.set_permissions(std::fs::Permissions::from_mode(0o600))?;
        }
        let timestamp = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default()
            .as_millis();
        let safe_event = event.replace(['\r', '\n'], " ");
        writeln!(file, "{timestamp}\t{safe_event}")?;
        file.flush()
    })();
    if let Err(error) = result {
        tracing::warn!(path = %path.display(), %error, "cannot write TheKVM audit record");
    }
}

/// Append a control-endpoint lifecycle line beside the daemon state. A
/// system service has no visible stderr, so without this file a dead
/// control pipe is invisible from the outside: the UI poll just fails
/// forever and its buttons stay dark with no reason anywhere. This file
/// names the failure (or proves the endpoint is up).
pub(crate) fn control_lifecycle_log(dir: &std::path::Path, event: &str) {
    let path = dir.join("control.log");
    let result = (|| -> std::io::Result<()> {
        std::fs::create_dir_all(dir)?;
        let mut options = std::fs::OpenOptions::new();
        options.create(true).append(true).write(true);
        let mut file = options.open(&path)?;
        let timestamp = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default()
            .as_millis();
        let safe_event = event.replace(['\r', '\n'], " ");
        writeln!(file, "{timestamp}\t{safe_event}")?;
        file.flush()
    })();
    if let Err(error) = result {
        tracing::warn!(path = %path.display(), %error, "cannot write TheKVM control log");
    }
}

fn load_local_config() -> Result<Config> {
    let path = data_dir().join("config.json");
    if path.exists() {
        Config::load(&path).with_context(|| format!("loading config from {}", path.display()))
    } else {
        Ok(Config::default())
    }
}

pub fn print_fingerprint() -> Result<()> {
    let identity = Identity::load_or_create(&data_dir())?;
    println!("{}", identity.fingerprint_hex());
    Ok(())
}

/// Print this machine's pairing invite: a `thekvm://` URL carrying the LAN
/// address and certificate fingerprint. The operator reads it aloud, sends
/// it, or scans the QR the UI renders from this same value; the other side
/// passes it to `pair` so the peer address never needs typing and the
/// certificate fingerprint is pinned from the start.
pub fn print_invite() -> Result<()> {
    let dir = data_dir();
    let config = load_local_config()?;
    let identity = Identity::load_or_create(&dir)?;
    let address = match kvm_protocol::invite::lan_address() {
        Some(addr) => format!("{addr}:{}", config.listen_port),
        None => {
            eprintln!("warning: no LAN address detected; share the fingerprint instead");
            String::new()
        }
    };
    println!(
        "{}",
        kvm_protocol::invite::build(&address, &identity.fingerprint_hex())?
    );
    Ok(())
}

/// Replace the local certificate/key identity while the daemon is offline.
/// Peers that accept this node must be paired again after the fingerprint
/// changes; peer records are retained because the remote identities remain
/// valid for outbound sessions.
pub async fn rotate_identity(confirmed: bool) -> Result<()> {
    if !confirmed {
        bail!(
            "identity rotation changes the certificate fingerprint; rerun with --yes after stopping the daemon"
        );
    }
    let dir = data_dir();
    if !dir.join("identity.cert").exists() || !dir.join("identity.key").exists() {
        bail!(
            "no existing identity found in {}; use fingerprint first",
            dir.display()
        );
    }
    if crate::control::request(dir.clone(), kvm_protocol::control::ControlRequest::Status)
        .await
        .is_ok()
    {
        bail!("stop the running daemon before rotating its identity");
    }
    let old = Identity::load_or_create(&dir)?;
    let rotated = Identity::rotate(&dir)?;
    println!("identity rotated");
    println!("old fingerprint: {}", old.fingerprint_hex());
    println!("new fingerprint: {}", rotated.fingerprint_hex());
    println!("re-pair peers that accept this machine before reconnecting");
    Ok(())
}

pub fn list_peers() -> Result<()> {
    let peers = PeerBook::load_or_create(&data_dir())?;
    if peers.peers.is_empty() {
        println!("no paired peers");
        return Ok(());
    }
    for peer in peers.peers {
        println!(
            "{}\t{}\t{}",
            peer.name,
            peer.fingerprint_hex,
            peer.address.as_deref().unwrap_or("-")
        );
    }
    Ok(())
}

/// Find receiver metadata on the local IPv4 LAN. Discovery is only a
/// convenience for the pairing UI/CLI; the returned fingerprint must still
/// be confirmed through the authenticated QUIC pairing exchange.
pub async fn discover(timeout_ms: u64) -> Result<()> {
    let peers = kvm_protocol::discovery::scan(Duration::from_millis(timeout_ms.max(1)))
        .await
        .context("scan local LAN")?;
    for (address, advertisement) in &peers {
        println!(
            "{}\t{}:{}\t{}",
            advertisement.node_name,
            address.ip(),
            address.port(),
            advertisement.fingerprint_hex
        );
    }
    if peers.is_empty() {
        println!("no TheKVM receivers discovered");
    }
    Ok(())
}

pub async fn unpair(fingerprint: &str) -> Result<()> {
    if !valid_fingerprint(fingerprint) {
        bail!("peer fingerprint must contain 64 hexadecimal characters");
    }
    let fingerprint = fingerprint.to_ascii_lowercase();

    // Prefer the running daemon so its in-memory authorization state is
    // revoked immediately and active sessions receive the cancellation
    // broadcast. Fall back to the state file for an offline daemon.
    match crate::control::request(
        data_dir(),
        kvm_protocol::control::ControlRequest::Unpair {
            fingerprint_hex: fingerprint.clone(),
        },
    )
    .await
    {
        Ok(kvm_protocol::control::ControlResponse::Unpaired { .. }) => {
            println!("revoked {fingerprint}");
            return Ok(());
        }
        Ok(kvm_protocol::control::ControlResponse::Error { message }) => bail!("{message}"),
        Ok(other) => bail!("unexpected daemon revoke response: {other:?}"),
        Err(_) => {}
    }

    let mut peers = PeerBook::load_or_create(&data_dir())?;
    if peers.unpin(&fingerprint)? {
        println!("revoked {fingerprint}");
    } else {
        println!("peer fingerprint was not paired: {fingerprint}");
    }
    Ok(())
}

fn valid_fingerprint(value: &str) -> bool {
    value.len() == 64 && value.bytes().all(|byte| byte.is_ascii_hexdigit())
}

/// Pin a peer into the running daemon's peer book, mirroring trust the
/// local user established elsewhere (the desktop UI code ceremony). Falls
/// back to the state file when the daemon is offline.
pub async fn pin_peer(fingerprint: &str, name: Option<&str>, address: Option<&str>) -> Result<()> {
    if !valid_fingerprint(fingerprint) {
        bail!("peer fingerprint must contain 64 hexadecimal characters");
    }
    let fingerprint_hex = fingerprint.to_ascii_lowercase();
    let clean_name = name.filter(|name| !name.trim().is_empty());
    let clean_address = address.filter(|address| !address.trim().is_empty());
    match crate::control::request(
        data_dir(),
        kvm_protocol::control::ControlRequest::PinPeer {
            fingerprint_hex: fingerprint_hex.clone(),
            node_name: clean_name.map(str::to_owned),
            address: clean_address.map(str::to_owned),
        },
    )
    .await
    {
        Ok(kvm_protocol::control::ControlResponse::Pinned { .. }) => {
            println!("pinned {fingerprint_hex}");
            return Ok(());
        }
        Ok(kvm_protocol::control::ControlResponse::Error { message }) => bail!("{message}"),
        Ok(other) => bail!("unexpected daemon pin response: {other:?}"),
        Err(_) => {}
    }

    let mut peers = PeerBook::load_or_create(&data_dir())?;
    peers.pin_with_address(
        clean_name.unwrap_or(&format!("peer-{}", &fingerprint_hex[..8])),
        fingerprint_hex.clone(),
        clean_address.map(str::to_owned),
    )?;
    println!("pinned {fingerprint_hex}");
    Ok(())
}

pub async fn status() -> Result<()> {
    match crate::control::request(data_dir(), kvm_protocol::control::ControlRequest::Status).await?
    {
        kvm_protocol::control::ControlResponse::Status(status) => {
            println!("{}", serde_json::to_string_pretty(&status)?);
            Ok(())
        }
        other => bail!("unexpected daemon status response: {other:?}"),
    }
}

/// List pairing requests that have completed the authenticated network
/// exchange and are waiting for this machine's local approval.
pub async fn pending_pairings() -> Result<()> {
    match crate::control::request(
        data_dir(),
        kvm_protocol::control::ControlRequest::ListPendingPairings,
    )
    .await?
    {
        kvm_protocol::control::ControlResponse::PendingPairings(pairings) => {
            println!("{}", serde_json::to_string_pretty(&pairings)?);
            Ok(())
        }
        other => bail!("unexpected pending-pairings response: {other:?}"),
    }
}

/// Approve or reject one incoming pairing request in the running daemon.
pub async fn decide_pairing(fingerprint: &str, approved: bool) -> Result<()> {
    if !valid_fingerprint(fingerprint) {
        bail!("peer fingerprint must contain 64 hexadecimal characters");
    }
    let fingerprint_hex = fingerprint.to_ascii_lowercase();
    let request = if approved {
        kvm_protocol::control::ControlRequest::ApprovePairing {
            fingerprint_hex: fingerprint_hex.clone(),
        }
    } else {
        kvm_protocol::control::ControlRequest::RejectPairing {
            fingerprint_hex: fingerprint_hex.clone(),
        }
    };
    match crate::control::request(data_dir(), request).await? {
        kvm_protocol::control::ControlResponse::PairingApproved { .. } if approved => {
            println!("approved pending pairing {fingerprint_hex}");
            Ok(())
        }
        kvm_protocol::control::ControlResponse::PairingRejected { .. } if !approved => {
            println!("rejected pending pairing {fingerprint_hex}");
            Ok(())
        }
        kvm_protocol::control::ControlResponse::Error { message } => bail!("{message}"),
        other => bail!("unexpected pairing decision response: {other:?}"),
    }
}

/// Print read-only platform and desktop-session capability checks.
pub fn doctor() -> Result<()> {
    println!("TheKVM platform diagnostics");
    for check in kvm_platform::diagnostics::checks() {
        println!(
            "[{}] {:<24} {}",
            if check.available { "ok" } else { "missing" },
            check.name,
            check.detail
        );
    }
    Ok(())
}

pub(crate) struct ConfigureOptions<'a> {
    pub(crate) device_name: Option<&'a str>,
    pub(crate) mode: Option<&'a str>,
    pub(crate) transport: Option<kvm_core::TransportProtocol>,
    pub(crate) allow_lock_screen_control: Option<bool>,
    /// Pre-login (boot/greeter) control; omission preserves. See
    /// `Config::allow_prelogin_auto_connect`.
    pub(crate) allow_prelogin_auto_connect: Option<bool>,
    pub(crate) listen_port: Option<u16>,
    pub(crate) layout_path: Option<&'a std::path::Path>,
    pub(crate) auto_connect_address: Option<&'a str>,
    pub(crate) clear_auto_connect: bool,
    pub(crate) clipboard_enabled: Option<bool>,
    pub(crate) clipboard_max_mb: Option<u32>,
    pub(crate) reverse_scroll: Option<bool>,
    pub(crate) auto_discover: Option<bool>,
    pub(crate) double_edge_style: Option<kvm_core::DoubleEdgeStyle>,
}

pub async fn configure(options: ConfigureOptions<'_>) -> Result<()> {
    let ConfigureOptions {
        device_name,
        mode,
        transport,
        allow_lock_screen_control,
        allow_prelogin_auto_connect,
        listen_port,
        layout_path,
        auto_connect_address,
        clear_auto_connect,
        clipboard_enabled,
        clipboard_max_mb,
        reverse_scroll,
        auto_discover,
        double_edge_style,
    } = options;
    let requested_mode = mode
        .map(|mode| match mode.to_ascii_lowercase().as_str() {
            "bidirectional" | "bi" => Ok(Mode::Bidirectional),
            "server-client" | "server_client" | "server" => Ok(Mode::ServerClient),
            "receiver-only" | "receiver_only" | "client-only" | "client_only" | "client" => {
                Ok(Mode::ClientOnly)
            }
            _ => Err(anyhow::anyhow!(
                "invalid mode {mode}; use bidirectional, server-client, or receiver-only"
            )),
        })
        .transpose()?;
    let dir = data_dir();
    let requested_layout = layout_path
        .map(|path| {
            let raw = std::fs::read_to_string(path)
                .with_context(|| format!("reading layout {}", path.display()))?;
            serde_json::from_str::<kvm_core::Layout>(&raw)
                .with_context(|| format!("decoding layout {}", path.display()))
        })
        .transpose()?;
    if clear_auto_connect && auto_connect_address.is_some() {
        bail!("auto-connect address cannot be set and cleared together");
    }
    if auto_connect_address.is_some_and(|address| address.trim().is_empty()) {
        bail!("auto-connect address cannot be empty");
    }

    // Prefer the running daemon so its in-memory policy changes together with
    // its persisted config. This is also what the UI uses through its CLI
    // fallback when a direct control connection was unavailable.
    match crate::control::request(
        dir.clone(),
        kvm_protocol::control::ControlRequest::SetConfig {
            device_name: device_name.map(str::to_owned),
            mode: requested_mode,
            allow_lock_screen_control,
            allow_prelogin_auto_connect,
            listen_port,
            layout: requested_layout.clone(),
            auto_connect_address: auto_connect_address.map(|address| address.trim().to_owned()),
            clear_auto_connect,
            clipboard_enabled,
            clipboard_max_mb,
            edge_mode: None,
            transport,
            reverse_scroll,
            auto_discover,
            double_edge_style,
            auto_connect_enabled: if clear_auto_connect {
                Some(false)
            } else if auto_connect_address.is_some() {
                Some(true)
            } else {
                None
            },
            manual_control_enabled: None,
            hotkey_switch_enabled: None,
        },
    )
    .await
    {
        Ok(kvm_protocol::control::ControlResponse::Applied { .. }) => {
            println!("configuration applied to running daemon");
            return Ok(());
        }
        Ok(kvm_protocol::control::ControlResponse::Error { message }) => bail!("{message}"),
        Ok(other) => bail!("unexpected daemon configuration response: {other:?}"),
        Err(_) => {}
    }

    let path = dir.join("config.json");
    let mut config = if path.exists() {
        Config::load(&path).context("loading config")?
    } else {
        Config::default()
    };
    let previous_mode = config.mode;
    let previous_name = config.device_name.clone();
    if let Some(mode) = requested_mode {
        config.mode = mode;
    }
    if let Some(device_name) = device_name {
        config.device_name = device_name.trim().to_owned();
    }
    if let Some(allow_lock_screen_control) = allow_lock_screen_control {
        config.allow_lock_screen_control = allow_lock_screen_control;
    }
    if let Some(allow_prelogin_auto_connect) = allow_prelogin_auto_connect {
        config.allow_prelogin_auto_connect = allow_prelogin_auto_connect;
    }
    if let Some(port) = listen_port {
        if port == 0 {
            bail!("listen port must be non-zero");
        }
        config.listen_port = port;
    }
    if let Some(layout) = requested_layout {
        config.layout = layout;
    }
    if clear_auto_connect {
        config.auto_connect_address = None;
        config.auto_connect_enabled = false;
    } else if let Some(address) = auto_connect_address {
        config.auto_connect_address = Some(address.trim().to_owned());
        config.auto_connect_enabled = true;
    }
    if let Some(enabled) = clipboard_enabled {
        config.clipboard_enabled = enabled;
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
    if let Some(max_mb) = clipboard_max_mb {
        if max_mb == 0 || max_mb > kvm_core::config::MAX_CLIPBOARD_MAX_MB {
            bail!(
                "clipboard limit must be 1..={} MB",
                kvm_core::config::MAX_CLIPBOARD_MAX_MB
            );
        }
        config.clipboard_max_mb = max_mb;
    }
    if transport.is_some() {
        // Transport is cemented to UDP: a stale CLI/UI asking for QUIC is
        // accepted for compatibility but never honored.
        config.transport = kvm_core::TransportProtocol::Udp;
    }
    config.save(&path).context("saving config")?;
    if config.mode != previous_mode {
        audit_event(
            &dir,
            &format!(
                "mode {previous_mode:?} -> {:?} via CLI file write",
                config.mode
            ),
        );
    }
    if config.device_name != previous_name {
        audit_event(
            &dir,
            &format!(
                "device renamed {previous_name:?} -> {:?} via CLI file write",
                config.device_name
            ),
        );
    }
    println!("saved {}", path.display());
    Ok(())
}

/// Pair with a peer using an explicit human confirmation of its fingerprint.
///
/// `address` accepts either a plain `ip:port` or a `thekvm://` invite. An
/// invite additionally pins the expected certificate fingerprint before any
/// trust is written, so a scanner/transcription error fails loudly instead
/// of pinning the wrong machine.
pub async fn pair(address: &str) -> Result<()> {
    let dir = data_dir();
    let config = load_local_config()?;
    let identity = Identity::load_or_create(&dir)?;
    let mut peers = PeerBook::load_or_create(&dir)?;
    let (target, invited_fingerprint) = match kvm_protocol::invite::parse(address) {
        Ok((invited_address, fingerprint)) if !invited_address.is_empty() => {
            (invited_address, Some(fingerprint))
        }
        Ok(_) => bail!("invite carries no address; enter the peer's LAN IP manually"),
        _ => (address.to_owned(), None),
    };
    let url = normalize_addr(&target)?;

    tracing::info!(peer = %url, local_fingerprint = %identity.fingerprint_hex(), "pairing");
    let endpoint = transport::make_client_endpoint(&identity)?;
    let conn = endpoint
        .connect(url, "thekvm")
        .context("connect")?
        .await
        .context("handshake")?;
    let remote_fingerprint = peer_fingerprint(&conn)?;
    if let Some(expected) = invited_fingerprint {
        if remote_fingerprint != expected {
            audit_event(
                &dir,
                &format!(
                    "pairing-invite-mismatch expected={expected} observed={remote_fingerprint} remote={url}"
                ),
            );
            bail!("peer's certificate does not match the invite fingerprint");
        }
    }
    let (mut send, mut recv) = conn.open_bi().await?;
    write_frame(
        &mut send,
        &WireMessage::PairRequest {
            node_name: local_node_name(&config),
            fingerprint_hex: identity.fingerprint_hex(),
            client_kind: kvm_core::ClientKind::Desktop,
            pairing_code: None,
        },
    )
    .await?;

    let challenge = read_frame(&mut recv)
        .await?
        .context("peer closed pairing stream")?;
    let (peer_name, challenged_fingerprint, challenged_code) = match challenge {
        WireMessage::PairChallenge {
            node_name,
            fingerprint_hex,
            verification_code,
            ..
        } => (node_name, fingerprint_hex, verification_code),
        WireMessage::Reject { reason } => bail!("peer rejected pairing: {reason}"),
        other => bail!("unexpected pairing response: {other:?}"),
    };
    if challenged_fingerprint != remote_fingerprint {
        bail!("peer fingerprint changed during pairing");
    }
    let local_fingerprint = identity.fingerprint_hex();
    let local_code =
        kvm_protocol::pairing::verification_code(&local_fingerprint, &remote_fingerprint);
    if let Some(challenged_code) = challenged_code {
        if challenged_code != local_code {
            audit_event(
                &data_dir(),
                &format!(
                    "pairing-verification-mismatch peer={remote_fingerprint} remote={}",
                    conn.remote_address()
                ),
            );
            bail!("peer's pairing verification code does not match this machine's derivation; the connection may be relayed");
        }
    }

    println!("Peer: {peer_name}");
    println!("Peer fingerprint: {remote_fingerprint}");
    println!("Pairing verification code: {local_code}");
    println!("Compare this code with the one shown on the other machine; they must be identical.");
    if !confirm_pairing()? {
        bail!("pairing cancelled");
    }

    write_frame(
        &mut send,
        &WireMessage::PairConfirm {
            server_fingerprint_hex: remote_fingerprint.clone(),
        },
    )
    .await?;
    match read_frame(&mut recv)
        .await?
        .context("peer closed pairing stream")?
    {
        WireMessage::Accepted { .. } => {
            peers.pin_with_address(peer_name, remote_fingerprint.clone(), Some(url.to_string()))?;
            println!("paired: {remote_fingerprint}");
            Ok(())
        }
        WireMessage::Reject { reason } => bail!("peer rejected pairing: {reason}"),
        other => bail!("unexpected pairing completion: {other:?}"),
    }
}

/// Complete a pairing ceremony on behalf of the logged-in UI. The UI has
/// already shown the certificate fingerprint and obtained explicit user
/// confirmation; the daemon repeats the network exchange with the daemon's
/// own identity so subsequent capture sessions are authorized correctly.
pub async fn pair_for_daemon(
    address: &str,
    expected_fingerprint: &str,
    peers: Arc<tokio::sync::RwLock<PeerBook>>,
) -> Result<String> {
    let dir = data_dir();
    let config = load_local_config()?;
    let identity = Identity::load_or_create(&dir)?;
    let url = normalize_addr(address)?;
    let endpoint = transport::make_client_endpoint(&identity)?;
    let conn = endpoint.connect(url, "thekvm").context("connect")?.await?;
    let remote_fingerprint = peer_fingerprint(&conn)?;
    if remote_fingerprint != expected_fingerprint {
        bail!("peer fingerprint changed before daemon pairing");
    }

    let (mut send, mut recv) = conn.open_bi().await?;
    write_frame(
        &mut send,
        &WireMessage::PairRequest {
            node_name: local_node_name(&config),
            fingerprint_hex: identity.fingerprint_hex(),
            client_kind: kvm_core::ClientKind::Desktop,
            pairing_code: None,
        },
    )
    .await?;
    let challenge = read_frame(&mut recv)
        .await?
        .context("peer closed pairing stream")?;
    let peer_name = match challenge {
        WireMessage::PairChallenge {
            node_name,
            fingerprint_hex,
            verification_code,
            ..
        } if fingerprint_hex == remote_fingerprint => {
            let local_fingerprint = identity.fingerprint_hex();
            let expected =
                kvm_protocol::pairing::verification_code(&local_fingerprint, &remote_fingerprint);
            if let Some(code) = verification_code {
                if code != expected {
                    audit_event(
                        &data_dir(),
                        &format!(
                            "pairing-verification-mismatch peer={remote_fingerprint} remote={}",
                            conn.remote_address()
                        ),
                    );
                    bail!("peer's pairing verification code does not match this machine's derivation; the connection may be relayed");
                }
            }
            node_name
        }
        WireMessage::Reject { reason } => bail!("peer rejected pairing: {reason}"),
        other => bail!("unexpected pairing response: {other:?}"),
    };
    write_frame(
        &mut send,
        &WireMessage::PairConfirm {
            server_fingerprint_hex: remote_fingerprint.clone(),
        },
    )
    .await?;
    match read_frame(&mut recv)
        .await?
        .context("peer closed pairing stream")?
    {
        WireMessage::Accepted { .. } => {
            peers.write().await.pin_with_address(
                peer_name,
                remote_fingerprint.clone(),
                Some(url.to_string()),
            )?;
            Ok(remote_fingerprint)
        }
        WireMessage::Reject { reason } => bail!("peer rejected pairing: {reason}"),
        other => bail!("unexpected pairing completion: {other:?}"),
    }
}

/// Test client: send a complete key press/release sequence.
pub async fn send_test(address: &str, usage: u16) -> Result<()> {
    let config = load_local_config()?;
    let identity = Identity::load_or_create(&data_dir())?;
    let peers = PeerBook::load_or_create(&data_dir())?;
    let (_conn, mut send, _recv, _motion_send, _capabilities) = connect_input(
        &identity,
        &peers,
        address,
        ConnectPolicy {
            node_name: &config.device_name,
            request_lock_screen: config.allow_lock_screen_control,
            mode: config.mode,
            clipboard_enabled: false,
            screen_geometry: local_screen_geometry(&config.layout),
            link_id: None,
            udp_motion: false,
        },
        None,
    )
    .await?;
    write_frame(
        &mut send,
        &WireMessage::Input(InputPacket {
            sequence: 1,
            event: InputEvent::Key(kvm_core::KeyEvent {
                usage,
                pressed: true,
                repeat: false,
            }),
        }),
    )
    .await?;
    write_frame(
        &mut send,
        &WireMessage::Input(InputPacket {
            sequence: 2,
            event: InputEvent::Key(kvm_core::KeyEvent {
                usage,
                pressed: false,
                repeat: false,
            }),
        }),
    )
    .await?;
    write_frame(&mut send, &WireMessage::ReleaseAll).await?;
    send.finish()?;
    tracing::info!(peer = %address, usage, "sent key press/release");
    Ok(())
}

/// Capture physical input and stream it to a paired peer.
pub async fn capture(address: &str) -> Result<()> {
    let config = load_local_config()?;
    let identity = Identity::load_or_create(&data_dir())?;
    let peers = PeerBook::load_or_create(&data_dir())?;
    // Do not grab physical devices until the peer has completed the
    // authenticated session handshake. A failed connection must never leave
    // the local desktop temporarily without its keyboard or mouse.
    let (mut priority_rx, mut motion_rx, capture_control) = start_capture(false, false)?;
    // Suppression watchdog for this process (see TASK_HEARTBEAT_MS).
    spawn_suppression_watchdog();
    stamp_task_heartbeat();
    let (conn, mut send, recv, motion_send, capabilities) = dial_session(
        &identity,
        &peers,
        address,
        ConnectPolicy {
            node_name: &config.device_name,
            request_lock_screen: config.allow_lock_screen_control,
            mode: config.mode,
            clipboard_enabled: config.clipboard_enabled,
            screen_geometry: local_screen_geometry(&config.layout),
            link_id: None,
            udp_motion: false,
        },
        None,
        &data_dir(),
    )
    .await?;
    let clipboard_enabled = capabilities.clipboard_enabled;
    let mut clipboard =
        start_clipboard_agent(clipboard_enabled, config.clipboard_max_bytes() as u64);
    let mut clipboard_revision = 0;
    let snapshot = capture_control.snapshot();
    send_state_sync(&mut send, snapshot.state).await?;
    capture_control.set_exclusive(true)?;
    let result = run_capture_stream(
        conn,
        send,
        recv,
        motion_send,
        &mut priority_rx,
        &mut motion_rx,
        snapshot.last_event_id,
        &mut clipboard,
        clipboard_enabled,
        &mut clipboard_revision,
        config.clipboard_max_bytes() as u64,
        capabilities.smooth_scroll,
        capabilities.pinch_zoom,
        config.reverse_scroll,
    )
    .await;
    // Keep local input usable after Ctrl+C, peer loss, or any protocol error.
    release_suppression(&capture_control, None);
    result
}

/// Capture physical input while retrying the QUIC session until Ctrl+C. This
/// is the command intended for a user-session startup entry on the controller
/// machine; the target daemon may boot earlier, reboot independently, or be
/// temporarily absent from the LAN.
///
/// MWB node semantics: the upfront dial proves reachability and mutual trust
/// (the status only claims `established` after the handshake accepts), then
/// the child routes topologically — local input stays local until a screen
/// edge is crossed, and crossings drive the linked peer. Nothing ever
/// freezes: both computers stay usable, both directions, one shared cursor
/// each way. Drive episodes dial fresh per crossing over the verified link.
///
/// `link_id` is the administrative epoch both sides share (minted by the UI
/// that the user pressed Connect on; the station side dials back with the
/// same value). A rejection naming a banned epoch ends the child instead of
/// retrying: the other side ended the link on purpose.
/// Read the daemon-owned identity the supervising UI pipes on stdin with
/// `--identity-stdin`: two hex lines (certificate DER, then key DER).
/// Blocking I/O runs off the async runtime; a 15s cap keeps a forgotten
/// pipe from hanging the child forever instead of failing loudly.
async fn read_identity_stdin() -> Result<Identity> {
    let material = tokio::task::spawn_blocking(|| {
        use std::io::Read as _;
        let mut text = String::new();
        std::io::stdin().read_to_string(&mut text).map(|_| text)
    });
    let text = tokio::time::timeout(Duration::from_secs(15), material)
        .await
        .context("identity stdin read timed out (UI must pipe two hex lines)")?
        .context("identity stdin read failed")??;
    let mut lines = text.lines();
    let cert_der = kvm_protocol::pairing::hex_decode(lines.next().unwrap_or_default())
        .context("decode daemon identity certificate")?;
    let key_der = kvm_protocol::pairing::hex_decode(lines.next().unwrap_or_default())
        .context("decode daemon identity key")?;
    Identity::from_der(cert_der, key_der).context("adopt daemon identity")
}

static SUPERVISED_BY_UI: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

fn mint_epoch_id() -> u64 {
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

/// Merge the local user peer book and the system daemon peer book so address
/// healing and trust resolution always see the union of pinned peers.
fn load_merged_peer_book(dir: &std::path::Path) -> PeerBook {
    let mut merged = PeerBook::load_or_create(dir).unwrap_or_default();
    let sys_dir = system_data_dir();
    if sys_dir != dir {
        if let Ok(sys_book) = PeerBook::load_or_create(&sys_dir) {
            for peer in sys_book.peers {
                if !merged.is_pinned(&peer.fingerprint_hex) {
                    merged.peers.push(peer);
                } else if peer.address.is_some() {
                    if let Some(existing) = merged
                        .peers
                        .iter_mut()
                        .find(|p| p.fingerprint_hex == peer.fingerprint_hex)
                    {
                        if existing.address.is_none() {
                            existing.address = peer.address;
                        }
                    }
                }
            }
        }
    }
    merged
}

/// Persist a verified peer address across both local state files and the
/// running daemon (via `PinPeer` / `SetConfig`), so future startups and
/// re-connections dial the healed IP immediately.
async fn persist_verified_auto_connect(dir: &std::path::Path, fingerprint: &str, address: &str) {
    note_peer_address(dir, fingerprint, address);
    let sys_dir = system_data_dir();
    if sys_dir != dir {
        note_peer_address(&sys_dir, fingerprint, address);
    }
    let peer_name = load_merged_peer_book(dir)
        .peers
        .into_iter()
        .find(|p| p.fingerprint_hex.eq_ignore_ascii_case(fingerprint))
        .map(|p| p.name)
        .filter(|n| !n.trim().is_empty());
    if let Ok(mut config) = load_local_config() {
        if config.auto_connect_enabled
            && config.mode != Mode::ClientOnly
            && config.auto_connect_address.as_deref() != Some(address)
        {
            config.auto_connect_address = Some(address.to_owned());
            let _ = config.save(&dir.join("config.json"));
        }
    }
    for candidate_dir in daemon_control_candidates(dir) {
        let _ = tokio::time::timeout(
            Duration::from_millis(500),
            crate::control::request(
                candidate_dir,
                kvm_protocol::control::ControlRequest::PinPeer {
                    fingerprint_hex: fingerprint.to_owned(),
                    node_name: peer_name.clone(),
                    address: Some(address.to_owned()),
                },
            ),
        )
        .await;
    }
}

/// Heal a stale or missing peer address using history-based peer identity
/// (pinned certificate `fingerprint_hex` + `name` from `PeerBook`):
/// 1. Live or recent inbound session on our daemon from the pinned peer,
/// 2. LAN discovery scan (subnet broadcast + `/24` unicast sweep) matched by
///    pinned `fingerprint_hex` (or `node_name` + pinned `fingerprint_hex`),
/// 3. OS hostname / mDNS / DNS resolution (`<name>:42110` and `<name>.local:42110`).
async fn heal_peer_address(
    dir: &std::path::Path,
    peers: &PeerBook,
    current_address: &str,
) -> Option<String> {
    let host = current_address
        .split(':')
        .next()
        .unwrap_or(current_address)
        .trim();
    // Identify which pinned peer(s) we are trying to reach.
    let target_peer = peers
        .peers
        .iter()
        .find(|p| p.address.as_deref() == Some(current_address))
        .or_else(|| {
            peers.peers.iter().find(|p| {
                p.address
                    .as_deref()
                    .is_some_and(|stored| stored.split(':').next() == Some(host))
            })
        })
        .or_else(|| peers.peers.first());
    let target_fp = target_peer.map(|p| p.fingerprint_hex.as_str());
    let target_name = target_peer.map(|p| p.name.as_str());

    let matches_target = |fp: &str, name: &str| -> bool {
        if let Some(wanted_fp) = target_fp {
            if fp.eq_ignore_ascii_case(wanted_fp) {
                return true;
            }
        }
        if let Some(wanted_name) = target_name {
            if !wanted_name.is_empty()
                && name.eq_ignore_ascii_case(wanted_name)
                && peers.is_pinned(fp)
            {
                return true;
            }
        }
        peers.is_pinned(fp)
    };

    // 1. Check in-process inbound registries and running daemon Status.
    for session in list_inbound_links() {
        if matches_target(&session.fingerprint_hex, &session.node_name)
            && !session.address.is_empty()
            && session.address != current_address
        {
            return Some(session.address);
        }
    }
    for recent in recent_inbound_links() {
        if matches_target(&recent.fingerprint_hex, &recent.node_name)
            && !recent.address.is_empty()
            && recent.address != current_address
        {
            return Some(recent.address);
        }
    }
    for candidate_dir in daemon_control_candidates(dir) {
        if let Ok(Ok(kvm_protocol::control::ControlResponse::Status(status))) =
            tokio::time::timeout(
                Duration::from_millis(300),
                crate::control::request(
                    candidate_dir,
                    kvm_protocol::control::ControlRequest::Status,
                ),
            )
            .await
        {
            for session in &status.sessions {
                if matches_target(&session.fingerprint_hex, &session.node_name)
                    && !session.address.is_empty()
                    && session.address != current_address
                {
                    return Some(session.address.clone());
                }
            }
            for recent in &status.recent_inbound {
                if matches_target(&recent.fingerprint_hex, &recent.node_name)
                    && !recent.address.is_empty()
                    && recent.address != current_address
                {
                    return Some(recent.address.clone());
                }
            }
        }
    }

    // 2. Active LAN discovery scan (broadcast + /24 unicast sweep).
    if let Ok(found) = kvm_protocol::discovery::scan(Duration::from_millis(750)).await {
        // Exact target fingerprint match first.
        if let Some(wanted_fp) = target_fp {
            if let Some((addr, _)) = found.iter().find(|(addr, adv)| {
                adv.fingerprint_hex.eq_ignore_ascii_case(wanted_fp)
                    && addr.to_string() != current_address
            }) {
                return Some(addr.to_string());
            }
        }
        // Target name + pinned fingerprint match next, then any pinned peer.
        if let Some((addr, _)) = found.iter().find(|(addr, adv)| {
            matches_target(&adv.fingerprint_hex, &adv.node_name)
                && addr.to_string() != current_address
        }) {
            return Some(addr.to_string());
        }
    }

    // 3. History-based hostname / mDNS resolution (`<name>:42110`, `<name>.local:42110`).
    let mut candidate_names = Vec::new();
    if let Some(name) = target_name.filter(|n| !n.trim().is_empty()) {
        candidate_names.push(name.trim().to_owned());
    }
    for peer in &peers.peers {
        let n = peer.name.trim();
        if !n.is_empty() && !candidate_names.iter().any(|c| c.eq_ignore_ascii_case(n)) {
            candidate_names.push(n.to_owned());
        }
    }
    for name in candidate_names {
        for host_query in [
            format!("{name}:{DEFAULT_PORT}"),
            format!("{name}.local:{DEFAULT_PORT}"),
        ] {
            let resolved = tokio::task::spawn_blocking(move || {
                use std::net::ToSocketAddrs;
                host_query.to_socket_addrs().ok().and_then(|mut addrs| {
                    addrs.find(|a| a.is_ipv4() && !a.ip().is_loopback() && !a.ip().is_unspecified())
                })
            })
            .await
            .ok()
            .flatten();
            if let Some(addr) = resolved {
                let addr_str = addr.to_string();
                if addr_str != current_address {
                    return Some(addr_str);
                }
            }
        }
    }

    None
}

/// Exponential reconnect backoff for the fixed-peer `connect` loop:
/// 1s, 2s, 4s, 8s, 16s, then capped at 30s, with deterministic ±20%
/// jitter (derived from the attempt count) so a mesh of supervised
/// children does not retry in lockstep against a recovering peer.
/// Reset to zero attempts on every successful dial (the loop owns
/// that). Pure for tests. The old fixed 1s loop plus a full
/// heal (status probes + discovery sweep + DNS) per retry burned
/// CPU and LAN traffic forever against a dead peer.
fn reconnect_backoff(attempts: u64) -> Duration {
    let shift = attempts.saturating_sub(1).min(5) as u32;
    let base_ms = (1000u64 << shift).min(30_000);
    // 0..=4 mapped to -20%..=+20% in 10% steps.
    let jitter_steps = attempts.wrapping_mul(37) % 5;
    let factor = 80 + jitter_steps * 10;
    Duration::from_millis(base_ms * factor / 100)
}

pub async fn connect(
    address: Option<&str>,
    link_id: Option<u64>,
    identity_stdin: bool,
) -> Result<()> {
    SUPERVISED_BY_UI.store(identity_stdin, std::sync::atomic::Ordering::Relaxed);
    let adopted_identity = if identity_stdin {
        Some(read_identity_stdin().await?)
    } else {
        None
    };
    let dir = data_dir();
    // The daemon mints a supervised pre-login child's epoch and tracks its
    // lease by that exact value; a fresh epoch minted inside the child would
    // make the daemon's handoff blind. Keep the epoch for the life of this
    // process and let a remote ban end it (the daemon respawns).
    let keep_epoch = std::env::var_os("THEKVM_KEEP_EPOCH").is_some();
    let initial_address = address
        .map(str::trim)
        .filter(|a| !a.is_empty())
        .map(str::to_owned)
        .or_else(|| {
            load_local_config()
                .ok()
                .and_then(|c| c.auto_connect_address)
                .filter(|a| !a.trim().is_empty())
        })
        .or_else(|| {
            load_merged_peer_book(&dir)
                .peers
                .into_iter()
                .find_map(|p| p.address)
                .filter(|a| !a.trim().is_empty())
        });
    let mut address = match initial_address {
        Some(addr) => addr,
        None => {
            let peers = load_merged_peer_book(&dir);
            if peers.peers.is_empty() {
                let identity = match &adopted_identity {
                    Some(id) => id.clone(),
                    None => Identity::load_or_create(&dir)?,
                };
                return connect_topology(None, identity).await;
            }
            // Pinned peer exists without a stored IP: start with a placeholder
            // and let `heal_peer_address` resolve it on the first iteration.
            format!("0.0.0.0:{DEFAULT_PORT}")
        }
    };
    let mut link_id = Some(link_id.unwrap_or_else(mint_epoch_id));
    eprintln!("THEKVM_STATUS dialing {address}");
    let mut retry_attempts: u64 = 0;
    loop {
        let identity = match &adopted_identity {
            Some(identity) => identity.clone(),
            None => Identity::load_or_create(&dir)?,
        };
        let peers = load_merged_peer_book(&dir);
        let config = load_local_config()?;
        if address.starts_with("0.0.0.0:") {
            if let Some(fresh) = heal_peer_address(&dir, &peers, &address).await {
                tracing::info!(healed = %fresh, "resolved pinned peer address via discovery/history");
                address = fresh;
                eprintln!("THEKVM_STATUS dialing {address}");
            }
        }
        let dial_started = std::time::Instant::now();
        match dial_session(
            &identity,
            &peers,
            &address,
            ConnectPolicy {
                node_name: &config.device_name,
                request_lock_screen: config.allow_lock_screen_control,
                mode: config.mode,
                clipboard_enabled: config.clipboard_enabled,
                screen_geometry: truthful_local_geometry(&config.layout),
                link_id,
                udp_motion: true, // UDP cemented: every dial offers motion fast path
            },
            None,
            &dir,
        )
        .await
        {
            Ok((conn, mut send, _recv, _motion_send, capabilities)) => {
                retry_attempts = 0;
                let peer_fp = peer_fingerprint(&conn)?.to_ascii_lowercase();
                if let Some(geometry) = capabilities.screen_geometry {
                    remember_peer_geometry(&dir, &peer_fp, geometry);
                }
                persist_verified_auto_connect(&dir, &peer_fp, &address).await;
                let link = TopologyLink {
                    fingerprint: peer_fp.clone(),
                    address: address.clone(),
                    link_id,
                };
                spawn_link_lease(peer_fp.clone(), address.clone(), link_id);
                // No process-global UDP sender is armed here: topology
                // episodes build their own per-session sender at open
                // (see arm_udp_motion_sender / spawn_episode_driver),
                // which is what makes parked-session resumes in a mesh
                // send to the right peer with the right epoch key.
                tracing::info!(
                    peer = %address,
                    elapsed_ms = dial_started.elapsed().as_millis() as u64,
                    "linked input session",
                );
                let _ = write_frame(&mut send, &WireMessage::ReleaseAll).await;
                let _ = send.finish();
                store_warm_link(&conn, &link.fingerprint);
                let active_epoch = link_id;
                let peer_ended = {
                    let conn = conn.clone();
                    async move {
                        loop {
                            match conn.accept_bi().await {
                                Ok((mut send, mut recv)) => match read_frame(&mut recv).await {
                                    Ok(Some(WireMessage::LinkEnded { link_id: ended_id })) => {
                                        let _ = send.finish();
                                        // Ignore LinkEnded frames for a different
                                        // (superseded) epoch during double-Connect tie-break.
                                        if ended_id.is_some()
                                            && active_epoch.is_some()
                                            && ended_id != active_epoch
                                        {
                                            continue;
                                        }
                                        tracing::info!(
                                            ?ended_id,
                                            "peer ended the link on the live association"
                                        );
                                        return Some(ended_id);
                                    }
                                    _ => continue,
                                },
                                Err(_) => return None,
                            }
                        }
                    }
                };
                eprintln!("THEKVM_STATUS established {address}");
                let outcome = tokio::select! {
                    result = connect_topology(Some(link), identity) => EitherOutcome::Topology(result),
                    ended = peer_ended => EitherOutcome::PeerEnded(ended),
                };
                enum EitherOutcome {
                    Topology(Result<()>),
                    PeerEnded(Option<Option<u64>>),
                }
                match outcome {
                    EitherOutcome::PeerEnded(Some(ended_id)) => {
                        eprintln!(
                            "THEKVM_STATUS ended peer disconnected {}",
                            ended_id
                                .map(|id| id.to_string())
                                .unwrap_or_else(|| "none".into())
                        );
                        return Ok(());
                    }
                    EitherOutcome::PeerEnded(None) => {
                        // The peer rebooted, shut down, locked/unlocked, or its
                        // network blipped (no explicit LinkEnded was sent).
                        // Stay alive and auto-reconnect as soon as it returns!
                        tracing::info!(
                            peer = %address,
                            "peer connection closed (reboot or network drop); waiting to auto-reconnect"
                        );
                        eprintln!(
                            "THEKVM_STATUS waiting peer restarting or offline — reconnecting automatically…"
                        );
                        if !keep_epoch {
                            link_id = Some(mint_epoch_id());
                        }
                    }
                    EitherOutcome::Topology(Ok(())) => return Ok(()),
                    EitherOutcome::Topology(Err(error)) => {
                        if is_link_ended_rejection(&error) && link_id.is_some_and(link_ended) {
                            eprintln!("THEKVM_STATUS {}", ban_ended_status(link_id));
                            return Err(error);
                        }
                        tracing::warn!(%error, peer = %address, "topology loop exited with error; auto-reconnecting");
                        eprintln!("THEKVM_STATUS waiting {error:#}");
                        if !keep_epoch {
                            link_id = Some(mint_epoch_id());
                        }
                    }
                }
            }
            Err(error) => {
                if is_link_ended_rejection(&error) {
                    if link_id.is_some_and(link_ended) {
                        eprintln!("THEKVM_STATUS {}", ban_ended_status(link_id));
                        return Err(error);
                    }
                    // The daemon owns this epoch (pre-login child): a remote
                    // ban is final, so exit and let the daemon respawn a child
                    // with a fresh epoch it can track.
                    if keep_epoch {
                        eprintln!(
                            "THEKVM_STATUS epoch ended remotely; exiting for the daemon to respawn"
                        );
                        return Err(error);
                    }
                    // Remote ban from an earlier epoch before restart: mint a
                    // fresh epoch and retry automatically.
                    link_id = Some(mint_epoch_id());
                }
                if is_link_declined_rejection(&error) {
                    eprintln!("THEKVM_STATUS ended {error:#}");
                    return Err(error);
                }
                retry_attempts += 1;
                if retry_attempts == 1 || retry_attempts.is_multiple_of(30) {
                    tracing::warn!(%error, peer = %address, attempt = retry_attempts, backoff_secs = reconnect_backoff(retry_attempts).as_secs(), "peer unavailable; backing off before retry");
                }
                eprintln!("THEKVM_STATUS waiting {error:#}");
                // Heal changed local IP via discovery / history-based name + pinned key.
                if let Some(fresh) = heal_peer_address(&dir, &peers, &address).await {
                    tracing::info!(
                        old = %address,
                        fresh = %fresh,
                        "healed peer IP address via discovery/history; switching target"
                    );
                    address = fresh;
                    eprintln!("THEKVM_STATUS dialing {address}");
                    continue;
                }
            }
        }

        tokio::select! {
            _ = tokio::time::sleep(reconnect_backoff(retry_attempts)) => {},
            _ = tokio::signal::ctrl_c() => {
                eprintln!("THEKVM_STATUS ended interrupted");
                return Ok(());
            }
        }
    }
}

#[allow(clippy::too_many_arguments)]
#[cfg(target_os = "windows")]
async fn run_windows_service_controller(
    identity: Identity,
    peers: Arc<tokio::sync::RwLock<PeerBook>>,
    revoked_peers: tokio::sync::broadcast::Sender<String>,
    address: String,
    node_name: String,
    request_lock_screen: bool,
    mode: Mode,
    screen_geometry: Option<ScreenGeometry>,
    reverse_scroll: bool,
    layout: kvm_core::Layout,
    double_style: kvm_core::DoubleEdgeStyle,
) -> Result<()> {
    // Suppression watchdog for this process (see TASK_HEARTBEAT_MS).
    spawn_suppression_watchdog();
    stamp_task_heartbeat();
    // Capture-helper retries back off instead of hammering the interactive
    // session every 2 seconds forever: 2s, 5s, 10s, 30s cap. A permanently
    // failing capture path (e.g. Secure Desktop key transfer broken) must
    // not burn the session trying in a tight loop.
    let mut retry_backoff = Duration::from_secs(2);
    loop {
        let capture_result =
            tokio::task::spawn_blocking(move || ServiceCaptureProxy::create(request_lock_screen))
                .await;
        let mut capture = match capture_result {
            Ok(Ok(capture)) => {
                retry_backoff = Duration::from_secs(2);
                capture
            }
            Ok(Err(error)) => {
                tracing::warn!(%error, "Windows service capture helpers unavailable; retrying in {}s", retry_backoff.as_secs());
                tokio::select! {
                    _ = shutdown_notifier().notified() => return Ok(()),
                    _ = tokio::time::sleep(retry_backoff) => {
                        retry_backoff = (retry_backoff * 2).min(Duration::from_secs(30));
                        continue;
                    }
                }
            }
            Err(error) => {
                tracing::warn!(%error, "Windows capture-helper task failed; retrying in {}s", retry_backoff.as_secs());
                tokio::select! {
                    _ = shutdown_notifier().notified() => return Ok(()),
                    _ = tokio::time::sleep(retry_backoff) => {
                        retry_backoff = (retry_backoff * 2).min(Duration::from_secs(30));
                        continue;
                    }
                }
            }
        };
        let mut state = CapturedState::default();

        let mut address = address.clone();
        loop {
            if prelogin_must_yield() {
                // Yield to the logged-in desktop (its topology child owns
                // capture; at a bare login with no app yet, local input is
                // simply free) and drop `ServiceCaptureProxy` so no
                // duplicate low-level hooks remain.
                let _ = capture.set_exclusive(false);
                return Ok(());
            }
            let peer_book = peers.read().await.clone();
            match connect_input(
                &identity,
                &peer_book,
                &address,
                ConnectPolicy {
                    node_name: &node_name,
                    request_lock_screen,
                    mode,
                    clipboard_enabled: false,
                    screen_geometry,
                    link_id: None,
                    udp_motion: false,
                },
                None,
            )
            .await
            {
                Ok((connection, mut send, recv, motion_send, capabilities)) => {
                    let peer_fingerprint = peer_fingerprint(&connection)?;
                    note_peer_address(&data_dir(), &peer_fingerprint, &address);
                    let snapshot = state.snapshot();
                    send_state_sync(&mut send, snapshot.state).await?;
                    // Edge-gated greeter driving (MWB parity at the lock
                    // screen): capture starts NON-exclusive, so the
                    // native greeter cursor moves freely on THIS desktop
                    // and only an edge push (EdgeRouter handoff) parks/
                    // hides it and streams to the peer. The old blanket
                    // exclusive capture trapped the greeter cursor at the
                    // centre from the moment of connect — the local
                    // machine could only drive the peer, never its own
                    // lock screen, until the link was torn down. Without
                    // an arrangement (no router) the legacy exclusive
                    // stream remains the only honest behaviour.
                    let router = EdgeRouter::new(layout.clone()).ok().map(|mut router| {
                        if let Some(geometry) = truthful_local_geometry(&layout)
                            .or(screen_geometry)
                        {
                            router.adopt_local_screen_size(geometry.width, geometry.height);
                        }
                        // Double edge only (product rule): the wrap-around
                        // desk discipline everywhere, greeter included.
                        router.set_edge_mode(kvm_core::EdgeMode::Double);
                        router.set_double_style(double_style);
                        router.set_return_hold(Duration::from_millis(0));
                        router.set_handoff_grace(Duration::from_millis(40));
                        router
                    });
                    if router.is_some() {
                        let _ = capture.set_exclusive(false);
                    } else {
                        tracing::warn!(
                            "service controller has no screen arrangement; falling back to exclusive greeter capture"
                        );
                        capture.set_exclusive(true)?;
                    }
                    let result = run_windows_service_capture_stream(
                        connection,
                        send,
                        recv,
                        motion_send,
                        &mut capture,
                        &mut state,
                        peer_fingerprint,
                        capabilities.smooth_scroll,
                        capabilities.pinch_zoom,
                        capabilities.screen_geometry,
                        reverse_scroll,
                        revoked_peers.clone(),
                        router,
                    )
                    .await;
                    let _ = capture.set_exclusive(false);
                    let helpers_closed = result.as_ref().err().is_some_and(|error| {
                        matches!(
                            error.to_string().as_str(),
                            "capture helpers closed" | "interactive Windows session changed"
                        )
                    });
                    if helpers_closed {
                        break;
                    }
                    if result.as_ref().err().is_some_and(|error| {
                        error.to_string() == "privileged controller peer was revoked"
                    }) {
                        return Ok(());
                    }
                    if let Err(error) = result {
                        tracing::warn!(%error, peer = %address, "Windows service input session lost; retrying");
                    } else {
                        return Ok(());
                    }
                }
                Err(error) => {
                    tracing::warn!(%error, peer = %address, "Windows service peer unavailable; retrying");
                    if let Some(fresh) = heal_peer_address(&data_dir(), &peer_book, &address).await
                    {
                        tracing::info!(old = %address, fresh = %fresh, "Windows service controller healed peer IP");
                        address = fresh;
                    }
                }
            }

            tokio::select! {
                _ = shutdown_notifier().notified() => return Ok(()),
                _ = tokio::time::sleep(Duration::from_secs(2)) => {}
            }
        }
    }
}

#[cfg(target_os = "windows")]
#[allow(clippy::too_many_arguments)]
async fn run_windows_service_capture_stream(
    connection: quinn::Connection,
    mut send: quinn::SendStream,
    recv: quinn::RecvStream,
    mut motion_send: Option<quinn::SendStream>,
    capture: &mut ServiceCaptureProxy,
    state: &mut CapturedState,
    peer_fingerprint: String,
    peer_smooth: bool,
    peer_pinch: bool,
    peer_geometry: Option<ScreenGeometry>,
    reverse_scroll: bool,
    revoked_peers: tokio::sync::broadcast::Sender<String>,
    mut router: Option<EdgeRouter>,
) -> Result<()> {
    SERVICE_CONTROLLER_ACTIVE.store(true, std::sync::atomic::Ordering::Relaxed);
    // Peer replies that change drive state: the receiver-hop
    // HandoffRequest (Mint's visible cursor pushed back across its
    // edge — authoritative for the RETURN, the sender-side router
    // ReturnHome is the local mirror) and stream end. Everything else
    // (clipboard is off on this controller link) is drained silently.
    #[derive(Debug)]
    enum PeerSignal {
        HandoffRequest {
            x: u32,
            y: u32,
            dx: i32,
            dy: i32,
            screen_geometry: Option<ScreenGeometry>,
        },
        Closed,
    }
    let (peer_tx, mut peer_rx) = tokio::sync::mpsc::unbounded_channel::<PeerSignal>();
    let response_drain = tokio::spawn(async move {
        let mut recv = recv;
        loop {
            match read_frame(&mut recv).await {
                Ok(Some(WireMessage::HandoffRequest {
                    x,
                    y,
                    dx,
                    dy,
                    screen_geometry,
                    ..
                })) => {
                    if peer_tx
                        .send(PeerSignal::HandoffRequest {
                            x,
                            y,
                            dx,
                            dy,
                            screen_geometry,
                        })
                        .is_err()
                    {
                        break;
                    }
                }
                Ok(Some(WireMessage::Reject { .. })) => {
                    let _ = peer_tx.send(PeerSignal::Closed);
                    break;
                }
                Ok(Some(_)) => {}
                _ => {
                    let _ = peer_tx.send(PeerSignal::Closed);
                    break;
                }
            }
        }
    });

    let mut sequence = 0u64;
    let mut keep_alive = tokio::time::interval(Duration::from_secs(5));
    keep_alive.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    let mut session_check = tokio::time::interval(Duration::from_secs(1));
    session_check.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    let mut revoked_rx = revoked_peers.subscribe();
    let mut wheel_debt = WheelDowngrade::default();
    // Legacy pinch-expansion hold for old peers (this stream has the
    // live capture state, so a physically held Ctrl is never stolen).
    let mut pinch_held = false;
    // Edge-gated drive state (see run_windows_service_controller): with
    // a router, capture starts LOCAL (native greeter cursor free) and
    // only an EdgeRouter handoff parks it and streams here; without
    // one the legacy always-exclusive stream drives from connect.
    let mut drive_active = router.is_none();
    let mut drive_target: Option<ScreenId> = None;
    let mut seeded = false;
    let mut truth: Option<(u32, u32)> = None;
    let local_dims: Option<(u32, u32)> = router.as_ref().and_then(|r| {
        r.layout()
            .screen(r.local_screen())
            .map(|s| (s.width, s.height))
    });
    let mut reclaim = NativeReclaim::default();
    let result: Result<()> = loop {
        tokio::select! {
            biased;
            event = capture.recv() => match event {
                Some(crate::windows_helper::ServiceCaptureEvent::Input(event)) => {
                    // Drive-task heartbeat (see TASK_HEARTBEAT_MS).
                    stamp_task_heartbeat();
                    // ---- routing: local vs driving (EdgeRouter) ----
                    let mut forward_events: Vec<InputEvent> = Vec::new();
                    if let Some(router) = router.as_mut() {
                        if !drive_active {
                            // Native reclaim at the greeter: while the
                            // peer drives THIS lock screen in, sustained
                            // physical input under fresh echo growth ends
                            // the inbound session softly (link survives;
                            // the peer may re-drive on its next push).
                            // The capture helpers stream EchoCount home
                            // and the fold below keeps the platform
                            // counter truthful for the predicate.
                            let echo_now =
                                kvm_platform::capture::inbound_while_driving_count();
                            if reclaim.on_native_event(&event, echo_now, std::time::Instant::now())
                                && drop_inbound_link(&peer_fingerprint)
                            {
                                tracing::info!(
                                    peer = %peer_fingerprint,
                                    "native input reclaim at lock screen (service controller); ended peer drive softly"
                                );
                            }
                        }
                        match router.route(event) {
                            RoutedEvent::Local(local_event) => {
                                if drive_active {
                                    forward_events.push(local_event);
                                }
                                // Local: native input owns this desktop;
                                // forward nothing, record nothing.
                            }
                            RoutedEvent::Forward { event: fwd, .. } => {
                                if drive_active {
                                    forward_events.push(fwd);
                                }
                            }
                            RoutedEvent::Handoff {
                                target,
                                target_x,
                                target_y,
                                event: handoff_event,
                                edge,
                                ..
                            } => {
                                if drive_active || target == router.local_screen() {
                                    // Unexpected mid-drive/second handoff:
                                    // keep driving the current peer.
                                } else {
                                    let target_fp_ok = router
                                        .screen(target)
                                        .and_then(|s| s.peer_fingerprint.clone())
                                        .is_some_and(|fp| {
                                            fp.eq_ignore_ascii_case(&peer_fingerprint)
                                        });
                                    // Truth gate on helper-measured truth:
                                    // the visible greeter cursor must
                                    // actually sit at the exit border (the
                                    // router integrates deltas; a stale
                                    // seed must never open a drive from
                                    // mid-screen). No truth yet = trust
                                    // the router (its seed came from the
                                    // same truth stream).
                                    let truth_ok = truth.is_none_or(|(tx, ty)| {
                                        let (w, h) = local_dims.unwrap_or((0, 0));
                                        let slack = i64::from(kvm_core::EDGE_PUSH_PX) + 4;
                                        match edge {
                                            kvm_core::Edge::Right => {
                                                i64::from(tx)
                                                    >= i64::from(w.saturating_sub(1))
                                                        .saturating_sub(slack)
                                            }
                                            kvm_core::Edge::Left => i64::from(tx) <= slack,
                                            kvm_core::Edge::Bottom => {
                                                i64::from(ty)
                                                    >= i64::from(h.saturating_sub(1))
                                                        .saturating_sub(slack)
                                            }
                                            kvm_core::Edge::Top => i64::from(ty) <= slack,
                                        }
                                    });
                                    if !target_fp_ok || !truth_ok {
                                        tracing::info!(
                                            ?target,
                                            ?edge,
                                            target_fp_ok,
                                            truth_ok,
                                            "service controller crossing refused; staying local at greeter"
                                        );
                                        let _ = router.restore_local(target);
                                        park_inside(router, edge);
                                    } else {
                                        match capture.set_exclusive(true) {
                                            Ok(()) => {
                                                let handed = handoff_wire_target(
                                                    router,
                                                    target,
                                                    target_x,
                                                    target_y,
                                                    peer_geometry,
                                                );
                                                let begin: Result<()> = match handed {
                                                    Ok((target_name, hx, hy, wire)) => {
                                                        match write_frame(
                                                            &mut send,
                                                            &WireMessage::PointerHandoff {
                                                                screen_id: target.0,
                                                                target_name,
                                                                x: hx,
                                                                y: hy,
                                                                screen_geometry: wire,
                                                            },
                                                        )
                                                        .await
                                                        {
                                                            Ok(()) => send_state_sync(
                                                                &mut send,
                                                                state.snapshot().state,
                                                            )
                                                            .await,
                                                            Err(error) => Err(error.into()),
                                                        }
                                                    }
                                                    Err(error) => Err(error),
                                                };
                                                match begin {
                                                    Ok(()) => {
                                                        tracing::info!(
                                                            ?target,
                                                            ?edge,
                                                            target_x,
                                                            target_y,
                                                            "service controller edge crossing at greeter; driving peer"
                                                        );
                                                        drive_active = true;
                                                        drive_target = Some(target);
                                                        forward_events.push(handoff_event);
                                                    }
                                                    Err(error) => {
                                                        tracing::warn!(
                                                            %error,
                                                            "service controller handoff send failed; staying local"
                                                        );
                                                        let _ = capture.set_exclusive(false);
                                                        let _ = router.restore_local(target);
                                                        park_inside(router, edge);
                                                    }
                                                }
                                            }
                                            Err(error) => {
                                                tracing::warn!(
                                                    %error,
                                                    "service controller exclusive capture failed; staying local"
                                                );
                                                let _ = router.restore_local(target);
                                                park_inside(router, edge);
                                            }
                                        }
                                    }
                                }
                            }
                            RoutedEvent::ReturnHome { from, edge, .. } => {
                                if drive_active {
                                    tracing::info!(
                                        ?from,
                                        ?edge,
                                        "service controller edge return at greeter; control is local"
                                    );
                                    // Release BEFORE the warp (same-stream
                                    // order in the helper: suppression off,
                                    // then the landing warp sticks).
                                    let _ = capture.set_exclusive(false);
                                    let (lx, ly) = router.cursor_position();
                                    capture.warp_cursor(lx, ly);
                                    let _ = write_frame_bounded(
                                        &mut send,
                                        &WireMessage::ReleaseAll,
                                        Duration::from_millis(300),
                                    )
                                    .await;
                                    drive_active = false;
                                    drive_target = None;
                                    *state = CapturedState::default();
                                    pinch_held = false;
                                }
                            }
                        }
                    } else {
                        forward_events.push(event);
                    }
                    // ---- send pipeline (unchanged tiers) ----
                    let mut send_failed: Option<anyhow::Error> = None;
                    'forward: for fwd in forward_events {
                    let physical_ctrl = state.keys.contains(&HID_LEFT_CTRL);
                    let keys_held = !state.keys.is_empty();
                    let mut event_send_failed: Option<anyhow::Error> = None;
                    let event = apply_reverse_scroll(fwd, reverse_scroll);
                    for out in pinch_for_send(event, peer_pinch, physical_ctrl, &mut pinch_held) {
                        state.record(out);
                        let Some(outgoing) =
                            outgoing_wheel_event(out, peer_smooth, &mut wheel_debt)
                        else {
                            // Sub-detent touchpad debt kept, nothing sent.
                            continue;
                        };
                        sequence = sequence.wrapping_add(1);
                        // Tiered sends (freeze-proofing, both OSes): motion
                        // drops on a 120ms stall instead of wedging this
                        // privileged loop with suppression held; wheel rides
                        // the motion lane under the same rule as the
                        // topology arm (see `wheel_use_lane`) and drops
                        // best-effort otherwise, so scrolls never
                        // head-of-line-block clicks. Key/button presses stay
                        // reliable below; releases reconcile via state sync
                        // (a lost release is a stuck key).
                        let lane = match outgoing {
                            InputEvent::MouseMove { .. } => motion_send.as_mut(),
                            InputEvent::Wheel(_) | InputEvent::SmoothWheel { .. }
                                if wheel_use_lane(
                                    motion_send.is_some(),
                                    keys_held,
                                    pinch_held,
                                ) =>
                            {
                                motion_send.as_mut()
                            }
                            _ => None,
                        };
                        let send_result = match outgoing {
                            InputEvent::MouseMove { .. } => {
                                // Motion lane when negotiated (see
                                // open_episode_stream); everything else
                                // stays ordered on the episode stream.
                                let stream = match lane {
                                    Some(motion) => motion,
                                    None => &mut send,
                                };
                                send_motion_best_effort(stream, sequence, outgoing)
                                    .await
                                    .map(|_| ())
                            }
                            InputEvent::Wheel(_)
                            | InputEvent::SmoothWheel { .. } => {
                                // Lane when the rule allows (see above),
                                // else best-effort on the episode stream:
                                // a stalled stream drops a superseded
                                // scroll instead of wedging clicks behind
                                // an 800ms reliable write.
                                let stream = match lane {
                                    Some(motion) => motion,
                                    None => &mut send,
                                };
                                send_motion_best_effort(stream, sequence, outgoing)
                                    .await
                                    .map(|_| ())
                            }
                            // Keys/buttons (and the synthetic pinch Ctrl)
                            // ride the bounded episode stream: the old
                            // unbounded write pended forever on a
                            // half-dead association and stalled this whole
                            // privileged loop with suppression held — motion
                            // kept best-effort gliding while clicks/keys
                            // wedged, the Win-Win freeze shape. Releases
                            // take the generous path and reconcile with a
                            // state sync on stall (a lost release strands
                            // the hold remotely); presses drop the event
                            // and keep driving on stall, like the
                            // topology arm.
                            _ => {
                                if outgoing.is_release() {
                                    match send_release(&mut send, sequence, outgoing).await {
                                        Ok(true) => Ok(()),
                                        Ok(false) => {
                                            let sync_state = state.snapshot().state;
                                            let _ = send_state_sync(&mut send, sync_state).await;
                                            tracing::warn!(
                                                "service release stalled; reconciled with state sync"
                                            );
                                            Ok(())
                                        }
                                        Err(error) => Err(error),
                                    }
                                } else {
                                    match send_input(&connection, &mut send, sequence, outgoing)
                                        .await
                                    {
                                        Ok(_) => Ok(()),
                                        Err(error) => Err(error),
                                    }
                                }
                            }
                        };
                        if let Err(error) = send_result {
                            event_send_failed = Some(error);
                            break;
                        }
                    }
                    if let Some(error) = event_send_failed {
                        send_failed = Some(error);
                        break 'forward;
                    }
                    }
                    if let Some(error) = send_failed {
                        break Err(error);
                    }
                }
                Some(crate::windows_helper::ServiceCaptureEvent::CursorPos(x, y)) => {
                    truth = Some((x, y));
                    if let Some(router) = router.as_mut() {
                        if !drive_active {
                            if !seeded {
                                if router.set_local_cursor_position(x, y).is_ok() {
                                    seeded = true;
                                    tracing::info!(
                                        x,
                                        y,
                                        "service controller cursor seeded from greeter truth"
                                    );
                                }
                            } else {
                                // Re-seed when the visible cursor was
                                // moved by someone else (peer drive-in
                                // injection the capture hooks count as
                                // echo, not native deltas): a >96px jump
                                // from the router's tracked point is
                                // never native integration drift.
                                let (rx, ry) = router.local_cursor_position();
                                if rx.abs_diff(x) > 96 || ry.abs_diff(y) > 96 {
                                    let _ = router.set_local_cursor_position(x, y);
                                }
                            }
                        }
                    }
                }
                Some(crate::windows_helper::ServiceCaptureEvent::EchoCount(count)) => {
                    // Relayed peer-echo growth: fold it into this
                    // process's platform counter so the shared
                    // inbound-while-driving signal stays truthful for
                    // every consumer here (auto-yield probes, reclaim).
                    kvm_platform::capture::note_inbound_echo(count);
                }
                Some(crate::windows_helper::ServiceCaptureEvent::HelpersClosed) | None => {
                    break Err(anyhow::anyhow!("capture helpers closed"));
                }
            },
            peer_signal = peer_rx.recv() => match peer_signal {
                    Some(PeerSignal::HandoffRequest {
                        x,
                        y,
                        dx,
                        dy,
                        screen_geometry,
                    }) => {
                    if drive_active {
                        tracing::info!(
                            x,
                            y,
                            dx,
                            dy,
                            "service controller receiver-hop return at greeter; control is local"
                        );
                        let _ = capture.set_exclusive(false);
                        if let Some(router) = router.as_mut() {
                            if let Some(from) = drive_target {
                                let _ = router.restore_local(from);
                            }
                            if let Some((w, h)) = local_dims {
                                let local_geometry = ScreenGeometry {
                                    screen_id: router.local_screen().0,
                                    width: w,
                                    height: h,
                                };
                                let (mx, my) =
                                    remap_position(x, y, screen_geometry, local_geometry);
                                let lx = (i64::from(mx) + i64::from(dx))
                                    .clamp(0, i64::from(w.saturating_sub(1).max(1))) as u32;
                                let ly = (i64::from(my) + i64::from(dy))
                                    .clamp(0, i64::from(h.saturating_sub(1).max(1))) as u32;
                                let _ = router.place_local_cursor(lx, ly);
                                capture.warp_cursor(lx, ly);
                            }
                        }
                        let _ = write_frame_bounded(
                            &mut send,
                            &WireMessage::ReleaseAll,
                            Duration::from_millis(300),
                        )
                        .await;
                        drive_active = false;
                        drive_target = None;
                        *state = CapturedState::default();
                        pinch_held = false;
                    }
                }
                Some(PeerSignal::Closed) | None => {
                        break Err(anyhow::anyhow!("peer closed the input session"));
                    }
                },
                _ = keep_alive.tick() => {
                    // Drive-task heartbeat (see TASK_HEARTBEAT_MS).
                    stamp_task_heartbeat();
                    // Bounded (freeze-proofing): an unbounded Ping pends
                    // forever on a half-dead association and stalls this
                    // whole loop behind it.
                    match write_frame_bounded(
                        &mut send,
                        &WireMessage::Ping { nonce: sequence },
                        Duration::from_secs(2),
                    )
                    .await
                    {
                        Ok(true) => {}
                        Ok(false) => break Err(anyhow::anyhow!("keep-alive ping stalled")),
                        Err(error) => break Err(error.into()),
                    }
                }
                _ = session_check.tick() => {
                    if prelogin_must_yield() {
                        break Ok(());
                    }
                    if capture.session_changed() {
                        break Err(anyhow::anyhow!("interactive Windows session changed"));
                    }
                }
                revoked = revoked_rx.recv() => match revoked {
                    Ok(fingerprint) if fingerprint == peer_fingerprint => {
                        break Err(anyhow::anyhow!("privileged controller peer was revoked"));
                    }
                    Ok(_) => {}
                    Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => {}
                    Err(tokio::sync::broadcast::error::RecvError::Closed) => {}
                },
                _ = shutdown_notifier().notified() => {
                    break Ok(());
                }
            }
        };

    let _ = write_frame(&mut send, &WireMessage::ReleaseAll).await;
    let _ = send.finish();
    response_drain.abort();
    result
}

/// Capture input locally and activate the peer occupying the next configured
/// screen when the logical pointer crosses an edge. This is deliberately a
/// separate path from the fixed-peer diagnostic command: it keeps connection
/// establishment out of the capture backend and makes topology decisions in
/// one stateful router.
///
/// `link` carries a verified logical link (from an upfront dial): the child
/// then drives ONLY that peer — MWB switches solely to connected machines.
/// Without a link the child dials whatever the arrangement names (legacy
/// standalone use; the desktop UI always links).
/// Hot-apply edge mode, entry style and screen placement from config.json
/// into a running topology child. Identity, role, transport and clipboard
/// policy are never touched here: the peer verified this link under the
/// identity fields, and changing them under a live handshake would break
/// the name checks that route every handoff. A placement edit waits until
/// no drive is active — a drive finishes under the arrangement it entered.
/// Reports `edge-applied` on stderr so the supervising UI can end its
/// apply spinner on truth instead of a timer.
fn apply_live_topology_config(
    dir: &std::path::Path,
    config: &mut Config,
    router: &mut EdgeRouter,
    bytes_seen: &mut Option<Vec<u8>>,
    pending_layout: &mut Option<kvm_core::Layout>,
) {
    let path = dir.join("config.json");
    match std::fs::read(&path) {
        Ok(bytes) => {
            if bytes_seen.as_deref() != Some(bytes.as_slice()) {
                *bytes_seen = Some(bytes);
                match Config::load(&path) {
                    Ok(parsed) => {
                        let mut applied = false;
                        if parsed.edge_mode != config.edge_mode {
                            tracing::info!(
                                edge_mode = ?parsed.edge_mode,
                                "topology edge mode hot-applied"
                            );
                            config.edge_mode = parsed.edge_mode;
                            router.set_edge_mode(parsed.edge_mode);
                            applied = true;
                        }
                        if parsed.double_edge_style != config.double_edge_style {
                            tracing::info!(
                                double_style = ?parsed.double_edge_style,
                                "topology entry style hot-applied"
                            );
                            config.double_edge_style = parsed.double_edge_style;
                            router.set_double_style(parsed.double_edge_style);
                            applied = true;
                        }
                        if parsed.layout != config.layout {
                            tracing::info!("topology screen placement change pending");
                            config.layout = parsed.layout.clone();
                            *pending_layout = Some(parsed.layout);
                        }
                        if applied {
                            report_edge_applied(config);
                        }
                    }
                    Err(error) => {
                        tracing::warn!(%error, "topology config watch skipped an unreadable file");
                    }
                }
            }
        }
        Err(error) => {
            if bytes_seen.is_some() {
                tracing::debug!(
                    %error,
                    "topology config watch could not read; keeping live policy"
                );
                *bytes_seen = None;
            }
        }
    }
    // An edit that landed while a drive was active waits here, retried on
    // every tick until the drive finishes under the arrangement it entered.
    if let Some(layout) = pending_layout.clone() {
        match router.set_layout(layout) {
            Ok(()) => {
                tracing::info!("topology screen placement hot-applied");
                *pending_layout = None;
            }
            Err(reason) => {
                tracing::debug!(%reason, "placement change waits for the active drive to finish");
            }
        }
    }
}

/// Tell the supervising UI which discipline is live, so its apply spinner
/// ends on truth instead of a timer.
fn report_edge_applied(config: &Config) {
    let mode = match config.edge_mode {
        kvm_core::EdgeMode::Single => "single",
        kvm_core::EdgeMode::Double => "double",
    };
    let style = match config.double_edge_style {
        kvm_core::DoubleEdgeStyle::Mirror => "mirror",
    };
    eprintln!("THEKVM_STATUS edge-applied {mode} {style}");
}

async fn connect_topology(link: Option<TopologyLink>, identity: Identity) -> Result<()> {
    let dir = data_dir();
    // Machine-readable progress for a supervising UI (which pipes stderr):
    // edge-ready when capture runs, driving <screen> while a peer owns the
    // pointer, local when control is here, waiting <reason> while retrying,
    // ended on shutdown. The UI must only claim edge mode is live after
    // `edge-ready`; anything earlier is still starting.
    eprintln!("THEKVM_STATUS dialing edge");
    // The arrangement may not exist yet (fresh pairing): wait for it instead
    // of exiting, reloading the config every few seconds, so starting edge
    // mode and then arranging the screens just starts working with no
    // restart and no extra click. A linked child additionally waits for the
    // linked peer's screen (the supervisor adopts the live fingerprint on
    // `established`, healing ghost pins with no restart either).
    let (mut config, mut router) = loop {
        let mut config = Config::load(&dir.join("config.json"))
            .with_context(|| format!("loading topology config from {}", dir.display()))?;
        // Self-screen repair. A saved multi-node grid can outlive an
        // identity change (or be copied from another machine): the slot
        // marked `self_screen` then carries a PEER fingerprint and no slot
        // represents this computer, so the local daemon has no left/right
        // neighbour and every incoming crossing is refused. Make the self
        // slot local again before the router is built.
        if let Ok(me) =
            Identity::load_or_create(&dir).map(|id| id.fingerprint_hex().to_ascii_lowercase())
        {
            let book = PeerBook::load_or_create(&dir).ok();
            let names: std::collections::HashMap<String, String> = book
                .as_ref()
                .map(|book| {
                    book.peers
                        .iter()
                        .map(|peer| (peer.fingerprint_hex.to_ascii_lowercase(), peer.name.clone()))
                        .collect()
                })
                .unwrap_or_default();
            let mut repaired = false;
            if let Some(id) = config.layout.self_screen {
                let own_name = config.device_name.clone();
                if let Some(screen) = config.layout.screens.iter_mut().find(|s| s.id == id) {
                    // The self slot must have NO peer fingerprint and the
                    // real device name. A saved multi-node grid often has
                    // both wrong (name = fingerprint prefix of the local
                    // identity): a handoff naming this computer by its
                    // device name is then "unknown screen" and the cursor
                    // stays on Mint. Repair on either symptom.
                    let fp_wrong = screen.peer_fingerprint.is_some();
                    let name_wrong = screen.name != own_name;
                    if fp_wrong || name_wrong {
                        screen.peer_fingerprint = None;
                        screen.name = own_name;
                        repaired = true;
                        tracing::warn!(
                            screen = ?id,
                            fingerprint = %me,
                            "repaired self screen identity in saved arrangement"
                        );
                    }
                }
            }
            // Peer slots likewise: use the peer book's real name, never a
            // fingerprint prefix, so a handoff addressed to that name lands.
            for screen in config.layout.screens.iter_mut() {
                if let Some(fp) = screen.peer_fingerprint.as_deref() {
                    if let Some(name) = names.get(&fp.to_ascii_lowercase()) {
                        if !name.trim().is_empty() && screen.name != *name {
                            screen.name = name.clone();
                        }
                    }
                }
            }
            // The linked desktop peer is the one crossing must reach. Stale
            // grid columns can place it on the far right while an old,
            // offline peer sits where the wrap-around lands, so pushing the
            // LEFT edge never reaches the real peer. In a repaired grid put
            // the auto-connect peer immediately LEFT of self (the other
            // machine arranges us on its right, so the two views mirror),
            // and line any other peers up to the right.
            // Never collapse a saved spatial mesh to a pair: the
            // retain/reposition below is a two-machine repair only.
            if repaired && config.layout.screens.len() <= 2 {
                if let (Some(book), Some(id), Some(address)) = (
                    book.as_ref(),
                    config.layout.self_screen,
                    config.auto_connect_address.as_deref(),
                ) {
                    if let (Some(primary), Some((self_x, self_y))) = (
                        peer_fingerprint_for_address(book, address),
                        config.layout.screen(id).map(|s| (s.x, s.y)),
                    ) {
                        // Mirror Double means BOTH horizontal edges lead to
                        // the linked peer. Stale entries from an old grid
                        // must not own the other edge: with more than one
                        // arranged peer `single_peer_screen()` is None and
                        // the right edge falls through to an offline machine.
                        // Keep only self + the linked peer in this repaired
                        // view (the saved file is untouched).
                        config.layout.screens.retain(|screen| {
                            screen.id == id
                                || screen
                                    .peer_fingerprint
                                    .as_deref()
                                    .is_some_and(|fp| fp.eq_ignore_ascii_case(&primary))
                        });
                        if let Some(screen) = config
                            .layout
                            .screens
                            .iter_mut()
                            .find(|screen| screen.id != id)
                        {
                            screen.x = self_x - 1;
                            screen.y = self_y;
                        }
                        tracing::warn!(
                            peer = %primary,
                            x = self_x - 1,
                            "repaired grid: both facing edges lead to the linked peer"
                        );
                    }
                }
            }
        }
        // Adopt the dims the last verified link heard from this peer (see
        // remember_peer_geometry) BEFORE the first crossing exists: config
        // fallback dims land entry insets, edge thresholds, and return
        // heights on a screen that does not exist. Advisory only — never
        // persisted to the user config, and a live Hello re-teaches the
        // same values once a session opens.
        if let Some(link) = &link {
            if let Some((width, height)) = cached_peer_geometry(&dir, &link.fingerprint) {
                if let Some(screen) = config.layout.screens.iter_mut().find(|screen| {
                    screen.peer_fingerprint.as_deref() == Some(link.fingerprint.as_str())
                }) {
                    if screen.width != width || screen.height != height {
                        tracing::info!(
                            peer = %link.fingerprint,
                            configured_width = screen.width,
                            configured_height = screen.height,
                            width,
                            height,
                            "peer geometry cache applied before the first crossing"
                        );
                        screen.width = width;
                        screen.height = height;
                    }
                }
            }
        }
        let linked =
            link.as_ref().is_none_or(|link| {
                config.layout.screens.iter().any(|screen| {
                    screen.peer_fingerprint.as_deref() == Some(link.fingerprint.as_str())
                })
            });
        match EdgeRouter::new(config.layout.clone()) {
            Ok(router) if linked => break (config, router),
            Ok(_) => {
                let waiting_for = link
                    .as_ref()
                    .map(|link| link.address.as_str())
                    .unwrap_or("?");
                tracing::info!(%waiting_for, "topology waiting for the linked screen to be arranged");
                eprintln!("THEKVM_STATUS waiting linked computer not arranged yet — adopting it…");
            }
            Err(error) => {
                tracing::warn!(%error, "topology has no screen arrangement yet; waiting for one");
                eprintln!(
                    "THEKVM_STATUS waiting no screen arrangement yet — arrange the linked screens first ({error})"
                );
            }
        }
        tokio::select! {
            _ = tokio::time::sleep(Duration::from_secs(1)) => {},
            _ = tokio::signal::ctrl_c() => {
                eprintln!("THEKVM_STATUS ended interrupted");
                return Ok(());
            }
        }
    };
    // Real geometry BEFORE the seed (Deskflow getShape parity): the
    // crossing edge must sit on the visible edge. A layout in fallback
    // dims while the pointer lives in physical ones fires crossings the
    // user sees as "far from any edge" — on either computer. Once per
    // process: the per-event truth feed below only re-pins the cursor,
    // never the dims.
    // Return hysteresis (see EdgeRouter::set_return_hold /
    // set_handoff_grace): the router's own rule stays the pure,
    // event-only one for every unit test, and the live driver arms the
    // wall-clock windows here. Without them a crossing dies to its own
    // echo: the entry lands one inset inside the peer's facing edge, so
    // the crossing's fling tail and the natural pull-back that brings
    // the physical mouse back to the desk both overflow that edge
    // within a few hundred ms — the "exits mid-screen" snap-back. A
    // deliberate shove back out holds the boundary far longer than
    // either window, so returning home still feels immediate. 100ms
    // (down from 180): the 28px sustained-overflow rule already eats
    // brushes, so the hold only needs to cover the crossing fling tail —
    // shorter holds make deliberate returns feel instant (MWB parity)
    // without re-arming the snap-back. Grace 150ms (down from 400): the
    // same 28px rule carries the anti-flap weight now, so rapid
    // show-off re-crossings (several per second) pass at once instead
    // of queueing behind the old window. No count or time caps beyond
    // these two sub-second windows: deliberate motion always crosses.
    router.set_return_hold(Duration::from_millis(0));
    router.set_handoff_grace(Duration::from_millis(40));
    match kvm_platform::capture::screen_size() {
        Ok(Some((width, height))) => match router.adopt_local_screen_size(width, height) {
            Some((w, h)) => {
                tracing::info!(width = w, height = h, "topology local geometry measured")
            }
            None => tracing::warn!("measured screen size rejected; keeping configured geometry"),
        },
        Ok(None) => {
            tracing::debug!("platform did not expose a screen size; keeping configured geometry")
        }
        Err(error) => tracing::debug!(%error, "could not query screen size"),
    }
    match kvm_platform::capture::current_cursor_position() {
        Ok(Some((x, y))) => {
            if let Err(error) = router.set_local_cursor_position(x, y) {
                tracing::debug!(%error, "could not seed topology cursor position");
            } else {
                // Proves the first-launch sync: every crossing tracks
                // relative motion from HERE, so a wrong seed puts the
                // first handoff mid-screen while later ones (re-synced by
                // warps) look fine.
                tracing::info!(x, y, "topology cursor seeded from OS position");
            }
        }
        Ok(None) => tracing::debug!("platform did not expose an initial cursor position"),
        Err(error) => tracing::debug!(%error, "could not query initial cursor position"),
    }
    // The Settings edge discipline applies from the first crossing: the
    // router starts in the configured Single/Double mode and entry
    // style, and the toggles only affect later handoffs through a fresh
    // child.
    router.set_edge_mode(config.edge_mode);
    router.set_double_style(config.double_edge_style);
    tracing::info!(edge_mode = ?config.edge_mode, double_style = ?config.double_edge_style, "topology edge discipline");
    // Episodes advertise the ADOPTED router geometry (real measured dims),
    // never the configured fallback: the peer maps every entry point
    // against this. Plus publish it for the headless daemon sidecar.
    let local_geometry = local_screen_geometry(router.layout());
    publish_local_geometry(&router);
    let peers = PeerBook::load_or_create(&dir)?;
    // The face every episode dial presents. This MUST be the same identity
    // the startup verify used (daemon-owned via --identity-stdin for
    // supervised children): 0.8.0 verified as one face and drove as another,
    // so the peer accepted the link and then rejected every crossing.
    tracing::info!(
        fingerprint = identity.fingerprint_hex(),
        "topology driving identity"
    );
    // Topology mode preserves local input until an edge transition is actually
    // selected. Once a remote screen owns the pointer, the platform backend is
    // switched to exclusive capture until control returns or the session dies.
    // Parked drive stream: the last episode's accepted stream, kept across
    // edge returns so the next push costs one Handoff frame instead of a
    // dial (Deskflow always-ready parity without any protocol change).
    let mut parked: Option<TopologySession> = None;
    // Pre-warm one drive stream BEFORE capture starts (nothing queued yet,
    // so a slow/dead peer cannot stall the hook): the first crossing then
    // costs one Handoff frame instead of a dial plus just-in-time receiver
    // provisioning. Bounded and best effort — a miss just means the first
    // push opens cold like before.
    if let Some(link) = link.as_ref() {
        let prewarm = prewarm_link_stream(
            &identity,
            &peers,
            &config,
            &router,
            link,
            &dir,
            local_geometry,
        );
        parked = match tokio::time::timeout(Duration::from_secs(5), prewarm).await {
            Ok(Ok(session)) => session,
            Ok(Err(error)) => {
                // The peer deliberately ended this epoch: exit now instead
                // of parking at edge-ready as a zombie that rejects every
                // later push. The UI redials on the peer's fresh epoch.
                eprintln!("THEKVM_STATUS {}", ban_ended_status(link.link_id));
                return Err(error);
            }
            Err(_) => {
                tracing::debug!("pre-warm timed out; first push opens cold");
                None
            }
        };
    }
    let (mut priority_rx, mut motion_rx, capture_control) = start_capture(false, true)?;
    // The suppression watchdog (see TASK_HEARTBEAT_MS) distinguishes a
    // live task from a wedged one by this stamp: start it here, on every
    // hot-path tick below, so a stall is provable within seconds.
    spawn_suppression_watchdog();
    stamp_task_heartbeat();
    let mut active: Option<TopologySession> = None;
    let mut clipboard = start_clipboard_agent(
        config.clipboard_enabled,
        config.clipboard_max_bytes() as u64,
    );
    let mut clipboard_enabled = config.clipboard_enabled;
    let mut clipboard_revision = 0u64;
    // CB-09: revive the persisted latest copy (if any) so a reconnect
    // delivers it as the initial paste; absent/corrupt → empty.
    let (queued_text, queued_files) = load_clipboard_queue(&dir);
    let mut latest_clipboard: Option<String> = queued_text;
    // Last observed local image paste (see latest_clipboard): sent as
    // the initial image when the next episode opens.
    let mut latest_image: Option<ImagePaste> = None;
    // Last observed local file copy (CB-04): sent as the initial file
    // paste when the next episode opens (copy-then-cross).
    let mut latest_files: Option<Vec<(String, Vec<u8>)>> = queued_files;
    // Which clipboard flavor is CURRENT (0 text, 1 image, 2 files). Only
    // this one rides the initial paste; sending text plus a stale file list
    // made the peer apply the files last and lose the newer text on every
    // crossing.
    let mut latest_flavor: u8 = if latest_clipboard.is_some() {
        0
    } else if latest_files.is_some() {
        2
    } else {
        0
    };
    // Initial-paste snapshot for episode opens, rebuilt ONLY when a
    // latest_* slot is replaced (pointer-keyed check each iteration —
    // three pointer compares, no payload copies). The old code cloned
    // the full text/image/files payload into every event's context
    // (hundreds/s while driving): under RAM pressure that memcpy +
    // allocator churn on the drive task read as motion lag. The
    // snapshot holds the previous payloads alive, so a replacement
    // allocation can never reuse a still-referenced address and fool
    // the key.
    let mut initial_snapshot = ClipboardInitial::default();
    let mut initial_snapshot_key: (usize, usize, usize) = (usize::MAX, usize::MAX, usize::MAX);
    let clipboard_max_bytes = config.clipboard_max_bytes() as u64;
    // Open chunked-paste assembly for this link (see ClipboardAssembly):
    // at most one transfer buffers at a time, bounded by the cap above.
    let mut clipboard_assembly = ClipboardAssembly::default();
    // Open file-list assembly for this link (see FilesAssembly).
    let mut files_assembly = FilesAssembly::new();
    // Open chunked-IMAGE assembly alongside (see ImageAssembly).
    let mut image_assembly = ImageAssembly::default();
    let mut discarded_event_barrier = 0u64;
    let mut last_transfer: Option<std::time::Instant> = None;
    let mut last_failed_episode: Option<std::time::Instant> = None;
    // Consecutive un-sent inputs on the live episode (see the stall
    // breaker in the Forward arm): a dead network ends the episode in
    // drops, never in per-event stalls with suppression held.
    let mut send_strikes: u32 = 0;
    // Wall clock of the first strike in the current run (see the stall
    // breaker in the Forward arm): a dead network ends the episode in
    // drops sustained over seconds, never in per-event stalls.
    let mut send_stall_since: Option<std::time::Instant> = None;
    // Last OS-pointer truth resync (see handle_topology_event): throttles
    // the GetCursorPos/query_pointer read to 20Hz so motion stays cheap.
    let mut last_resync: Option<std::time::Instant> = None;
    let mut last_dims_check: Option<std::time::Instant> = None;
    // Last backend-census journal line (see the keep-alive tick).
    let mut last_census_log: Option<std::time::Instant> = None;
    // Last peer-app heartbeat on the active episode (see Progress): None
    // until the first Pong, so legacy peers that never Pong keep today's
    // behavior instead of tripping the watchdog.
    let mut last_peer_progress: Option<std::time::Instant> = None;
    // Consecutive active-episode Pings with no Pong answer. Clock-free
    // starvation proof: twelve unanswered Pings (~60s) means the peer app
    // is not reading the episode stream — every released version answers
    // Pings since 0.1.0, so this cannot be a healthy old peer. Covers
    // the None-forever hole (Pong never arrives, e.g. drain wedged at
    // drive start) that the timestamp watchdog above cannot see.
    let mut unacked_pings: u32 = 0;
    // Whether local-input suppression is currently requested for a drive.
    // Every release clears it; the keep-alive reaper heals any hold that
    // outlives its drive (the total-freeze class).
    let mut suppression_requested = false;
    // Inbound-while-driving baseline (see TopologyEventContext): the
    // divert/echo count when the current drive started. Growth while a
    // drive is active is the peer driving us back — auto-yield fires.
    let mut divert_baseline = 0u64;
    // Native-presence reclaim state (see NativeReclaim): seeded at the
    // live echo count so a peer drive from before this loop started can
    // never be claimed as fresh growth.
    let mut native_reclaim = NativeReclaim {
        seen_echo: kvm_platform::capture::inbound_while_driving_count(),
        ..NativeReclaim::default()
    };
    // Per-probe watermark for the same counters: the probe ticks compare
    // the growth SINCE THE LAST TICK (a rate), while the per-event path
    // above compares growth since the drive started (it cannot see a rate
    // because it runs per event). Seeded at the live count so nothing
    // that happened before this loop is ever attributed to a drive.
    let mut divert_seen = kvm_platform::capture::inbound_while_driving_count();
    // Inbound INPUT-ACTIVITY baselines for the yield probe (see
    // inbound_inputs_growth): per-peer input-event totals from the
    // last probe. `inbound_baselines_fresh` is cleared on every
    // handoff so the first probe of a drive only records — input the
    // peer sent on an OLDER drive can never fire a new crossing.
    let mut inbound_baseline: std::collections::HashMap<String, u64> =
        std::collections::HashMap::new();
    let mut inbound_baselines_fresh = true;
    // Last auto-yield to an inbound drive (see yield_cooling_down):
    // fresh yields refuse new handoffs briefly so opposite-edge
    // holding cannot ping-pong the drive.
    let mut last_yield: Option<std::time::Instant> = None;
    // Idle-dual arbitration stamps (see probe_inbound_yield): last event
    // forwarded to the peer, and last inbound activity growth observed.
    // Both idle 5s with the peer driving us ends our drive (both local).
    let mut last_outbound_input: Option<std::time::Instant> = None;
    let mut last_inbound_growth_at: Option<std::time::Instant> = None;
    let mut local_wheel_dropped = 0u64;
    let mut sequence = 0u64;
    // Stashed motion-channel event: the burst fold below stops at the
    // first non-move (wheel) and parks it here for the next iteration,
    // so folding never reorders wheels past motion.
    let mut motion_pending: Option<CapturedEvent> = None;
    let mut keep_alive = tokio::time::interval(Duration::from_secs(5));
    keep_alive.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    // Live settings bridge (see apply_live_topology_config): the app mirrors
    // its settings into this child's config.json, so Single/Double, entry
    // style and screen placement follow a running session with no relink.
    let mut config_watch = tokio::time::interval(Duration::from_millis(500));
    config_watch.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    let config_path = dir.join("config.json");
    let mut config_meta_seen: Option<(std::time::SystemTime, u64)> =
        std::fs::metadata(&config_path)
            .ok()
            .and_then(|m| Some((m.modified().ok()?, m.len())));
    let mut config_bytes_seen: Option<Vec<u8>> = std::fs::read(&config_path).ok();
    let mut pending_layout: Option<kvm_core::Layout> = None;
    let mut yield_probe = tokio::time::interval(Duration::from_millis(300));
    yield_probe.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    // Idle auto-home (see Config::idle_home_secs): a drive the local user
    // stopped touching parks itself and returns control home. Only ticks
    // while a drive is active, so an idle link costs nothing.
    let idle_home_secs = config.idle_home_secs;
    let mut idle_home_tick = tokio::time::interval(Duration::from_secs(1));
    idle_home_tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    let control_dirs = daemon_control_candidates(&dir);
    // Inbound snapshot cache (see spawn_inbound_poller): the drive
    // probes must never await control sockets on their hot path.
    let inbound_cache: InboundCache =
        std::sync::Arc::new(std::sync::Mutex::new(InboundSnapshot::default()));
    let inbound_poller_active = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
    let inbound_poller_wake = std::sync::Arc::new(tokio::sync::Notify::new());
    spawn_inbound_poller(
        inbound_cache.clone(),
        control_dirs,
        inbound_poller_active.clone(),
        inbound_poller_wake.clone(),
    );

    tracing::info!(screen = ?router.current_screen(), version = env!("CARGO_PKG_VERSION"), "topology capture ready; move to a configured screen edge");
    eprintln!("THEKVM_STATUS edge-ready");
    loop {
        let drive_is_active = active.is_some();
        if inbound_poller_active.swap(drive_is_active, std::sync::atomic::Ordering::Relaxed)
            != drive_is_active
            && drive_is_active
        {
            inbound_poller_wake.notify_one();
        }
        // Initial-paste snapshot maintenance (see the declaration): three
        // pointer compares per iteration; the payload clone happens only
        // when a latest_* slot was actually replaced since last loop.
        {
            let key = (
                latest_clipboard
                    .as_ref()
                    .map(|s| s.as_ptr() as usize)
                    .unwrap_or(0),
                latest_image
                    .as_ref()
                    .map(|i| i.png_base64.as_ptr() as usize)
                    .unwrap_or(0),
                latest_files
                    .as_ref()
                    .map(|v| v.as_ptr() as usize)
                    .unwrap_or(0),
            );
            if key != initial_snapshot_key {
                initial_snapshot_key = key;
                initial_snapshot = ClipboardInitial {
                    text: if latest_flavor == 0 {
                        latest_clipboard.clone()
                    } else {
                        None
                    },
                    image: if latest_flavor == 1 {
                        latest_image.clone()
                    } else {
                        None
                    },
                    files: if latest_flavor == 2 {
                        latest_files.clone()
                    } else {
                        None
                    },
                };
            }
        }
        tokio::select! {
            biased;
            signal = async {
                if let Some(session) = active.as_mut() {
                    if let Some(queued) = session.deferred.pop_front() {
                        return (true, Some(queued));
                    }
                    return (true, session.signals.recv().await);
                }
                if let Some(session) = parked.as_mut() {
                    if let Some(queued) = session.deferred.pop_front() {
                        return (false, Some(queued));
                    }
                    return (false, session.signals.recv().await);
                }
                std::future::pending().await
            } => {
                drive_step(10);
                let _arm = ArmTimer::new("signal", Duration::from_millis(500));
                let (from_active, signal) = signal;
                match signal {
                    Some(RemoteSignal::Handoff(handoff)) if from_active => {
                        if let Some(session) = active.take() {
                            tokio::spawn(session.finish());
                            release_suppression(&capture_control, Some(&mut suppression_requested));
                            discarded_event_barrier = discarded_event_barrier
                                .max(capture_control.snapshot().last_event_id);
                        }
                        let target = ScreenId(handoff.screen_id);
                        // Named routing first: the peer names the screen it
                        // reached, and names agree across machines while local
                        // numbers never do. The bare number is only a
                        // mixed-version fallback. An unknown name stays
                        // local — never drive blind.
                        let target = if handoff.target_name.is_empty() {
                            target
                        } else {
                            match router.layout().screen_by_name(&handoff.target_name) {
                                Some(screen) => screen.id,
                                None => {
                                    tracing::warn!(name = %handoff.target_name, "handoff names an unknown screen; staying local");
                                    // The session was already taken and
                                    // suppression released above; without a
                                    // restore the physical cursor strands on
                                    // the drive park. Mirror the peer-closed
                                    // arm: restore local, guarded resync,
                                    // verified warp to the landing.
                                    if let Some(from) = router.active_remote() {
                                        let _ = router.restore_local(from);
                                    }
                                    resync_home_to_truth(&mut router, &capture_control);
                                    let (x, y) = router.cursor_position();
                                    let _ = capture_control.warp_cursor(x, y);
                                    eprintln!("THEKVM_STATUS local");
                                    continue;
                                }
                            }
                        };
                        let (handoff_x, handoff_y) = router
                            .screen(target)
                            .map(|screen| {
                                let target_geometry = ScreenGeometry {
                                    screen_id: target.0,
                                    width: screen.width,
                                    height: screen.height,
                                };
                                remap_position(
                                    handoff.x,
                                    handoff.y,
                                    handoff.screen_geometry,
                                    target_geometry,
                                )
                            })
                            .unwrap_or((handoff.x, handoff.y));
                        // A handoff naming this machine's own screen hands
                        // control back. The peer pushed out of one of ITS
                        // edges to ask for the return; the OLD path warped
                        // to the stale pre-exit pixel and armed NO post-return
                        // refractory, so the outward shove still in flight
                        // re-opened the crossing through the local exit edge
                        // and control bounced straight back into the peer —
                        // "exit the peer's far edge, end back inside the
                        // peer's entry edge". Route through the router's
                        // peer-report restore instead: Double+Mirror lands on
                        // the LOCAL edge opposite the peer edge left
                        // through, single mode lands same-edge, and the
                        // landing arms the refractory either way (see
                        // return_from_peer_report).
                        if target == router.local_screen() {
                            match router.active_remote() {
                                Some(from) => {
                                    match router.return_from_peer_report(from, (handoff.dx, handoff.dy)) {
                                        Ok((home_x, home_y)) => {
                                            drive_step(11);
                                            // Verified warp (CaptureGuard retries
                                            // with readback against the helper
                                            // glue race) and never fatal: a warp
                                            // Err here used to kill the child,
                                            // whose respawn then seeded the
                                            // router from the park centre.
                                            let _ = capture_control.warp_cursor(home_x, home_y);
                                            tracing::info!(?target, home_x, home_y, dx = handoff.dx, dy = handoff.dy, "topology peer returned control locally");
                                        }
                                        Err(error) => {
                                            // The restore refused (state torn down
                                            // mid-flight or a broken layout). Do NOT
                                            // warp blind: the drive's own return
                                            // (router ReturnHome) is authoritative,
                                            // and teleporting to the stale pre-exit
                                            // pixel re-opens a ping-pong. Leave the
                                            // cursor exactly where it is.
                                            tracing::warn!(%error, ?target, "peer-return restore refused; leaving the cursor where it is");
                                        }
                                    }
                                }
                                None => {
                                    // From-non-active handoff naming us: a stale
                                    // or duplicate "come home" (the router's own
                                    // ReturnHome already fired and parked the
                                    // drive). We are ALREADY local — warping to
                                    // the stale pre-exit pixel would move the
                                    // cursor under a held shove and could
                                    // re-open a crossing. No-op; just confirm.
                                    tracing::debug!(?target, "duplicate peer return ignored; control is already local");
                                }
                            }
                            eprintln!("THEKVM_STATUS local");
                            continue;
                        }
                        if !router
                            .handoff_to(target, handoff_x, handoff_y)
                            .map_err(anyhow::Error::msg)?
                        {
                            // Verified + non-fatal (see the peer-return arm).
                            let _ = capture_control.warp_cursor(handoff_x, handoff_y);
                            tracing::info!(?target, "topology peer returned control locally");
                            eprintln!("THEKVM_STATUS local");
                            continue;
                        }
                        let snapshot = capture_control.snapshot();
                        let first_event = (handoff.dx != 0 || handoff.dy != 0).then_some(
                            InputEvent::MouseMove {
                                dx: handoff.dx,
                                dy: handoff.dy,
                            },
                        );
                        // A parked stream to this target resumes with one
                        // Handoff frame; otherwise open fresh below.
                        let mut session = match take_parked_for(&mut parked, target).await {
                            Some(parked_session) => {
                                match resume_parked_session(
                                    parked_session,
                                    &router,
                                    target,
                                    handoff_x,
                                    handoff_y,
                                    snapshot.state.clone(),
                                    first_event,
                                    ClipboardInitial {
                                        text: if latest_flavor == 0 { latest_clipboard.clone() } else { None },
                                        image: if latest_flavor == 1 { latest_image.clone() } else { None },
                                        files: if latest_flavor == 2 { latest_files.clone() } else { None },
                                    },
                                    &mut clipboard_revision,
                                    config.clipboard_max_bytes() as u64,
                                    &mut sequence,
                                    snapshot.last_event_id,
                                )
                                .await
                                {
                                    Ok(resumed) => Some(resumed),
                                    Err(error) => {
                                        tracing::debug!(%error, ?target, "parked drive stream went stale; opening a fresh episode");
                                        None
                                    }
                                }
                            }
                            None => None,
                        };
                        if session.is_none() {
                            match open_topology_session(TopologyOpen {
                                router: &router,
                                identity: &identity,
                                peers: &peers,
                                node_name: &config.device_name,
                                target,
                                target_x: handoff_x,
                                target_y: handoff_y,
                                state: snapshot.state,
                                event_barrier: snapshot.last_event_id,
                                first_event,
                                request_lock_screen: config.allow_lock_screen_control,
                                mode: config.mode,
                                local_geometry,
                                clipboard_enabled,
                                initial_clipboard: initial_snapshot.clone(),
                                sequence: &mut sequence,
                                clipboard_revision: &mut clipboard_revision,
                                clipboard_max_bytes: config.clipboard_max_bytes() as u64,
                                dir: &dir,
                                link_id: link.as_ref().and_then(|link| link.link_id),
                                want_udp_motion: true, // UDP cemented
                            }).await {
                                Ok(opened) => session = Some(opened),
                                Err(error) => {
                                    // A banned epoch ends the child (the peer
                                    // disconnected on purpose); anything else
                                    // just returns control locally.
                                    if is_link_ended_rejection(&error) {
                                        eprintln!(
                                            "THEKVM_STATUS {}",
                                            ban_ended_status(
                                                link.as_ref().and_then(|link| link.link_id)
                                            )
                                        );
                                        return Err(error);
                                    }
                                    let _ = router.restore_local(target);
                                    resync_home_to_truth(&mut router, &capture_control);
                                    let (x, y) = router.cursor_position();
                                    let _ = capture_control.warp_cursor(x, y);
                                    tracing::warn!(%error, ?target, "topology handoff target unavailable; returned control locally");
                                    eprintln!("THEKVM_STATUS local");
                                }
                            }
                        }
                        if let Some(session) = session {
                                capture_control.set_exclusive(true)?;
                                suppression_requested = true;
                                // Fresh episode: grace until the first Pong
                                // proves the peer app end (then the watchdog
                                // enforces continued proof).
                                last_peer_progress = None;
                                unacked_pings = 0;
                                let target_geometry_fp = router
                                    .screen(target)
                                    .and_then(|s| s.peer_fingerprint.clone());
                                adopt_peer_geometry(
                                    &mut router,
                                    target_geometry_fp.as_deref(),
                                    session.peer_geometry,
                                );
                                router.set_overshoot_entry(session.peer_overshoot_entry);
                                active = Some(session);
                                let name = router
                                    .screen(target)
                                    .map(|screen| screen.name.clone())
                                    .unwrap_or_else(|| format!("screen {}", target.0));
                                tracing::info!(?target, "topology handoff continued to next peer");
                                eprintln!("THEKVM_STATUS driving {name}");
                            }
                        }
                    Some(RemoteSignal::Handoff(_)) => {
                        tracing::debug!("ignoring handoff on a parked drive stream");
                    }
                    Some(RemoteSignal::Progress) => {
                        // Peer-app heartbeat: the episode stream is alive
                        // end-to-end. The only signal separating a healthy
                        // idle drive from a wedged peer app (transport ACKs
                        // either way). A Pong on the parked stream is also
                        // what lets the next crossing skip a liveness wait.
                        let now = Instant::now();
                        if let Some(session) =
                            signal_session(from_active, &mut active, &mut parked)
                        {
                            session.last_progress = Some(now);
                        }
                        if from_active {
                            last_peer_progress = Some(now);
                            unacked_pings = 0;
                        }
                    }
                    Some(RemoteSignal::Clipboard { revision, text }) => {                        let Some(session) = signal_session(from_active, &mut active, &mut parked) else {
                            continue;
                        };
                        if !clipboard_frame_current(
                            session.clipboard_enabled,
                            revision,
                            session.remote_clipboard_revision,
                        ) {
                            continue;
                        }
                        if text.len() as u64 > clipboard_max_bytes {
                            tracing::warn!(bytes = text.len(), "peer sent oversized clipboard text; dropped");
                            continue;
                        }
                        apply_inbound_clipboard(
                                &clipboard,
                            &mut latest_clipboard,
                            &mut session.remote_clipboard_revision,
                            revision,
                            text,
                        )?;
                    }
                    Some(RemoteSignal::ClipboardStart {
                        revision,
                        total_bytes,
                        chunks,
                    }) => {
                        let Some(session) = signal_session(from_active, &mut active, &mut parked) else {
                            continue;
                        };
                        if !clipboard_frame_current(
                            session.clipboard_enabled,
                            revision,
                            session.remote_clipboard_revision,
                        ) {
                            continue;
                        }
                        if matches!(
                            clipboard_assembly.feed_start(
                                revision,
                                total_bytes,
                                chunks,
                                clipboard_max_bytes
                            ),
                            ClipboardFeed::Dropped
                        ) {
                            tracing::warn!(revision, total_bytes, "peer clipboard transfer refused (over cap or malformed header)");
                        }
                    }
                    Some(RemoteSignal::ClipboardChunk {
                        revision,
                        index,
                        data,
                    }) => {
                        let Some(session) = signal_session(from_active, &mut active, &mut parked) else {
                            continue;
                        };
                        if !clipboard_frame_current(
                            session.clipboard_enabled,
                            revision,
                            session.remote_clipboard_revision,
                        ) {
                            continue;
                        }
                        if matches!(
                            clipboard_assembly.feed_chunk(revision, index, &data),
                            ClipboardFeed::Dropped
                        ) {
                            tracing::warn!(revision, index, "peer clipboard transfer aborted (chunk mismatch)");
                        }
                    }
                    Some(RemoteSignal::ClipboardEnd { revision }) => {
                        let Some(session) = signal_session(from_active, &mut active, &mut parked) else {
                            continue;
                        };
                        if !clipboard_frame_current(
                            session.clipboard_enabled,
                            revision,
                            session.remote_clipboard_revision,
                        ) {
                            continue;
                        }
                        match clipboard_assembly.feed_end(revision) {
                            ClipboardFeed::Ready(text) => {
                                tracing::info!(bytes = text.len(), "peer clipboard transfer complete");
                                apply_inbound_clipboard(
                                &clipboard,
                                    &mut latest_clipboard,
                                    &mut session.remote_clipboard_revision,
                                    revision,
                                    text,
                                )?;
                            }
                            ClipboardFeed::Dropped => {
                                tracing::warn!(revision, "peer clipboard transfer failed validation; dropped");
                            }
                            ClipboardFeed::Pending => {}
                        }
                    }
                    Some(RemoteSignal::ClipboardImage {
                        revision,
                        png_base64,
                        width,
                        height,
                    }) => {
                        let Some(session) = signal_session(from_active, &mut active, &mut parked) else {
                            continue;
                        };
                        if !clipboard_frame_current(
                            session.clipboard_enabled,
                            revision,
                            session.remote_clipboard_revision,
                        ) {
                            continue;
                        }
                        if png_base64.len() as u64 > clipboard_max_bytes {
                            tracing::warn!(bytes = png_base64.len(), "peer sent oversized clipboard image; dropped");
                            continue;
                        }
                        tracing::info!(bytes = png_base64.len(), "peer clipboard image received");
                        apply_inbound_clipboard_image(
                                &clipboard,
                            &mut latest_image,
                            &mut session.remote_clipboard_revision,
                            revision,
                            ImagePaste {
                                png_base64,
                                width,
                                height,
                            },
                        )?;
                    }
                    Some(RemoteSignal::ClipboardImageStart {
                        revision,
                        total_bytes,
                        chunks,
                        width,
                        height,
                    }) => {
                        let Some(session) = signal_session(from_active, &mut active, &mut parked) else {
                            continue;
                        };
                        if !clipboard_frame_current(
                            session.clipboard_enabled,
                            revision,
                            session.remote_clipboard_revision,
                        ) {
                            continue;
                        }
                        if matches!(
                            image_assembly.feed_start(
                                revision,
                                total_bytes,
                                chunks,
                                width,
                                height,
                                clipboard_max_bytes
                            ),
                            ImageFeed::Dropped
                        ) {
                            tracing::warn!(revision, total_bytes, "peer clipboard image transfer refused (over cap or malformed header)");
                        }
                    }
                    Some(RemoteSignal::ClipboardImageChunk {
                        revision,
                        index,
                        data,
                    }) => {
                        let Some(session) = signal_session(from_active, &mut active, &mut parked) else {
                            continue;
                        };
                        if !clipboard_frame_current(
                            session.clipboard_enabled,
                            revision,
                            session.remote_clipboard_revision,
                        ) {
                            continue;
                        }
                        if matches!(
                            image_assembly.feed_chunk(revision, index, &data),
                            ImageFeed::Dropped
                        ) {
                            tracing::warn!(revision, index, "peer clipboard image transfer aborted (chunk mismatch)");
                        }
                    }
                    Some(RemoteSignal::ClipboardImageEnd { revision }) => {
                        let Some(session) = signal_session(from_active, &mut active, &mut parked) else {
                            continue;
                        };
                        if !clipboard_frame_current(
                            session.clipboard_enabled,
                            revision,
                            session.remote_clipboard_revision,
                        ) {
                            continue;
                        }
                        match image_assembly.feed_end(revision) {
                            ImageFeed::Ready(paste) => {
                                tracing::info!(bytes = paste.png_base64.len(), "peer clipboard image transfer complete");
                                apply_inbound_clipboard_image(
                                &clipboard,
                                    &mut latest_image,
                                    &mut session.remote_clipboard_revision,
                                    revision,
                                    paste,
                                )?;
                            }
                            ImageFeed::Dropped => {
                                tracing::warn!(revision, "peer clipboard image transfer failed validation; dropped");
                            }
                            ImageFeed::Pending => {}
                        }
                    }
                    Some(RemoteSignal::ClipboardFilesStart {
                        revision,
                        total_bytes,
                        files,
                    }) => {
                        let Some(session) = signal_session(from_active, &mut active, &mut parked) else {
                            continue;
                        };
                        if !clipboard_frame_current(session.clipboard_enabled, revision, session.remote_clipboard_revision) {
                            continue;
                        }
                        if matches!(
                            files_assembly.feed_start(revision, total_bytes, files, clipboard_max_bytes),
                            FilesFeed::Dropped
                        ) {
                            tracing::warn!(revision, total_bytes, "peer file clipboard refused (over cap or malformed header)");
                        }
                    }
                    Some(RemoteSignal::ClipboardFileStart {
                        revision,
                        name,
                        total_bytes,
                        chunks,
                    }) => {
                        let Some(session) = signal_session(from_active, &mut active, &mut parked) else {
                            continue;
                        };
                        if !clipboard_frame_current(session.clipboard_enabled, revision, session.remote_clipboard_revision) {
                            continue;
                        }
                        if matches!(
                            files_assembly.feed_file_start(revision, &name, total_bytes, chunks, clipboard_max_bytes),
                            FilesFeed::Dropped
                        ) {
                            tracing::warn!(revision, %name, "peer file header refused");
                        }
                    }
                    Some(RemoteSignal::ClipboardFileChunk {
                        revision,
                        index,
                        data,
                    }) => {
                        let Some(session) = signal_session(from_active, &mut active, &mut parked) else {
                            continue;
                        };
                        if !clipboard_frame_current(session.clipboard_enabled, revision, session.remote_clipboard_revision) {
                            continue;
                        }
                        if matches!(
                            files_assembly.feed_file_chunk(revision, index, &data),
                            FilesFeed::Dropped
                        ) {
                            tracing::warn!(revision, index, "peer file chunk aborted (mismatch)");
                        }
                    }
                    Some(RemoteSignal::ClipboardFileEnd { revision }) => {
                        let Some(session) = signal_session(from_active, &mut active, &mut parked) else {
                            continue;
                        };
                        if !clipboard_frame_current(session.clipboard_enabled, revision, session.remote_clipboard_revision) {
                            continue;
                        }
                        match files_assembly.feed_file_end(revision, &dir) {
                            FilesFeed::FileReady(path) => {
                                tracing::info!(path = %path.display(), "peer file staged");
                            }
                            FilesFeed::Dropped => {
                                tracing::warn!(revision, "peer file failed validation; dropped");
                            }
                            _ => {}
                        }
                    }
                    Some(RemoteSignal::ClipboardFilesEnd { revision, files }) => {
                        let Some(session) = signal_session(from_active, &mut active, &mut parked) else {
                            continue;
                        };
                        if !clipboard_frame_current(session.clipboard_enabled, revision, session.remote_clipboard_revision) {
                            continue;
                        }
                        match files_assembly.feed_files_end(revision, files) {
                            FilesFeed::Ready(staged) => {
                                session.remote_clipboard_revision = revision;
                                tracing::info!(files = staged.len(), "peer file clipboard ready");
                                match apply_inbound_clipboard_files(&clipboard, &mut latest_files, revision, &staged) {
                                    Ok(true) => {
                                        // Headless daemons hold no session
                                        // clipboard agent, so the bytes must
                                        // also reach the UI relay (text and
                                        // image already do; files were dropped
                                        // here, making file paste work only on
                                        // the serve path). Stale revisions
                                        // (applied=false) never stash: the
                                        // slot still holds the previous list.
                                        if let Some(files) = latest_files.as_ref() {
                                            if !files.is_empty() {
                                                let json = relay_files_json(files);
                                                stash_inbound_clipboard(
                                                    revision,
                                                    kvm_protocol::control::ClipboardKind::Files,
                                                    &json,
                                                    0,
                                                    0,
                                                );
                                            }
                                        }
                                    }
                                    Ok(false) => {}
                                    Err(error) => {
                                        tracing::warn!(%error, "cannot apply peer file clipboard");
                                    }
                                }
                            }
                            FilesFeed::Dropped => {
                                tracing::warn!(revision, "peer file list failed validation; dropped");
                            }
                            _ => {}
                        }
                    }
                    Some(RemoteSignal::Closed) | None => {
                        if !from_active {
                            if let Some(session) = parked.take() {
                                tracing::info!(
                                    target = ?session.target,
                                    "parked drive stream closed"
                                );
                                tokio::spawn(session.finish());
                            }
                            continue;
                        }
                        if let Some(session) = active.take() {
                            let target = session.target;
                            tokio::spawn(session.finish());
                            release_suppression(&capture_control, Some(&mut suppression_requested));
                            discarded_event_barrier = discarded_event_barrier
                                .max(capture_control.snapshot().last_event_id);
                            let _ = router.restore_local(target);
                            resync_home_to_truth(&mut router, &capture_control);
                            let (x, y) = router.cursor_position();
                            let _ = capture_control.warp_cursor(x, y);
                            tracing::warn!(?target, "topology peer closed; returned control locally");
                            eprintln!("THEKVM_STATUS local");
                        }
                    }
                }
            }
            event = priority_rx.recv() => {
                let Some(captured) = event else { bail!("priority input capture stopped") };
                // Releases bypass teardown barriers (see is_release): a
                // barrier-dropped key/button release strands the hold on
                // the receiver, where OS auto-repeat turns it into a
                // runaway. Releasing an unheld control is a no-op
                // everywhere, so a stale release is harmless while a
                // dropped one is a stuck key.
                if !event_passes_barrier(
                    captured.event_id,
                    discarded_event_barrier,
                    active.as_ref().map(|session| session.event_barrier),
                    captured.event.is_release(),
                ) {
                    continue;
                }
                // Ordering barrier (sender side): motion/wheel still
                // queued on the motion channel predates this priority
                // event (event_id order), but the biased select would
                // handle the click first — it would take the lower
                // sequence and land at the pre-motion cursor position.
                // Drain and handle the queued motion first (folded like
                // the motion arm), so sequence allocation order matches
                // physical order across lanes; the receiver barrier
                // (stream_barrier_seq) then only has to catch network
                // reordering.
                {
                    let mut drained: Vec<CapturedEvent> = Vec::new();
                    if let Some(pending) = motion_pending.take() {
                        drained.push(pending);
                    }
                    while let Ok(next) = motion_rx.try_recv() {
                        drained.push(next);
                    }
                    let mut folded: Vec<CapturedEvent> =
                        Vec::with_capacity(drained.len());
                    for drained_event in drained {
                        match (folded.last_mut(), &drained_event.event) {
                            (
                                Some(last),
                                InputEvent::MouseMove { dx, dy },
                            ) if matches!(last.event, InputEvent::MouseMove { .. }) => {
                                if let InputEvent::MouseMove { dx: lx, dy: ly } =
                                    &mut last.event
                                {
                                    *lx = lx.saturating_add(*dx);
                                    *ly = ly.saturating_add(*dy);
                                }
                            }
                            (
                                Some(last),
                                InputEvent::SmoothWheel { x, y },
                            ) if matches!(last.event, InputEvent::SmoothWheel { .. }) => {
                                if let InputEvent::SmoothWheel { x: lx, y: ly } =
                                    &mut last.event
                                {
                                    *lx = lx.saturating_add(*x);
                                    *ly = ly.saturating_add(*y);
                                }
                            }
                            _ => folded.push(drained_event),
                        }
                    }
                    for drained_event in folded {
                        if !event_passes_barrier(
                            drained_event.event_id,
                            discarded_event_barrier,
                            active.as_ref().map(|session| session.event_barrier),
                            drained_event.event.is_release(),
                        ) {
                            continue;
                        }
                        handle_topology_event(drained_event, TopologyEventContext {
                    router: &mut router,
                    identity: &identity,
                    peers: &peers,
                    capture_control: &capture_control,
                    active: &mut active,
                    parked: &mut parked,
                    link: link.as_ref(),
                    last_transfer: &mut last_transfer,
                    last_failed_episode: &mut last_failed_episode,
                    node_name: &config.device_name,
                    sequence: &mut sequence,
                    request_lock_screen: config.allow_lock_screen_control,
                    mode: config.mode,
                    local_geometry,
                    clipboard_enabled,
                    initial_clipboard: &initial_snapshot,
                    clipboard_revision: &mut clipboard_revision,
                    clipboard_max_bytes: config.clipboard_max_bytes() as u64,
                    dir: &dir,
                    discarded_event_barrier: &mut discarded_event_barrier,
                    local_wheel_dropped: &mut local_wheel_dropped,
                    last_resync: &mut last_resync,
                    last_dims_check: &mut last_dims_check,
                    suppression_requested: &mut suppression_requested,
                    last_peer_progress: &mut last_peer_progress,
                    unacked_pings: &mut unacked_pings,
                    divert_baseline: &mut divert_baseline,
                    native_reclaim: &mut native_reclaim,
                    inbound_baselines_fresh: &mut inbound_baselines_fresh,
                    last_yield: &mut last_yield,
                    last_outbound_input: &mut last_outbound_input,
                    want_udp_motion: true, // UDP cemented: every dial offers motion fast path
                    send_strikes: &mut send_strikes,
                    send_stall_since: &mut send_stall_since,
                    hotkey_switch_enabled: config.hotkey_switch_enabled,
                    reverse_scroll: config.reverse_scroll,
                })
                        .await?;
                    }
                }
                handle_topology_event(captured, TopologyEventContext {
                    router: &mut router,
                    identity: &identity,
                    peers: &peers,
                    capture_control: &capture_control,
                    active: &mut active,
                    parked: &mut parked,
                    link: link.as_ref(),
                    last_transfer: &mut last_transfer,
                    last_failed_episode: &mut last_failed_episode,
                    node_name: &config.device_name,
                    sequence: &mut sequence,
                    request_lock_screen: config.allow_lock_screen_control,
                    mode: config.mode,
                    local_geometry,
                    clipboard_enabled,
                    initial_clipboard: &initial_snapshot,
                    clipboard_revision: &mut clipboard_revision,
                    clipboard_max_bytes: config.clipboard_max_bytes() as u64,
                    dir: &dir,
                    discarded_event_barrier: &mut discarded_event_barrier,
                    local_wheel_dropped: &mut local_wheel_dropped,
                    last_resync: &mut last_resync,
                    last_dims_check: &mut last_dims_check,
                    suppression_requested: &mut suppression_requested,
                    last_peer_progress: &mut last_peer_progress,
                    unacked_pings: &mut unacked_pings,
                    divert_baseline: &mut divert_baseline,
                    native_reclaim: &mut native_reclaim,
                    inbound_baselines_fresh: &mut inbound_baselines_fresh,
                    last_yield: &mut last_yield,
                    last_outbound_input: &mut last_outbound_input,
                    want_udp_motion: true, // UDP cemented: every dial offers motion fast path
                    send_strikes: &mut send_strikes,
                    send_stall_since: &mut send_stall_since,
                    hotkey_switch_enabled: config.hotkey_switch_enabled,
                    reverse_scroll: config.reverse_scroll,
                })
                .await?;
            }
            event = async {
                // Stashed non-move from a previous burst fold (see below):
                // FIFO before fresh channel arrivals, so wheels never
                // reorder past motion.
                if let Some(pending) = motion_pending.take() {
                    Some(pending)
                } else {
                    motion_rx.recv().await
                }
            } => {
                let Some(first) = event else { bail!("input capture stopped") };
                // Burst coalescing: a high-report-rate mouse floods tiny
                // MouseMoves that each cost a QUIC frame + flush (and each
                // risks head-of-line delay on lossy Wi-Fi). Fold
                // consecutively queued moves into one packet — identical
                // final displacement, far fewer frames. Wheels stop the
                // fold (scroll position relative to motion is preserved)
                // and wait in the pending slot above. The fold stays SMALL
                // (4: UDP carries motion fire-and-forget with no per-frame
                // cost, so bigger folds only chunk the remote SendInput
                // into visible steps instead of gliding).
                let mut captured = first;
                if let InputEvent::MouseMove { mut dx, mut dy } = captured.event {
                    let mut folded = 0u32;
                    while folded < 2 {
                        match motion_rx.try_recv() {
                            Ok(next) => match next.event {
                                InputEvent::MouseMove { dx: mx, dy: my } => {
                                    dx = dx.saturating_add(mx);
                                    dy = dy.saturating_add(my);
                                    folded += 1;
                                }
                                _ => {
                                    motion_pending = Some(next);
                                    break;
                                }
                            },
                            Err(_) => break,
                        }
                    }
                    if folded > 0 {
                        captured.event = InputEvent::MouseMove { dx, dy };
                        // Census counts every captured move (the Forward
                        // arm counts the merged packet itself), so the
                        // captured-vs-forwarded diagnosis stays exact.
                        if let Some(session) = active.as_mut() {
                            session.motion_captured += u64::from(folded);
                            session.motion_coalesced += u64::from(folded);
                        }
                    }
                } else if let InputEvent::SmoothWheel { mut x, mut y } = captured.event {
                    // Touchpad scroll bursts: a two-finger glide queues many
                    // small SmoothWheel events that each cost a QUIC frame.
                    // Fold a FEW consecutively queued smooth wheels into one
                    // packet — fewer frames, but the fold STAYS SMALL (3, not
                    // 32 like motion): merging a whole glide into one giant
                    // delta makes the receiver inject it as a single jump,
                    // which is exactly the chunky non-native scroll feel. A
                    // fast glide still flows as several small packets with
                    // identical total displacement, so smoothness survives.
                    // Motion stops the fold (scroll position relative to
                    // motion is preserved).
                    let mut folded = 0u32;
                    while folded < 3 {
                        match motion_rx.try_recv() {
                            Ok(next) => match next.event {
                                InputEvent::SmoothWheel { x: nx, y: ny } => {
                                    x = x.saturating_add(nx);
                                    y = y.saturating_add(ny);
                                    folded += 1;
                                }
                                _ => {
                                    motion_pending = Some(next);
                                    break;
                                }
                            },
                            Err(_) => break,
                        }
                    }
                    if folded > 0 {
                        captured.event = InputEvent::SmoothWheel { x, y };
                    }
                }
                // Releases bypass teardown barriers (see the priority arm
                // above): same stuck-hold reasoning, same harmless
                // stale-release no-op.
                if !event_passes_barrier(
                    captured.event_id,
                    discarded_event_barrier,
                    active.as_ref().map(|session| session.event_barrier),
                    captured.event.is_release(),
                ) {
                    // Counted, not silent: a runaway barrier (stale
                    // teardown stamping every fresh event) reads exactly
                    // like a dead edge — pushes vanish before the router.
                    // The stuck-edge line carries the total; this fires at
                    // most every 10s while drops continue.
                    let dropped = note_barrier_drop();
                    let slot = DROPPED_BARRIER_LOG_AT.get_or_init(|| std::sync::Mutex::new(None));
                    if let Ok(mut at) = slot.lock() {
                        let now = std::time::Instant::now();
                        if at.is_none_or(|when| {
                            now.duration_since(when) >= std::time::Duration::from_secs(10)
                        }) {
                            *at = Some(now);
                            tracing::info!(
                                dropped,
                                event_id = captured.event_id,
                                barrier = discarded_event_barrier,
                                "input events dropped at the teardown barrier; pushes cannot reach the router while this continues"
                            );
                        }
                    }
                    continue;
                }
                handle_topology_event(captured, TopologyEventContext {
                    router: &mut router,
                    identity: &identity,
                    peers: &peers,
                    capture_control: &capture_control,
                    active: &mut active,
                    parked: &mut parked,
                    link: link.as_ref(),
                    last_transfer: &mut last_transfer,
                    last_failed_episode: &mut last_failed_episode,
                    node_name: &config.device_name,
                    sequence: &mut sequence,
                    request_lock_screen: config.allow_lock_screen_control,
                    mode: config.mode,
                    local_geometry,
                    clipboard_enabled,
                    initial_clipboard: &initial_snapshot,
                    clipboard_revision: &mut clipboard_revision,
                    clipboard_max_bytes: config.clipboard_max_bytes() as u64,
                    dir: &dir,
                    discarded_event_barrier: &mut discarded_event_barrier,
                    local_wheel_dropped: &mut local_wheel_dropped,
                    last_resync: &mut last_resync,
                    last_dims_check: &mut last_dims_check,
                    suppression_requested: &mut suppression_requested,
                    last_peer_progress: &mut last_peer_progress,
                    unacked_pings: &mut unacked_pings,
                    divert_baseline: &mut divert_baseline,
                    native_reclaim: &mut native_reclaim,
                    inbound_baselines_fresh: &mut inbound_baselines_fresh,
                    last_yield: &mut last_yield,
                    last_outbound_input: &mut last_outbound_input,
                    want_udp_motion: true, // UDP cemented: every dial offers motion fast path
                    send_strikes: &mut send_strikes,
                    send_stall_since: &mut send_stall_since,
                    hotkey_switch_enabled: config.hotkey_switch_enabled,
                    reverse_scroll: config.reverse_scroll,
                })
                .await?;
            }
            change = receive_clipboard(&mut clipboard, clipboard_enabled) => match change {
                Some(change) => {
                    // Stash for the next episode open (copy-then-cross):
                    // the copy happened while nobody was driven, so no
                    // live episode carries it — the open sends it as
                    // initial instead. All flavors tracked; the open
                    // sends text first, then image, then files.
                    match &change {
                        ClipboardChanged::Text(text) => {
                            latest_flavor = 0;
                            latest_clipboard = Some(text.clone());
                            latest_image = None;
                            latest_files = None;
                        }
                        ClipboardChanged::Image(paste) => {
                            latest_flavor = 1;
                            latest_image = Some(paste.clone());
                            latest_clipboard = None;
                            latest_files = None;
                        }
                        ClipboardChanged::Files(files) => {
                            latest_flavor = 2;
                            latest_files = Some(files.clone());
                            latest_clipboard = None;
                            latest_image = None;
                        }
                        ClipboardChanged::FilesOverLimit {
                            total_bytes,
                            limit_bytes,
                        } => {
                            // CB-05: one auto-dismissing notification on
                            // the copying machine; the UI relay turns this
                            // line into a toast (CB-13).
                            tracing::info!(
                                total_bytes,
                                limit_bytes,
                                "file clipboard over limit; notification raised, nothing transferred"
                            );
                            eprintln!(
                                "THEKVM_STATUS clipboard-over-limit {} {}",
                                total_bytes, limit_bytes
                            );
                            continue;
                        }
                        ClipboardChanged::ApplyFiles(_) => {}
                    }
                    // Persist the newest post-activation copy (CB-09):
                    // overwrites each time, so reconnects always carry
                    // the truly latest one and never a growing queue.
                    persist_clipboard_queue(&dir, &latest_clipboard, &latest_files);
                    let is_active = active.is_some();
                    let Some(session) = active
                        .as_mut()
                        .or(parked.as_mut())
                        .filter(|session| session.clipboard_enabled)
                    else {
                        continue;
                    };
                    match send_clipboard_change(
                        &mut session.send,
                        clipboard_revision,
                        change,
                        config.clipboard_max_bytes() as u64,
                    )
                    .await
                    {
                        Ok(Some((revision, _))) => clipboard_revision = revision,
                        Ok(None) => {}
                        Err(error) => {
                            if is_active {
                                // Like a failed input send: the episode ends, the
                                // child lives on for the next crossing.
                                tracing::warn!(%error, "topology clipboard send failed; control is local");
                                let session = active.take().expect("active session exists");
                                let target = session.target;
                                tokio::spawn(session.finish());
                                if let Some(stale) = parked.take() {
                                    tokio::spawn(stale.finish());
                                }
                                release_suppression(&capture_control, Some(&mut suppression_requested));
                                discarded_event_barrier = discarded_event_barrier
                                    .max(capture_control.snapshot().last_event_id);
                                let _ = router.restore_local(target);
                                resync_home_to_truth(&mut router, &capture_control);
                                let (x, y) = router.cursor_position();
                                let _ = capture_control.warp_cursor(x, y);
                                last_failed_episode = Some(std::time::Instant::now());
                                eprintln!("THEKVM_STATUS local");
                            } else if let Some(stale) = parked.take() {
                                tokio::spawn(stale.finish());
                            }
                        }
                    }
                }
                None => clipboard_enabled = false,
            },
            _ = config_watch.tick() => {
                let current_meta = std::fs::metadata(&config_path)
                    .ok()
                    .and_then(|m| Some((m.modified().ok()?, m.len())));
                if current_meta.is_none() || current_meta != config_meta_seen || pending_layout.is_some() {
                    config_meta_seen = current_meta;
                    apply_live_topology_config(
                        &dir,
                        &mut config,
                        &mut router,
                        &mut config_bytes_seen,
                        &mut pending_layout,
                    );
                }
            }
            _ = yield_probe.tick(), if active.is_some() => {
                // Drive-task heartbeat (see TASK_HEARTBEAT_MS): this probe
                // ticks every 300ms while a drive is live, so the watchdog
                // stays quiet on any live task — even an idle one.
                stamp_task_heartbeat();
                // Fast dual-drive yield (300ms): a parked remote cursor
                // produces no local input, so nothing wakes the event path
                // — yet the peer may be pushing in. The divert/echo counter
                // is the cheap fast path (XI grabs, hook keys/buttons);
                // fresh inbound INPUT ACTIVITY is authoritative under an
                // X11 Core grab (Mint Xorg refuses XIGrabDevice, so core
                // events carry no source id and the counter never grows)
                // and for motion-only Windows drives (raw motion carries
                // no tag). Activity, never session existence: the
                // two-way-edge dial-back stays open persistently.
                // Desensitized (see divert_burst_fires): the divert fast
                // path needs a RUN of fresh diverts that keeps arriving
                // while this drive is open, not one stray — a single
                // echo/noise event, or the tail of the episode we just
                // left, must never yank control home mid-display. A peer
                // truly driving back produces dozens per tick and still
                // yields within 300ms.
                if active.is_some() {
                    let diverted = kvm_platform::capture::inbound_while_driving_count();
                    let delta = diverted.saturating_sub(divert_seen);
                    divert_seen = diverted;
                    let open_for = last_transfer
                        .map(|when| std::time::Instant::now().saturating_duration_since(when))
                        .unwrap_or_default();
                    if divert_burst_fires(delta, open_for) {
                        yield_drive_to_inbound(
                            &mut router,
                            &mut active,
                            &mut parked,
                            &capture_control,
                            &mut discarded_event_barrier,
                            &mut last_transfer,
                            &mut last_yield,
                            &mut suppression_requested,
                            diverted,
                        )
                        .await;
                    } else {
                        probe_inbound_yield(
                            &mut router,
                            &mut active,
                            &mut parked,
                            &capture_control,
                            &mut discarded_event_barrier,
                            &mut last_transfer,
                            &mut last_yield,
                            &mut suppression_requested,
                            &mut inbound_baseline,
                            &mut inbound_baselines_fresh,
                            &last_outbound_input,
                            &mut last_inbound_growth_at,
                            &inbound_cache,
                        )
                        .await;
                    }
                }
            }
            _ = idle_home_tick.tick(), if active.is_some() && idle_home_secs > 0 => {
                // Idle auto-home: while this machine drives the peer its
                // physical keyboard and mouse are captured (that is how the
                // cursor got there). A drive the local user stopped touching
                // must never hold the local machine hostage — the exact
                // "had to suspend the machine to get my cursor back" shape.
                // Park the episode (it stays warm) and return control home;
                // the next push re-drives instantly on the parked stream.
                let idle_for = last_outbound_input
                    .map(|when| when.elapsed())
                    .unwrap_or(Duration::ZERO);
                if idle_for >= Duration::from_secs(u64::from(idle_home_secs)) {
                    stamp_task_heartbeat();
                    let target = active.as_ref().map(|session| session.target);
                    release_suppression(&capture_control, Some(&mut suppression_requested));
                    // Warp BEFORE the ReleaseAll await (warp-while-hidden):
                    // the shield hold keeps the cursor concealed until the
                    // warp lands; awaiting first showed the arrow at the
                    // park centre for the wait's duration.
                    discarded_event_barrier = discarded_event_barrier
                        .max(capture_control.snapshot().last_event_id);
                    last_transfer = Some(std::time::Instant::now());
                    if let Some(target) = target {
                        let _ = router.restore_local(target);
                    }
                    resync_home_to_truth(&mut router, &capture_control);
                    let (x, y) = router.cursor_position();
                    let _ = capture_control.warp_cursor(x, y);
                    let mut release_poisoned = false;
                    if let Some(session) = active.as_mut() {
                        release_poisoned = write_frame_bounded(
                            &mut session.send,
                            &WireMessage::ReleaseAll,
                            Duration::from_millis(300),
                        )
                        .await
                        .is_err();
                    }
                    if let Some(session) = active.take() {
                        if release_poisoned {
                            // Partial frame: the stream is desynced and
                            // must never be parked for reuse — finish it
                            // so the next push opens a clean episode.
                            tokio::spawn(session.finish());
                        } else if let Some(stale) = parked.replace(session) {
                            tokio::spawn(stale.finish());
                        }
                    }
                    tracing::info!(
                        idle_secs = idle_for.as_secs(),
                        "drive sat idle; control returned home automatically (push out again to re-drive)"
                    );
                    eprintln!("THEKVM_STATUS local");
                }
            }
            _ = keep_alive.tick() => {
                // Drive-task heartbeat (see TASK_HEARTBEAT_MS): 5s backstop
                // so an idle-but-live task never looks wedged.
                stamp_task_heartbeat();
                // Idle auto-yield (same shape as the per-event check in
                // handle_topology_event): a parked remote cursor produces
                // no local input, so nothing wakes the event path — yet
                // the peer may be pushing in. Without this the drive only
                // yields when the local mouse moves (the "must move the
                // Mint mouse out first" shape). The fast yield_probe above
                // already covers the common case; this remains as a backup
                // for a missed probe tick. Same rate-based desensitization
                // as the fast probe above: a divert run that keeps
                // arriving while this drive is open, never one stray.
                if active.is_some() {
                    let diverted = kvm_platform::capture::inbound_while_driving_count();
                    let delta = diverted.saturating_sub(divert_seen);
                    divert_seen = diverted;
                    let open_for = last_transfer
                        .map(|when| std::time::Instant::now().saturating_duration_since(when))
                        .unwrap_or_default();
                    if divert_burst_fires(delta, open_for) {
                        yield_drive_to_inbound(
                            &mut router,
                            &mut active,
                            &mut parked,
                            &capture_control,
                            &mut discarded_event_barrier,
                            &mut last_transfer,
                            &mut last_yield,
                            &mut suppression_requested,
                            diverted,
                        )
                        .await;
                    } else {
                        probe_inbound_yield(
                            &mut router,
                            &mut active,
                            &mut parked,
                            &capture_control,
                            &mut discarded_event_barrier,
                            &mut last_transfer,
                            &mut last_yield,
                            &mut suppression_requested,
                            &mut inbound_baseline,
                            &mut inbound_baselines_fresh,
                            &last_outbound_input,
                            &mut last_inbound_growth_at,
                            &inbound_cache,
                        )
                        .await;
                    }
                }
                if let Some(session) = active.as_mut() {
                    // Bounded keep-alive: an unbounded write pends forever
                    // on a half-dead association and stalls this whole task
                    // (no routing, no release, grabs held) — the persistent
                    // freeze shape. 3s, then the association is dead.
                    // Frame-atomic bounded write: nothing-written and
                    // partial-frame outcomes both count as keep-alive
                    // failure below (which finishes the session, so a
                    // poisoned stream is never reused).
                    let ping_error: Option<String> = match write_frame_bounded(
                        &mut session.send,
                        &WireMessage::Ping { nonce: sequence },
                        Duration::from_secs(3),
                    )
                    .await
                    {
                        Ok(true) => None,
                        Ok(false) => Some("keep-alive write timed out after 3s".to_owned()),
                        Err(error) => Some(format!("{error:#}")),
                    };
                    // Silent-episode watchdog: Pongs proved the peer app end
                    // before, then stopped — transport ACKs either way, so
                    // only app-level silence proves the wedge. Legacy peers
                    // that never Pong stay on today's behavior (None).
                    // 60s = a dozen missed heartbeats; healthy idle drives
                    // Pong every 5s and never trip it.
                    let episode_silent = last_peer_progress
                        .is_some_and(|when| when.elapsed() > Duration::from_secs(60));
                    if episode_silent {
                        tracing::warn!(
                            "drive peer app silent 60s (heartbeats stopped); ending the episode locally"
                        );
                    }
                    // Clock-free starvation proof: twelve consecutive Pings
                    // with no Pong answer (see unacked_pings) ends the
                    // episode even when no heartbeat ever arrived — the
                    // None-forever hole where a wedged peer app holds the
                    // local grab hostage with the cursor still moving.
                    if ping_error.is_none() {
                        unacked_pings = unacked_pings.saturating_add(1);
                    }
                    let episode_starved = drive_starved(unacked_pings);
                    if episode_starved {
                        tracing::warn!(
                            unacked_pings,
                            "drive peer app never answers keep-alive; ending the episode locally"
                        );
                    }
                    if ping_error.is_some() || episode_silent || episode_starved {
                        if let Some(detail) = ping_error {
                            tracing::warn!(detail, "topology peer keep-alive failed");
                        }
                        // Suppression first (see yield_drive_to_inbound):
                        // the peer is already proven silent, so its stream
                        // teardown must not gate local input for another
                        // round trip.
                        release_suppression(&capture_control, Some(&mut suppression_requested));
                        let session = active.take().expect("active session exists");
                        let target = session.target;
                        tokio::spawn(session.finish());
                        // The association itself is suspect: drop the park
                        // too, so the next push redials instead of
                        // resuming a dead stream.
                        if let Some(stale) = parked.take() {
                            tokio::spawn(stale.finish());
                        }
                        discarded_event_barrier = discarded_event_barrier
                            .max(capture_control.snapshot().last_event_id);
                        let _ = router.restore_local(target);
                        resync_home_to_truth(&mut router, &capture_control);
                        let (x, y) = router.cursor_position();
                        let _ = capture_control.warp_cursor(x, y);
                        eprintln!("THEKVM_STATUS local");
                    }
                } else if let Some(session) = parked.as_mut() {
                    // A parked stream still holds the peer's input slot and
                    // provisioned injector: ping it so the lease never
                    // reaps it and a silent death is noticed within seconds
                    // instead of on the next push. 1.5s (tighter than the
                    // active Ping: a parked death only drops the park, so
                    // there is no reason to ever stall the drive task on
                    // it with suppression held).
                    let parked_ping = write_frame_bounded(
                        &mut session.send,
                        &WireMessage::Ping { nonce: sequence },
                        Duration::from_millis(1500),
                    )
                    .await;
                    if !matches!(parked_ping, Ok(true)) {
                        tracing::debug!("parked drive stream died; next push reopens");
                        if let Some(stale) = parked.take() {
                            tokio::spawn(stale.finish());
                        }
                    }
                }
                // Suppression-hold reaper: a held local-suppression with no
                // active drive freezes ALL local input (and injected input
                // too) while the cursor still moves. Any missed or resisted
                // release heals here within seconds, loudly. UNCONDITIONAL
                // while nothing is driven: belief alone cannot prove the
                // platform hold is free (a lost hook rendezvous or a dead
                // capture thread keeps the OS hold with belief already
                // cleared — the reaper would stay blind forever). The
                // release is idempotent, so a free machine just no-ops.
                if active.is_none() {
                    let had_hold = stale_hold_needs_release(active.is_some(), suppression_requested);
                    release_suppression(&capture_control, Some(&mut suppression_requested));
                    if had_hold {
                        tracing::info!("suppression reaper: released stale hold with no active drive");
                    }
                }
                // Backend receipt census, once a minute: which OS channel
                // speaks (hook vs raw HID vs precision touchpad).
                // Scroll-silence reports end here — hook_wheel/raw_wheel/
                // ptp_scroll name the guilty channel.
                let census_due = last_census_log
                    .map(|when| when.elapsed() >= Duration::from_secs(60))
                    .unwrap_or(true);
                if census_due {
                    last_census_log = Some(Instant::now());
                    let (hook_key, hook_button, hook_move, hook_wheel, raw_move, raw_wheel, ptp_scroll) =
                        kvm_platform::capture::backend_census();
                    // Sender hold snapshot alongside the channel census: the
                    // mystery-freeze triage line — a stuck drive shows here
                    // as drive_active with an ancient peer heartbeat.
                    // peer_progress_age_secs: -1 = no active drive, or no
                    // Pong yet this episode (grace / legacy peer). Gating
                    // on the active drive keeps an idle link from
                    // reporting a centuries-old heartbeat as current.
                    let peer_progress_age_secs = if active.is_none() {
                        -1
                    } else {
                        last_peer_progress
                            .map(|when| when.elapsed().as_secs() as i64)
                            .unwrap_or(-1)
                    };
                    tracing::info!(
                        hook_key,
                        hook_button,
                        hook_move,
                        hook_wheel,
                        raw_move,
                        raw_wheel,
                        ptp_scroll,
                        drive_active = active.is_some(),
                        suppression_requested,
                        parked = parked.is_some(),
                        peer_progress_age_secs,
                        unacked_pings,
                        "capture backend census"
                    );
                }
            }
            _ = tokio::signal::ctrl_c() => {
                release_suppression(&capture_control, Some(&mut suppression_requested));
                if let Some(session) = active.take() {
                    tokio::spawn(session.finish());
                }
                if let Some(stale) = parked.take() {
                    tokio::spawn(stale.finish());
                }
                eprintln!("THEKVM_STATUS ended stopped");
                return Ok(());
            }
        }
    }
}

struct TopologySession {
    target: ScreenId,
    connection: quinn::Connection,
    send: quinn::SendStream,
    /// Per-episode motion lane (own stream, own loss domain) when the peer
    /// negotiated one: `MouseMove` rides here, plus `Wheel`/`SmoothWheel`
    /// when no key is held and no pinch gesture is mid-expansion (see
    /// `wheel_use_lane`); everything else on `send`. `None` for older
    /// peers (all input on `send`, as before).
    motion_send: Option<quinn::SendStream>,
    signals: tokio::sync::mpsc::UnboundedReceiver<RemoteSignal>,
    response_drain: tokio::task::JoinHandle<()>,
    event_barrier: u64,
    clipboard_enabled: bool,
    remote_clipboard_revision: u64,
    /// Whether this peer injects high-resolution touchpad scroll. When it
    /// does not, captured `SmoothWheel` events are downgraded to detent
    /// `Wheel` here (never dropped wholesale, never sent raw).
    peer_smooth: bool,
    /// Whether this peer handles raw `Pinch`/`PinchEnd` on receipt. When it
    /// does not (older peers), gestures are expanded into Ctrl+wheel at
    /// send time (see `pinch_for_send`).
    peer_pinch: bool,
    /// Whether this peer accepted overshoot-model handoff wirepoints
    /// (negotiated; see Hello). Drives the router's entry mode while this
    /// session is active.
    peer_overshoot_entry: bool,
    /// OUR synthetic pinch-zoom Ctrl hold for THIS session's legacy
    /// expansion (old peers only): pressed on gesture start, released on
    /// gesture end. Never touches a physically held Ctrl, and never
    /// survives the session (the teardown ReleaseAll frees it anyway).
    pinch_held: bool,
    wheel_debt: WheelDowngrade,
    /// Scroll travel (120ths) whose best-effort send stalled and was
    /// banked instead of dropped. Scroll is INCREMENTAL — unlike
    /// pointer position, a dropped delta is lost distance forever —
    /// so a stall re-queues it merged into the next wheel send.
    wheel_stall_debt: (i32, i32),
    /// Sender-side scroll census: captured vs forwarded wheel events. Logged
    /// at teardown next to the receiver's census, so each side's journal
    /// proves where scroll lived or died.
    wheel_captured: u64,
    smooth_captured: u64,
    wheel_forwarded: u64,
    /// Signed wheel VALUE sums (120ths) per axis. Counts prove flow; only
    /// values prove an axis CAN move: a drive whose vertical scrolls cross
    /// while every forwarded delta has x == 0 pins horizontal pans as a
    /// capture/inject gap instead of a mystery. Logged at teardown.
    wheel_sum_x: i64,
    wheel_sum_y: i64,
    /// Sender-side motion census: captured vs forwarded MouseMove events.
    /// Logged at teardown next to the scroll census, so a silent motion
    /// drop (entry warp lands, cursor never tracks) is diagnosable from
    /// the journal instead of a mystery.
    motion_captured: u64,
    motion_forwarded: u64,
    /// Burst-coalescing census: MouseMove events folded into a neighbor
    /// packet by the motion arm instead of sent as their own QUIC frame.
    /// Logged at teardown: proves the coalescer engaged under flood.
    motion_coalesced: u64,
    /// Best-effort motion drops: stream-bound deltas that hit the 120ms
    /// stall bound and were dropped instead of awaited (the freeze fix).
    /// A climbing count with low forwarded proves a struggling network,
    /// not a dead capture; the breaker ends the episode when nothing
    /// gets through at all. Logged at teardown.
    motion_dropped_stall: u64,
    /// Best-effort wheel drops (same 120ms rule as motion): scroll deltas
    /// a stalled stream refused, dropped instead of head-of-line-blocking
    /// clicks/keys behind a reliable write. The next delta
    /// supersedes a dropped one. Logged at teardown.
    wheel_dropped_stall: u64,
    /// Reliable-input stall drops (key/button PRESSES that hit the 500ms
    /// bound on a half-dead stream, plus releases whose 2s write stalled
    /// even after the state-sync reconcile): the event is counted instead
    /// of ending the episode — one lost click is strictly better than
    /// every future click dying until the next recross (the clicks-dead
    /// shape: motion keeps gliding over UDP while the stream stays
    /// wedged). Releases are reconciled via state sync first, so a
    /// counted release never strands a hold. The stall breaker still
    /// reaps a truly dead episode. Logged at teardown.
    input_dropped_stall: u64,
    /// Motion VALUE probe: the first forwarded delta, how many forwarded
    /// deltas were exactly zero, and the signed sums. Counts prove flow;
    /// only values prove the cursor CAN track: a drive whose warp lands
    /// while every forwarded delta is (0,0) pins the peer cursor at the
    /// entry pixel with every counter green. Logged at teardown.
    motion_first: Option<(i32, i32)>,
    motion_zero_deltas: u64,
    motion_sum_dx: i64,
    motion_sum_dy: i64,
    /// QUIC datagrams emitted on this episode's association (motion and
    /// wheel ride datagrams; keys ride the stream). Logged at teardown:
    /// sent>0 with receiver motion=0 proves wire/task loss instead of a
    /// sender-side drop.
    datagrams_sent: u64,
    /// UDP fast-path motion negotiated for this episode's link. When true,
    /// `MouseMove` goes over the encrypted UDP socket (fire-and-forget)
    /// instead of the episode stream, with automatic fallback per packet.
    udp_motion: bool,
    /// This session's own UDP sender (peer + epoch bound at open; see
    /// UdpMotionSender). Travels with the parked session so a resume
    /// after other peers were armed still sends to the right peer.
    udp_sender: Option<UdpMotionSender>,
    /// UDP motion packets emitted on the fast path. Logged at teardown
    /// next to `datagrams_sent`.
    udp_packets_sent: u64,
    /// Frames that arrived while this stream was parked (clipboard, a
    /// late hop). Popped before the live recv so a resume does not
    /// discard a paste that landed during the rest.
    deferred: std::collections::VecDeque<RemoteSignal>,
    /// Last Pong on this stream. A park newer than [`PARKED_LIVENESS`]
    /// resumes without another round trip.
    last_progress: Option<std::time::Instant>,
    /// The peer's self-reported geometry (for re-mapping re-entry points
    /// when this stream is reused after parking).
    peer_geometry: Option<ScreenGeometry>,
    /// True once a PointerHandoff has gone out on this stream. Pre-warmed
    /// streams that never drove skip the end-of-episode census line so the
    /// journal never shows a phantom drive.
    handed_off: bool,
}

#[derive(Debug, Clone)]
struct RemoteHandoff {
    screen_id: u32,
    target_name: String,
    x: u32,
    y: u32,
    dx: i32,
    dy: i32,
    screen_geometry: Option<ScreenGeometry>,
}

enum RemoteSignal {
    Handoff(RemoteHandoff),
    Clipboard {
        revision: u64,
        text: String,
    },
    /// Chunked-paste frames (see ClipboardAssembly): forwarded like
    /// ClipboardText and assembled in the drive loop.
    ClipboardStart {
        revision: u64,
        total_bytes: u64,
        chunks: u32,
    },
    ClipboardChunk {
        revision: u64,
        index: u32,
        data: String,
    },
    ClipboardEnd {
        revision: u64,
    },
    /// Single-shot image paste (PNG as base64): applied like Clipboard
    /// above, then stashed for the UI relay when no session agent can
    /// touch the OS clipboard (see apply_inbound_clipboard).
    ClipboardImage {
        revision: u64,
        png_base64: String,
        width: u32,
        height: u32,
    },
    /// Chunked image-paste frames (see ImageAssembly): forwarded like
    /// ClipboardImage and assembled in the drive loop.
    ClipboardImageStart {
        revision: u64,
        total_bytes: u64,
        chunks: u32,
        width: u32,
        height: u32,
    },
    ClipboardImageChunk {
        revision: u64,
        index: u32,
        data: String,
    },
    ClipboardImageEnd {
        revision: u64,
    },
    /// File-list transfer frames (CB-04): staged on the receiver and
    /// applied as one file-list clipboard at FilesEnd. Assembled in the
    /// drive loop like the text/image streams.
    ClipboardFilesStart {
        revision: u64,
        total_bytes: u64,
        files: u32,
    },
    ClipboardFileStart {
        revision: u64,
        name: String,
        total_bytes: u64,
        chunks: u32,
    },
    ClipboardFileChunk {
        revision: u64,
        index: u32,
        data: String,
    },
    ClipboardFileEnd {
        revision: u64,
    },
    ClipboardFilesEnd {
        revision: u64,
        files: u32,
    },
    Closed,
    /// The peer app answered a keep-alive Ping: the episode stream is
    /// alive end-to-end, not just the QUIC association (which the kernel
    /// ACKs even when the peer app is wedged). Feeds the silent-episode
    /// watchdog below.
    Progress,
}

impl TopologySession {
    async fn finish(self) {
        if self.handed_off {
            tracing::info!(
                target = ?self.target,
                wheel_captured = self.wheel_captured,
                smooth_captured = self.smooth_captured,
                wheel_forwarded = self.wheel_forwarded,
                wheel_sum_x = self.wheel_sum_x,
                wheel_sum_y = self.wheel_sum_y,
                motion_captured = self.motion_captured,
                motion_forwarded = self.motion_forwarded,
                motion_coalesced = self.motion_coalesced,
                motion_dropped_stall = self.motion_dropped_stall,
                wheel_dropped_stall = self.wheel_dropped_stall,
                input_dropped_stall = self.input_dropped_stall,
                motion_first = ?self.motion_first,
                motion_zero_deltas = self.motion_zero_deltas,
                motion_sum_dx = self.motion_sum_dx,
                motion_sum_dy = self.motion_sum_dy,
                datagrams_sent = self.datagrams_sent,
                udp_motion = self.udp_motion,
                udp_packets_sent = self.udp_packets_sent,
                peer_smooth = self.peer_smooth,
                peer_pinch = self.peer_pinch,
                "topology episode ended",
            );
        }
        let mut send = self.send;
        // Bounded teardown: an unbounded write pends forever on a
        // half-dead association and stalls every teardown behind it
        // (suppression release included) — the persistent freeze shape.
        // 2s, then the association is dead anyway.
        let _ = tokio::time::timeout(
            Duration::from_secs(2),
            write_frame(&mut send, &WireMessage::ReleaseAll),
        )
        .await;
        let _ = send.finish();
        // The motion lane carries no teardown frame (motion-only by
        // construction): finish it so the receiver's lane reader lands
        // instead of hanging into the lease.
        if let Some(mut motion) = self.motion_send {
            let _ = motion.finish();
        }
        self.response_drain.abort();
    }
}

/// A verified logical link to one peer: the upfront dial proved
/// reachability and mutual trust (and yielded the LIVE fingerprint —
/// ghost pins in the book can no longer misroute). Drive streams persist
/// across crossings (parked on return, pre-warmed at edge-ready) and only
/// ever target this peer: MWB switches solely to connected machines,
/// never to a stranger in a field.
#[derive(Debug, Clone)]
struct TopologyLink {
    fingerprint: String,
    address: String,
    /// Administrative epoch both sides share (None for legacy topology
    /// children: no banning applies to them).
    link_id: Option<u64>,
}

/// One warm, verified QUIC association to the linked peer, kept across
/// drive episodes. A cold dial per screen-edge crossing costs endpoint
/// setup plus a full handshake on EVERY crossing (the visible edge lag);
/// a warm association turns a crossing into one stream plus Hello on an
/// already-live connection — milliseconds on LAN. The transport's 5s
/// keep-alive holds it across idle gaps; a dead association simply falls
/// back to a cold dial and re-warms. One slot per child process is exact:
/// each topology child drives exactly one link.
#[derive(Clone)]
struct WarmLink {
    connection: quinn::Connection,
    fingerprint: String,
}

static WARM_LINK: std::sync::OnceLock<std::sync::Mutex<Option<WarmLink>>> =
    std::sync::OnceLock::new();

fn warm_link_pool() -> &'static std::sync::Mutex<Option<WarmLink>> {
    WARM_LINK.get_or_init(|| std::sync::Mutex::new(None))
}

/// Take the warm association when it is for this peer and still alive.
/// Anything else (wrong peer, closed connection, poisoned lock) means a
/// cold dial. Never blocks: the pool is only ever briefly held.
fn take_warm_link(fingerprint: &str) -> Option<quinn::Connection> {
    let mut pool = warm_link_pool().lock().ok()?;
    let warm = pool.take()?;
    if warm.fingerprint != fingerprint || warm.connection.close_reason().is_some() {
        return None;
    }
    Some(warm.connection)
}

fn store_warm_link(connection: &quinn::Connection, fingerprint: &str) {
    if connection.close_reason().is_some() {
        return;
    }
    if let Ok(mut pool) = warm_link_pool().lock() {
        *pool = Some(WarmLink {
            connection: connection.clone(),
            fingerprint: fingerprint.to_owned(),
        });
    }
}

/// Live-association redial candidate (see cold_topology_dial): the remote
/// address of the pooled warm link for this peer, when alive. Every pooled
/// link was dialed outbound, so the remote is the peer's daemon port —
/// never an ephemeral source port. Non-destructive peek; the pool keeps
/// its link for the warm-episode fast path.
fn peek_live_remote(fingerprint: &str) -> Option<String> {
    let pool = warm_link_pool().lock().ok()?;
    let warm = pool.as_ref()?;
    if warm.fingerprint != fingerprint || warm.connection.close_reason().is_some() {
        return None;
    }
    Some(warm.connection.remote_address().to_string())
}

/// RAII timer for one hot-path scope: warns only when PROCESSING took long
/// enough to be felt. The old loop-top check measured the wait between
/// iterations too, so the 300ms probe interval alone wrote 38k "stall"
/// warnings on one machine and buried the handful of real freezes. Drop runs
/// at scope end, including every `continue`/`return` inside the arm.
struct ArmTimer {
    started: std::time::Instant,
    stage: &'static str,
    limit: Duration,
}

impl ArmTimer {
    fn new(stage: &'static str, limit: Duration) -> Self {
        Self {
            started: std::time::Instant::now(),
            stage,
            limit,
        }
    }
}

impl Drop for ArmTimer {
    fn drop(&mut self) {
        let elapsed = self.started.elapsed();
        if elapsed >= self.limit {
            tracing::warn!(
                stalled_ms = elapsed.as_millis().min(u128::from(u64::MAX)) as u64,
                stage = self.stage,
                "drive arm stalled; input was delayed"
            );
        }
    }
}

/// Re-pin the virtual cursor to OS pointer truth synchronously on every
/// homecoming (yield, edge return, refused/failed push, teardown).
/// restore_local revives the SAVED edge pixel, but the OS truth may have
/// drifted (cage warps, compositor moves, grab races) — and the 20Hz
/// background resync can lag a full push burst behind, so the first
/// pushes integrate from a phantom position and die in the flick veto:
/// the "move away and into the edge a few times" ritual. Re-pinning
/// here (best-effort; unqueryable platforms skip silently) makes the
/// next push accumulate from truth, identically on both machines.
/// True when `(x, y)` sits at the local screen centre within the park
/// tolerance. Windows-only: the drive park is the virtual-screen centre,
/// so at a homecoming this position is park residue, never user intent
/// (local input was suppressed for the whole drive). Pure for tests.
#[cfg(target_os = "windows")]
fn cursor_at_screen_centre(x: u32, y: u32, width: u32, height: u32) -> bool {
    const PARK_TOLERANCE_PX: i64 = 16;
    width >= 2
        && height >= 2
        && (i64::from(x) - i64::from(width / 2)).abs() <= PARK_TOLERANCE_PX
        && (i64::from(y) - i64::from(height / 2)).abs() <= PARK_TOLERANCE_PX
}

/// True when (`x`,`y`) sits within the park tolerance of the Windows
/// drive-park centre (`cx`,`cy`). Pure for tests. The tolerance matches
/// the park-hint arm in resync_home_to_truth (16px).
fn is_park_residue(x: u32, y: u32, cx: u32, cy: u32) -> bool {
    const PARK_TOLERANCE_PX: i64 = 16;
    (i64::from(x) - i64::from(cx)).abs() <= PARK_TOLERANCE_PX
        && (i64::from(y) - i64::from(cy)).abs() <= PARK_TOLERANCE_PX
}

/// Adopt OS pointer truth into the router, refusing park residue: while
/// the router sits at a landing edge (just home, or settled at a facing
/// edge), an OS read at the Windows drive-park centre is residue from a
/// drive whose homecoming warp the helper glue reverted — never user
/// truth — and adopting it teleports the virtual AND saved cursor to
/// mid-screen (the "re-entry starts in the middle" bug). Genuine
/// roaming adopts freely: when the router is mid-screen the user's own
/// arrival at the centre box is truth, park or not. Returns true when
/// adopted. Windows-only in effect (virtual_centre is None elsewhere).
fn adopt_local_truth(router: &mut EdgeRouter, x: u32, y: u32) -> bool {
    if let Some((cx, cy)) = kvm_platform::capture::virtual_centre() {
        if is_park_residue(x, y, cx, cy) && router.near_crossing_edge(64) {
            return false;
        }
    }
    router.resync_if_local(x, y);
    true
}

fn resync_home_to_truth(router: &mut EdgeRouter, capture_control: &CaptureGuard) {
    // A cursor still sitting on the drive park is not desktop truth: the
    // park is the screen center while driving, while the router already
    // knows where control landed. Every caller warps to
    // router.cursor_position() right after this, so skip the resync (and
    // pre-warp) instead of adopting the park as the home position.
    let park_hint = kvm_platform::capture::take_park_hint();
    if let Ok(Some((x, y))) = kvm_platform::capture::current_cursor_position() {
        // Tolerance, not a pixel match: the raw/slow sampler arms warp
        // the cursor home asynchronously, so at the return instant it
        // can sit a few px off the exact park. Any position this close
        // to the park is park residue — local input was suppressed for
        // the whole drive, so no genuine user intent can live there —
        // and adopting it would rest the cursor at screen centre
        // instead of the router's landing edge.
        let at_park_hint = park_hint.is_some_and(|(park_x, park_y)| {
            (i64::from(x) - i64::from(park_x)).abs() <= 16
                && (i64::from(y) - i64::from(park_y)).abs() <= 16
        });
        // The park hint races this resync: it is published by the capture
        // helper when suppression drops and relayed ahead of the next
        // forwarded input frame, so at the return instant it may not
        // have landed yet — and the cursor still sits exactly on the
        // park. On Windows the park IS the screen centre, so a cursor
        // found there at a homecoming is residue by construction (the
        // same suppressed-drive argument as the hint arm): warp to the
        // landing edge instead of adopting centre. This was the
        // "enters in the middle of the screen on Windows" report — the
        // router logged the correct edge landing, then this resync
        // adopted the park and every caller warped to centre. Mint has
        // no centre park, so this arm stays Windows-only.
        #[cfg(target_os = "windows")]
        let at_centre = {
            // Primary check: the REAL virtual-desktop centre the park
            // actually uses (multi-monitor / negative-origin safe). The
            // layout-screen centre stays as a fallback for when the
            // metrics query is unavailable.
            let virtual_hit = kvm_platform::capture::virtual_centre()
                .is_some_and(|(cx, cy)| is_park_residue(x, y, cx, cy));
            let layout = router.layout();
            let layout_hit = layout
                .self_screen
                .and_then(|screen_id| layout.screen(screen_id))
                .is_some_and(|screen| cursor_at_screen_centre(x, y, screen.width, screen.height));
            virtual_hit || layout_hit
        };
        #[cfg(not(target_os = "windows"))]
        let at_centre = false;
        if at_park_hint || at_centre {
            let (landing_x, landing_y) = router.cursor_position();
            // Through CaptureGuard (ack-wait + show-after-warp), NOT the
            // platform direct warp: a direct warp here raced the helper
            // glue (centre→edge→centre→edge dance) and bypassed the
            // shield-hold sequencing entirely.
            let _ = capture_control.warp_cursor(landing_x, landing_y);
            return;
        }
        adopt_local_truth(router, x, y);
    }
}

/// MWB lastJump parity: ignore a new edge transfer within 100ms of the last
/// completed one, so two facing edges can never ping-pong the cursor
/// forever. Pure so the determinism is unit-tested.
fn transfer_debounced(last_transfer: Option<std::time::Instant>) -> bool {
    last_transfer.is_some_and(|when| when.elapsed() < Duration::from_millis(25))
}

/// Best-effort release of local-input suppression. A failed ungrab must
/// NEVER abort drive teardown (or kill the child): the cleanup after it
/// (warp, status, barriers) still has to run. Belief follows reality —
/// the flag clears ONLY on success, so the keep-alive reaper keeps
/// retrying a resisting hold every 5s instead of forgetting it. The old
/// unconditional clear wedged the hold forever: daemon belief false while
/// the platform grab stayed held (keys/clicks dead, cursor moving).
/// DUAL-SCROLL ARMOR: every drive end MUST pass through here (never a
/// bare set_exclusive(false)), or the belief flag lies and the reaper
/// either leaks a hold (dead local input) or — if a later path clears
/// belief without releasing — drops suppression mid-drive (dual scroll).
fn release_suppression(capture_control: &CaptureGuard, requested: Option<&mut bool>) {
    if let Err(error) = capture_control.set_exclusive(false) {
        tracing::warn!(%error, "suppression release failed; belief kept, reaper will retry");
        return;
    }
    if let Some(requested) = requested {
        *requested = false;
    }
}

/// Reaper predicate: suppression was requested for a drive, but no drive
/// is active anymore — the hold must be released now. Pure for tests.
fn stale_hold_needs_release(drive_active: bool, suppression_requested: bool) -> bool {
    suppression_requested && !drive_active
}

/// Last drive-task heartbeat, millis since the Unix epoch. Every task that
/// can hold local suppression stamps it on its hot path (throttled to
/// ~10Hz); the capture thread and the watchdog below read it. A stale
/// stamp while suppression is desired means the task is wedged — the
/// permanent-freeze class (local input dead, and every in-task watchdog
/// stalled on the same task). Never stamped = 0 = not stale (startup,
/// or paths that never suppress).
static TASK_HEARTBEAT_MS: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

/// Last watchdog actuation, same clock. Bounds the loud log + any forced
/// release to one volley per 30s while a wedge persists.
static WATCHDOG_ACTED_MS: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

fn heartbeat_now_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|elapsed| elapsed.as_millis() as u64)
        .unwrap_or(0)
}

/// Stamp task liveness. Call on every hot-path tick of every
/// suppression-holding task (topology events, keep-alive, probes).
fn stamp_task_heartbeat() {
    use std::sync::atomic::Ordering;
    let now = heartbeat_now_ms();
    if now.saturating_sub(TASK_HEARTBEAT_MS.load(Ordering::Relaxed)) >= 100 {
        TASK_HEARTBEAT_MS.store(now, Ordering::Relaxed);
    }
}

/// Millis since the last stamp, or None when nothing ever stamped.
/// Pure-ish (reads the global clock + stamp); the threshold lives with
/// the callers so tests pin the arithmetic, not the policy.
fn task_heartbeat_stale_ms() -> Option<u64> {
    let last = TASK_HEARTBEAT_MS.load(std::sync::atomic::Ordering::Relaxed);
    if last == 0 {
        return None;
    }
    Some(heartbeat_now_ms().saturating_sub(last))
}

/// Independent suppression watchdog: a plain OS thread OUTSIDE tokio and
/// outside the capture thread, so it keeps ticking when a wedged drive
/// task stalls everything else. Past 12s without a stamp it fires (at
/// most one volley per 30s): on Windows it force-releases the process
/// hook suppression directly (the helper has its own send-stall release,
/// see run_capture_helper); elsewhere it logs loudly — the capture
/// thread owns the real backend release there (see start_capture).
/// A healthy task stamps every ≤5s (keep-alive), usually every event, so
/// a firing watchdog is proof of a wedge, never a slow drive. (12s, not
/// 4: the 5s keep-alive interval made 4s fire on every idle cycle —
/// log spam with zero wedges. 12s is still far below the 45s input
/// lease, so a genuinely frozen desktop frees fast.)
fn spawn_suppression_watchdog() {
    static STARTED: std::sync::OnceLock<()> = std::sync::OnceLock::new();
    STARTED.get_or_init(|| {
        let _ = std::thread::Builder::new()
            .name("thekvm-suppression-watchdog".into())
            .spawn(|| loop {
                std::thread::sleep(std::time::Duration::from_secs(2));
                let Some(stale_ms) = task_heartbeat_stale_ms() else {
                    continue;
                };
                if stale_ms < 12_000 {
                    continue;
                }
                use std::sync::atomic::Ordering;
                let now = heartbeat_now_ms();
                if now.saturating_sub(WATCHDOG_ACTED_MS.load(Ordering::Relaxed)) < 30_000 {
                    continue;
                }
                WATCHDOG_ACTED_MS.store(now, Ordering::Relaxed);
                #[cfg(target_os = "windows")]
                {
                    // Clearing only BLOCK_LOCAL is not enough: the capture
                    // loop re-arms it from the shared exclusive flag every
                    // 100ms. Latch the force-release so local input stays
                    // alive until a fresh drive explicitly re-engages.
                    kvm_platform::capture::force_release_local_input();
                    kvm_platform::capture::set_exclusive(false);
                    tracing::error!(
                        stale_ms,
                        "suppression watchdog: drive task wedged; force-released local input"
                    );
                }
                #[cfg(not(target_os = "windows"))]
                {
                    tracing::error!(
                        stale_ms,
                        "suppression watchdog: drive task wedged; capture thread owns the backend release"
                    );
                }
            });
    });
}

/// Capture-thread watchdog actuation, shared by every stall path in the
/// capture thread (see TASK_HEARTBEAT_MS): when the drive task has not
/// ticked for 4s while suppression is still desired, release the backend
/// in hand and clear the desire, so local input never freezes
/// permanently. A recovered task re-engages on its next transition.
/// (4s, not 8: with tiered sends a healthy task stamps constantly, so 4s
/// stale is proof of a wedge; the old 8s left the desktop frozen twice
/// as long per network blip.)
/// Drive-task progress step for wedge forensics: checkpoints store a
/// step code at arm/await boundaries; when the capture-thread watchdog
/// fires (task heartbeat stale >4s), the log names the exact step the
/// task was inside. A 20s route-arm wedge (2026-12-12 live trace) had
/// every await individually bounded on paper — the step code is what
/// turns the next occurrence from archaeology into a one-line answer.
/// Stores are one relaxed atomic per checkpoint (arm entries and send
/// boundaries only, never per-packet loops beyond the Forward sends).
static DRIVE_STEP: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);

fn drive_step(code: u32) {
    DRIVE_STEP.store(code, std::sync::atomic::Ordering::Relaxed);
}

fn drive_step_name(code: u32) -> &'static str {
    match code {
        1 => "handler-entry",
        2 => "after-route",
        3 => "forward-udp-send",
        4 => "forward-stream-send",
        5 => "handoff-arm",
        61 => "resume-handoff-write",
        62 => "resume-statesync-write",
        63 => "resume-initial-clipboard",
        64 => "resume-first-event-write",
        8 => "returnhome-arm",
        9 => "returnhome-warp",
        10 => "signal-arm",
        11 => "peer-return-warp",
        _ => "unknown",
    }
}

fn watchdog_release_if_task_wedged(
    backend: &mut Option<Box<dyn kvm_platform::capture::CaptureBackend>>,
    thread_exclusive: &std::sync::atomic::AtomicBool,
) {
    use std::sync::atomic::Ordering;
    if !thread_exclusive.load(Ordering::Acquire) {
        return;
    }
    let Some(stale_ms) = task_heartbeat_stale_ms() else {
        return;
    };
    if stale_ms <= 4_000 {
        return;
    }
    let step = DRIVE_STEP.load(Ordering::Relaxed);
    tracing::error!(
        stale_ms,
        step,
        step_name = drive_step_name(step),
        "drive task wedged with suppression held; capture thread releasing local input"
    );
    if let Some(active) = backend.as_mut() {
        let _ = active.set_exclusive(false);
    }
    thread_exclusive.store(false, Ordering::Release);
}

/// Bounded reliable send for the capture thread: retries a full channel
/// every 20ms instead of parking forever, running the wedged-task
/// release on every stall — so a wedged drive task costs events (which
/// nobody can drive with anyway), never the capture thread or local
/// input. True once sent; false when the channel closed or stop was
/// requested (the caller exits either way).
fn capture_send_bounded(
    tx: &tokio::sync::mpsc::Sender<CapturedEvent>,
    mut pending: CapturedEvent,
    stop: &std::sync::atomic::AtomicBool,
    backend: &mut Option<Box<dyn kvm_platform::capture::CaptureBackend>>,
    thread_exclusive: &std::sync::atomic::AtomicBool,
) -> bool {
    loop {
        match tx.try_send(pending) {
            Ok(()) => return true,
            Err(tokio::sync::mpsc::error::TrySendError::Closed(_)) => return false,
            Err(tokio::sync::mpsc::error::TrySendError::Full(stalled)) => {
                pending = stalled;
                if stop.load(std::sync::atomic::Ordering::Acquire) {
                    return false;
                }
                watchdog_release_if_task_wedged(backend, thread_exclusive);
                std::thread::sleep(std::time::Duration::from_millis(20));
            }
        }
    }
}

/// Starvation predicate: this many consecutive active-episode Pings with
/// no Pong answer proves the peer app is not reading the episode stream
/// (twelve Pings at the 5s cadence is ~60s). Pure for tests.
fn drive_starved(unacked_pings: u32) -> bool {
    unacked_pings >= 12
}

/// Cooldown after a FAILED episode dial: the peer is unreachable, busy, or
/// gone, and the cursor sits at the edge pouring motion events in — without
/// a pause every one of them would open a full QUIC handshake (the dial
/// storm that flapped control and stuttered the cursor). Pure so the
/// determinism is unit-tested.
fn episode_cooling_down(last_failed_episode: Option<std::time::Instant>) -> bool {
    last_failed_episode.is_some_and(|when| when.elapsed() < Duration::from_secs(1))
}

/// Cooldown after yielding to an inbound drive: the local user may still
/// be holding against the edge, and without a pause their next push
/// would instantly re-take the peer — which yields back — ping-ponging
/// the drive while both users hold opposite edges. 350ms, not seconds:
/// a re-push inside a third of a second is almost certainly the still-
/// held edge (refuse it), while a deliberate push a beat later must
/// cross at once — the old 2s wait is exactly the "wiggle away and back
/// a few times" ritual. The fresh-entry retreat latch stays the
/// structural anti-flap guard, so the shorter time loses no safety.
/// Pure for tests.
fn yield_cooling_down(last_yield: Option<std::time::Instant>) -> bool {
    last_yield.is_some_and(|when| when.elapsed() < Duration::from_millis(200))
}

/// Candidate control endpoints that may know about a live inbound drive.
///
/// The topology child reads its layout from `data_dir()` (the user dir the
/// UI pins via THEKVM_DATA_DIR), but the privileged daemon owns the inbound
/// input slot and serves its control socket from the system dir (and the UI
/// publishes that dir to children via THEKVM_DAEMON_DIR). Querying only the
/// child dir misses the inbound session that must pre-empt our outbound
/// drive — the whole "must move the Mint mouse home first" deadlock. Pure
/// for tests (env read only for the daemon-dir override).
fn daemon_control_candidates(primary: &std::path::Path) -> Vec<std::path::PathBuf> {
    let mut dirs = vec![primary.to_path_buf()];
    if let Ok(daemon_dir) = std::env::var("THEKVM_DAEMON_DIR") {
        let trimmed = daemon_dir.trim();
        if !trimmed.is_empty() {
            let path = std::path::PathBuf::from(trimmed);
            if !dirs.contains(&path) {
                dirs.push(path);
            }
        }
    }
    let system = system_data_dir();
    if !dirs.contains(&system) {
        dirs.push(system);
    }
    dirs
}

/// Snapshot of per-peer inbound input activity: fingerprint hex ->
/// (input events received on the live session, age of the newest one).
/// Best effort with a short per-candidate timeout — a missing socket
/// simply contributes nothing. Takes the MAX per fingerprint across
/// candidates so overlapping dirs that reach the same daemon can never
/// double-count.
///
/// WARNING (freeze class): every call awaits up to 3x200ms of socket
/// timeouts. It must NEVER run on the drive hot path — a contended
/// endpoint stalls routing with suppression held for most of every
/// second, which reads exactly like a freeze (dead input, fresh
/// heartbeat, blind watchdogs). Drive probes read [`InboundCache`]
/// instead; this stays as the background poller's fetch.
async fn snapshot_inbound_inputs(
    candidates: &[std::path::PathBuf],
) -> (
    std::collections::HashMap<String, u64>,
    std::collections::HashSet<String>,
) {
    let mut totals: std::collections::HashMap<String, u64> = std::collections::HashMap::new();
    let mut driving: std::collections::HashSet<String> = std::collections::HashSet::new();
    for dir in candidates {
        let request =
            crate::control::request(dir.clone(), kvm_protocol::control::ControlRequest::Status);
        let response = tokio::time::timeout(Duration::from_millis(200), request).await;
        if let Ok(Ok(kvm_protocol::control::ControlResponse::Status(status))) = response {
            for session in &status.sessions {
                totals
                    .entry(session.fingerprint_hex.clone())
                    .and_modify(|total| {
                        *total = (*total).max(session.input_events);
                    })
                    .or_insert(session.input_events);
                // Driving (cursor taken), not merely linked: the
                // idle-dual arbitration below reads it. Older daemons
                // report false — their links keep the pre-arbitration
                // behavior (growth-yield only).
                //
                // The flag alone is a STALE claim: it is set once per
                // session and cleared only when that session ends, and a
                // two-way-edge dial-back keeps the session open for the
                // whole session. Reading it raw made every later drive
                // read as "the peer is driving us", so 0.9.5-0.9.57 hung
                // up 5s into perfectly healthy crossings (the
                // "dual idle drive" flap) and pre-empted them on a single
                // stray inbound event. It is only evidence of an ACTIVE
                // takeover when the peer also moved recently; without a
                // freshness stamp (older daemon) we deliberately trust
                // the counter signal alone and never pre-empt on the flag.
                if peer_drive_is_active(session.driving, session.last_input_age_ms) {
                    driving.insert(session.fingerprint_hex.clone());
                }
            }
        }
    }
    (totals, driving)
}

/// Background-polled inbound snapshot cache (see
/// [`snapshot_inbound_inputs`]): the drive probes read the latest warm
/// snapshot without awaiting any socket, so endpoint contention costs a
/// stale read, never a stalled drive task.
#[derive(Debug, Default, Clone)]
struct InboundSnapshot {
    totals: std::collections::HashMap<String, u64>,
    driving: std::collections::HashSet<String>,
}

type InboundCache = std::sync::Arc<std::sync::Mutex<InboundSnapshot>>;

/// Spawn the background poller for `control_dirs`, refreshing `cache`
/// every 300ms while a drive is active, and sleeping at 0% CPU when local.
fn spawn_inbound_poller(
    cache: InboundCache,
    control_dirs: Vec<std::path::PathBuf>,
    active_flag: std::sync::Arc<std::sync::atomic::AtomicBool>,
    wake: std::sync::Arc<tokio::sync::Notify>,
) {
    tokio::spawn(async move {
        let mut tick = tokio::time::interval(Duration::from_millis(300));
        tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        loop {
            if !active_flag.load(std::sync::atomic::Ordering::Relaxed) {
                wake.notified().await;
            } else {
                tick.tick().await;
            }
            if !active_flag.load(std::sync::atomic::Ordering::Relaxed) {
                continue;
            }
            let (totals, driving) = snapshot_inbound_inputs(&control_dirs).await;
            if let Ok(mut slot) = cache.lock() {
                slot.totals = totals;
                slot.driving = driving;
            }
        }
    });
}

/// Fresh inbound input since the baseline snapshot, and refresh the
/// baseline to the current snapshot. Returns the total event growth.
///
/// This is the authoritative inbound-drive signal for auto-yield: unlike
/// the divert/echo counters it works under an X11 Core grab (Mint Xorg
/// refuses XIGrabDevice, so core events carry no source id and the
/// divert counter never grows) and for motion-only Windows drives (raw
/// motion carries no ECHO_TAG). Unlike 0.9.32's session-EXISTENCE check
/// it cannot fire on an idle link: with a two-way edge the peer's
/// dial-back session stays open persistently (5s keep-alive Pings), so
/// existence is true 100% of connected time and yielded every crossing
/// ~85ms after handoff, both directions.
///
/// Rules (all deliberate against false yields):
/// - only STRICT growth over a previously-seen baseline fires;
/// - a fingerprint seen for the first time is recorded WITHOUT firing
///   (a redialed session resets its counter; firing on it would yank a
///   healthy drive the moment the peer redials);
/// - a counter that reset (current < baseline) refreshes the baseline
///   without firing.
///
/// Callers absorb one snapshot per drive start (see
/// `inbound_baselines_fresh`) so an older drive's input can never fire a
/// later crossing. Pure for tests.
fn inbound_inputs_growth(
    baseline: &mut std::collections::HashMap<String, u64>,
    current: &std::collections::HashMap<String, u64>,
) -> u64 {
    let mut growth = 0u64;
    for (fingerprint, count) in current {
        match baseline.get(fingerprint) {
            Some(previous) if *count > *previous => {
                growth = growth.saturating_add(count - previous);
            }
            Some(_) => {
                // Counted at or below the baseline (a counter that reset, or
                // no new input): refresh only, never fire.
            }
            None => {
                // First sighting mid-drive: record, never fire (a fresh
                // session that already carries input still proves
                // nothing about THIS drive — the next probe catches a
                // peer that keeps driving).
            }
        }
        baseline.insert(fingerprint.clone(), *count);
    }
    growth
}

/// Shared inbound-yield probe body (300ms fast probe + 5s keep-alive
/// backup): fresh inbound input pre-empts our drive within one tick.
/// Rest does not. A quiet drive holds until the cursor returns past the
/// facing edge or [`inbound_yield_fires`] sees a real takeover.
/// Post-handoff settle for the inbound-growth yield (see
/// probe_inbound_yield): inside this window after a crossing commits, small
/// inbound growth is the crossing's own echo (the peer injects our drive,
/// its capture feeds our just-opened drive back), never a counter-drive.
/// Only a LARGE burst inside the window proves a real takeover (a human
/// pushing back produces dozens of events per tick). Pure for tests.
const INBOUND_SETTLE_MS: u64 = 1_000;
const INBOUND_SETTLE_BURST: u64 = 20;

/// Absorb threshold for inbound growth while OUR drive is hot (see
/// probe_inbound_yield): the peer's echo of our own injected motion keeps
/// trickling for as long as we drive, not just the first second — a few
/// events per tick with nobody at the other keyboard. While we are
/// actively sending outbound input, only a strong counter-run proves the
/// peer's human is pushing back through our drive. A real counter-drive
/// (Handoff first, then sustained input) clears 10 events inside one or
/// two 300ms ticks, so intent still pre-empts fast. Pure for tests.
const INBOUND_HOT_DRIVE_BURST: u64 = 10;

/// How recently WE must have forwarded input for our drive to count as
/// hot (see above): continuous motion re-stamps every event, so 500ms
/// covers any live drive without covering a parked one.
const OUTBOUND_HOT_MS: u64 = 500;

/// Absorb threshold behind the rules above: settle window first, then
/// hot-drive stickiness, otherwise zero (the predicate decides). Pure
/// for tests.
fn inbound_absorb_threshold(open_for_ms: u64, outbound_hot: bool) -> u64 {
    if open_for_ms < INBOUND_SETTLE_MS {
        INBOUND_SETTLE_BURST
    } else if outbound_hot {
        INBOUND_HOT_DRIVE_BURST
    } else {
        0
    }
}

#[allow(clippy::too_many_arguments)]
async fn probe_inbound_yield(
    router: &mut EdgeRouter,
    active: &mut Option<TopologySession>,
    parked: &mut Option<TopologySession>,
    capture_control: &CaptureGuard,
    discarded_event_barrier: &mut u64,
    last_transfer: &mut Option<std::time::Instant>,
    last_yield: &mut Option<std::time::Instant>,
    suppression_requested: &mut bool,
    inbound_baseline: &mut std::collections::HashMap<String, u64>,
    inbound_baselines_fresh: &mut bool,
    last_outbound_input: &Option<std::time::Instant>,
    last_inbound_growth_at: &mut Option<std::time::Instant>,
    inbound_cache: &InboundCache,
) {
    // Fresh-inbound-input path (see inbound_inputs_growth): the first
    // probe of a drive only records its baseline, so input the peer sent
    // on an older drive can never fire a new crossing. Reads the
    // background-polled cache (see spawn_inbound_poller) — never a
    // socket: a contended endpoint costs a stale read here, never a
    // stalled drive task with suppression held (the freeze shape).
    let (current, driving) = inbound_cache
        .lock()
        .map(|slot| (slot.totals.clone(), slot.driving.clone()))
        .unwrap_or_default();
    let growth = if *inbound_baselines_fresh {
        inbound_inputs_growth(inbound_baseline, &current)
    } else {
        *inbound_baseline = current;
        *inbound_baselines_fresh = true;
        0
    };
    // Any inbound growth is inbound activity. Rest itself is not a yield:
    // a quiet drive holds until the cursor comes home or
    // `inbound_yield_fires` sees a real takeover. The old 5s idle-dual
    // timer treated that rest as a standoff and flapped suppression.
    if growth > 0 {
        *last_inbound_growth_at = Some(std::time::Instant::now());
    }
    // Desensitized (see inbound_yield_fires): a Handoff-less stray (one
    // echo/noise event, growth=1, nobody driving) is absorbed into the
    // baseline, never a yield — the sudden mid-display exit shape. A
    // peer that truly takes the cursor sends a Handoff first (driving
    // non-empty, and FRESH — see snapshot_inbound_inputs), so intent still
    // pre-empts within one 300ms tick.
    //
    // Post-handoff settle (see INBOUND_SETTLE_MS): the growth above is
    // measured against a baseline taken when THIS drive opened, but the
    // first second of any drive is full of its own echo — the peer's
    // capture feeds our injected motion back as fresh inbound input
    // (3-24 events inside half a second on real links). Small growth that
    // early is absorbed, never a yield; only a large burst proves the
    // peer's human is pushing back through our drive. The transfer stamp
    // doubles as the drive-open clock (stamped at every handoff commit).
    //
    // Hot-drive stickiness (see INBOUND_HOT_DRIVE_BURST): the echo does
    // not stop after the first second — it trickles for as long as we
    // keep driving. While our own outbound input is flowing, small
    // inbound growth is still echo; a real counter-drive clears the
    // higher bar within a tick or two and still pre-empts fast.
    let open_for_ms = last_transfer
        .map(|when| {
            std::time::Instant::now()
                .saturating_duration_since(when)
                .as_millis()
                .min(u128::from(u64::MAX)) as u64
        })
        .unwrap_or(u64::MAX);
    let outbound_hot = last_outbound_input
        .is_some_and(|when| when.elapsed() < Duration::from_millis(OUTBOUND_HOT_MS));
    if growth < inbound_absorb_threshold(open_for_ms, outbound_hot) {
        return;
    }
    let peer_driving = !driving.is_empty();
    if inbound_yield_fires(growth, peer_driving) {
        let observed = kvm_platform::capture::inbound_while_driving_count();
        tracing::info!(
            growth,
            peer_driving,
            "fresh peer input arrived while driving; yielding to the inbound drive"
        );
        yield_drive_to_inbound(
            router,
            active,
            parked,
            capture_control,
            discarded_event_barrier,
            last_transfer,
            last_yield,
            suppression_requested,
            observed,
        )
        .await;
    }
    // Do not put a rest timer back. `idle_rest_yields` stays false.
    let _ = idle_rest_yields();
    let _ = last_outbound_input;
}

/// Resting on the peer screen is not abandonment. Real takeover is
/// [`inbound_yield_fires`]. Kept as a named pin so a future edit cannot
/// treat idle time as a yield without failing the test.
fn idle_rest_yields() -> bool {
    false
}

/// Step the router cursor a few pixels inside the screen after a refused
/// handoff (Deskflow `avoidJumpZone` parity): without it the cursor rests
/// one pixel from the edge and the very next motion event re-crosses, so a
/// dead peer flaps control local→driving→local at event rate. With it the
/// user simply keeps pushing — a fresh, deliberate crossing retries.
fn park_inside(router: &mut EdgeRouter, edge: kvm_core::Edge) {
    // Deskflow denial semantics: a refused crossing pins the cursor
    // exactly ON the border pixel — the user is visibly pushing against
    // the edge they are trying to cross. (This used to step 8px INSIDE;
    // that created an invisible dead zone the next push had to re-travel
    // and read as "exit fires before/after the edge feels wrong".)
    // The along-edge coordinate is the tracked one, unchanged.
    let (x, y) = router.cursor_position();
    let (px, py) = match router.layout().screen(router.local_screen()) {
        Some(screen) => exit_border_point(edge, (x, y), screen.width, screen.height),
        None => (x, y),
    };
    // Best effort: a failure here just leaves the cursor where it was.
    // Deliberately gate-free (see place_local_cursor): this pin exists
    // so the next outward push retries from the edge itself, and arming
    // the fresh-entry gate here would swallow exactly that push — the
    // "stuck at the edge until wiggled inside" shape. The short transfer
    // debounce already paces re-crossings; no state gate is needed.
    let _ = router.place_local_cursor(px, py);
}

/// Handoff-remainder shape test: true when ONE fling event carried the
/// whole crossing budget on its own (see the Handoff arm). The router
/// preserves the final overflow as a relative event, so its magnitude is
/// exactly the last event's overshoot: at or past EDGE_PUSH_PX the drive
/// opened on a single giant delta from wherever the cursor was — the only
/// shape the phantom veto may refuse. Anything smaller accumulated across
/// events (a sustained deliberate push, possibly over many small deltas),
/// and the veto must not second-guess it: re-pinning truth there is what
/// reads as "stuck at the edge until wiggled". Pure for tests.
fn handoff_is_single_fling(event: InputEvent) -> bool {
    match event {
        InputEvent::MouseMove { dx, dy } => {
            i64::from(dx).abs().saturating_add(i64::from(dy).abs()) >= kvm_core::EDGE_PUSH_PX
        }
        _ => true,
    }
}

/// Truth slack for a single giant fling: its own frame can outrun the OS
/// position update by a few pixels, and the settle loop re-reads for up to
/// 120ms until truth catches up.
const FLING_TRUTH_SLACK_PX: i64 = 3;

/// Truth slack for a sustained push: the visible pointer must sit on
/// the last pixel (or within rounding distance of it) before a
/// crossing commits. Was 0 — but at 125% DPI the logical/physical
/// disagreement alone is 1-2 px, so crossings veto→re-pin→push-again
/// cycled at edges (visible sticking/wobble). 2 px covers the rounding
/// disagreement while edge-adjacent buttons stay clickable.
const SUSTAINED_TRUTH_SLACK_PX: i64 = 2;

/// Pixel distance between the visible OS pointer and `edge` of a
/// `width`x`height` screen. 0 means the pointer's visible tip is on the
/// last addressable pixel before the crossing; any positive value means it
/// is still visibly short of the edge. Right/bottom use `width-1`/`height-1`
/// so the final pixel is exactly gap 0 regardless of display scaling.
fn edge_truth_gap(edge: kvm_core::Edge, width: u32, height: u32, x: u32, y: u32) -> i64 {
    match edge {
        kvm_core::Edge::Left => i64::from(x),
        kvm_core::Edge::Right => i64::from(width.saturating_sub(1)).saturating_sub(i64::from(x)),
        kvm_core::Edge::Top => i64::from(y),
        kvm_core::Edge::Bottom => i64::from(height.saturating_sub(1)).saturating_sub(i64::from(y)),
    }
}

/// Whether a measured truth gap is close enough to commit a crossing.
fn truth_gap_allows(gap: i64, single_fling: bool) -> bool {
    let slack = if single_fling {
        FLING_TRUTH_SLACK_PX
    } else {
        SUSTAINED_TRUTH_SLACK_PX
    };
    gap <= slack
}

/// Truth-at-crossing gate: the visible pointer must actually be at the
/// edge when a handoff commits. The router integrates raw deltas, which
/// can run ahead of the OS pointer (input scaling, capture-vs-sprite
/// order, warps); committing there is exactly "it exits before the cursor
/// really reached the edge". Returns the OS truth to re-pin to when the
/// crossing must NOT commit (None = proceed): the caller restores local,
/// re-pins, and stays local. Unqueryable platforms (Wayland) and failed
/// reads fail OPEN: today's behavior, never a new can't-cross.
///
/// A sustained push (budget accumulated over many events) is refused on a
/// single stale-far read with no penalty: the OS cursor is visibly inside,
/// so the user's still-continuing push simply carries on and crosses once
/// truth arrives at the edge. The next event retries — at 125–1000Hz that
/// is invisible, and parking the pointer (as refusing a dead peer does)
/// would punish a deliberate push.
///
/// A single giant fling is different: the same fling that outran the
/// pointer path also outran the OS's own position update, so a genuine
/// edge push can read 55px short (live log). Truth must therefore SETTLE
/// before it convicts a fling: re-read for a short window and proceed as
/// soon as the cursor sits within the fling slack. A true phantom (cursor
/// physically mid-screen) keeps answering mid-screen for the whole
/// window, so it is still refused — only the false conviction (and its
/// punitive restore + re-push) goes away.
async fn handoff_truth_veto(
    router: &EdgeRouter,
    from: ScreenId,
    edge: kvm_core::Edge,
    single_fling: bool,
) -> Option<(u32, u32)> {
    // Slack and gap arithmetic live in edge_truth_gap/truth_gap_allows so
    // the near-edge refusal is unit-tested, not just logged.
    // One 60Hz frame is 16ms; 120ms covers driver/desktop-compositor lag
    // without ever reading as a pause on the refused gesture.
    const SETTLE: Duration = Duration::from_millis(120);
    const POLL: Duration = Duration::from_millis(20);
    // Truth must come from the desktop that receives input; a Session-0
    // process would read a headless pointer and veto every crossing.
    #[cfg(target_os = "windows")]
    if !crate::windows_helper::desktop_receives_input() {
        return None;
    }
    let screen = router.layout().screen(from)?;
    let deadline = std::time::Instant::now() + if single_fling { SETTLE } else { Duration::ZERO };
    loop {
        let Ok(Some((truth_x, truth_y))) = kvm_platform::capture::current_cursor_position() else {
            return None;
        };
        let gap = edge_truth_gap(edge, screen.width, screen.height, truth_x, truth_y);
        if truth_gap_allows(gap, single_fling) {
            return None;
        }
        if std::time::Instant::now() >= deadline {
            tracing::info!(
                ?edge,
                single_fling,
                truth_gap_px = gap,
                truth_x,
                truth_y,
                "phantom handoff vetoed: OS cursor is not at the edge; staying local"
            );
            return Some((truth_x, truth_y));
        }
        tokio::time::sleep(POLL).await;
    }
}

/// Yield the outbound drive to a concurrent inbound one: park our episode
/// (warm resume later), release the local suppression grab, and come home.
/// Without this the peer drives into a held grab — their cursor stays
/// invisible and their clicks land in our invisible grab window until our
/// mouse physically returns home. Mirrors the ReturnHome arm's teardown
/// exactly (park, release, barrier, transfer stamp, restore, warp), plus
/// the yield stamp that paces re-pushes (see yield_cooling_down).
#[allow(clippy::too_many_arguments)]
async fn yield_drive_to_inbound(
    router: &mut EdgeRouter,
    active: &mut Option<TopologySession>,
    parked: &mut Option<TopologySession>,
    capture_control: &CaptureGuard,
    discarded_event_barrier: &mut u64,
    last_transfer: &mut Option<std::time::Instant>,
    last_yield: &mut Option<std::time::Instant>,
    suppression_requested: &mut bool,
    diverted: u64,
) {
    let Some(mut session) = active.take() else {
        return;
    };
    let target = session.target;
    // Suppression FIRST, network teardown after: the peer stream may be
    // half-dead (finish is bounded but still waits), and local input
    // must never wait on it — clicks-dead-while-cursor-moves is exactly
    // a held grab outliving its drive. Every teardown path below keeps
    // this order (never a bare set_exclusive(false) either — see
    // release_suppression).
    release_suppression(capture_control, Some(&mut *suppression_requested));
    // Warp BEFORE the ReleaseAll await (warp-while-hidden, see the idle
    // arm): the shield hold keeps the cursor concealed until the warp
    // lands at the edge.
    *discarded_event_barrier =
        (*discarded_event_barrier).max(capture_control.snapshot().last_event_id);
    *last_transfer = Some(std::time::Instant::now());
    *last_yield = Some(std::time::Instant::now());
    let _ = router.restore_local(target);
    resync_home_to_truth(router, capture_control);
    let (x, y) = router.cursor_position();
    let _ = capture_control.warp_cursor(x, y);
    // Parked streams keep pinging, so held state would outlive the yield
    // (see the ReturnHome arm): release it before parking, bounded.
    let release_poisoned = write_frame_bounded(
        &mut session.send,
        &WireMessage::ReleaseAll,
        Duration::from_millis(300),
    )
    .await
    .is_err();
    if release_poisoned {
        // Partial frame: never park a desynced stream for reuse.
        tokio::spawn(session.finish());
    } else if let Some(stale) = parked.replace(session) {
        tokio::spawn(stale.finish());
    }
    // Retreat latch: the local cursor is back at the facing edge with the
    // peer actively driving — an instant re-push would re-open into their
    // drive and ping-pong (yield, park, re-push, slow fresh open, repeat).
    // Re-seed through the fresh-entry gate so the next crossing needs a
    // deliberate retreat inside first; parked-resume re-crossings stay
    // instant for the user who genuinely pulls back and pushes again.
    let _ = router.set_local_cursor_position(x, y);
    tracing::info!(?target, diverted, x, y, "peer is driving us while we drive them; yielding to the inbound drive (ours parked for resume)");
    eprintln!("THEKVM_STATUS local");
}

struct TopologyEventContext<'a> {
    router: &'a mut EdgeRouter,
    identity: &'a Identity,
    peers: &'a PeerBook,
    capture_control: &'a CaptureGuard,
    active: &'a mut Option<TopologySession>,
    parked: &'a mut Option<TopologySession>,
    link: Option<&'a TopologyLink>,
    last_transfer: &'a mut Option<std::time::Instant>,
    last_failed_episode: &'a mut Option<std::time::Instant>,
    node_name: &'a str,
    sequence: &'a mut u64,
    request_lock_screen: bool,
    mode: Mode,
    local_geometry: Option<ScreenGeometry>,
    clipboard_enabled: bool,
    /// Borrowed loop-owned snapshot (rebuilt only on clipboard change):
    /// cloning the payload per event was multi-MB memcpy on the drive
    /// task at motion rate under RAM pressure.
    initial_clipboard: &'a ClipboardInitial,
    clipboard_revision: &'a mut u64,
    /// Per-link clipboard cap (Settings, default 2MB), loop-local copy.
    clipboard_max_bytes: u64,
    dir: &'a std::path::Path,
    discarded_event_barrier: &'a mut u64,
    /// Scroll events routed locally while nobody is driven (scroll alone
    /// never opens a crossing). Logged at each handoff: distinguishes a
    /// dead capture hook (zero here too) from scrolling while local.
    local_wheel_dropped: &'a mut u64,
    /// Throttle stamp for the OS-pointer truth resync below.
    last_resync: &'a mut Option<std::time::Instant>,
    /// Throttle stamp for the mid-drive display-dims re-adopt below.
    last_dims_check: &'a mut Option<std::time::Instant>,
    /// Belief flag for the suppression-hold reaper: set on drive start,
    /// cleared on every release.
    suppression_requested: &'a mut bool,
    /// Peer-app heartbeat for the silent-episode watchdog: reset to None
    /// on every drive start (grace until the first Pong), stamped by the
    /// Progress signal.
    last_peer_progress: &'a mut Option<std::time::Instant>,
    /// Consecutive unanswered active-episode Pings (see the loop-local):
    /// reset on drive start and on every Pong.
    unacked_pings: &'a mut u32,
    /// Inbound-while-driving baseline: snapshot of
    /// capture::inbound_while_driving_count() taken when the current
    /// drive started. Growth while `active` means the peer is driving
    /// us back right now — yield instead of diverting them forever.
    divert_baseline: &'a mut u64,
    /// Native-presence reclaim state (see NativeReclaim): while NOBODY
    /// is driven outbound, sustained native input during fresh peer
    /// echo growth ends the peer's inbound drive softly.
    native_reclaim: &'a mut NativeReclaim,
    /// Freshness flag for the loop-local inbound input-activity
    /// baselines (see inbound_inputs_growth): cleared on every handoff
    /// so the first probe of the new drive records instead of firing.
    /// (The map itself lives in loop scope; only the reset travels.)
    inbound_baselines_fresh: &'a mut bool,
    /// Last auto-yield stamp (see yield_cooling_down): fresh yields
    /// refuse new handoffs briefly so opposite-edge holding cannot
    /// ping-pong the drive.
    last_yield: &'a mut Option<std::time::Instant>,
    /// Last event that proved this machine is driving the peer: on the
    /// active drive, the opening crossing itself and any forwarded
    /// event both stamp it. The idle-dual arbitration reads it. Local
    /// input while nobody is driven must not count.
    last_outbound_input: &'a mut Option<std::time::Instant>,
    /// Dialer wants UDP fast-path motion for fresh episodes.
    want_udp_motion: bool,
    /// Consecutive un-sent inputs on the live episode (motion stalls +
    /// real failures, no success between). Trips the stall breaker:
    /// a dead network ends the episode in drops, not in per-event
    /// multi-second timeouts with suppression held (the freeze).
    /// Reset on every sent input and every fresh handoff.
    send_strikes: &'a mut u32,
    /// Wall clock of the first strike in the current run (None when the
    /// count is zero). The breaker needs BOTH count and duration: a
    /// burst of drops under momentary loss must never end the episode
    /// (the mid-display sudden-exit shape) — only sustained silence
    /// with nothing getting through for seconds means dead network.
    send_stall_since: &'a mut Option<std::time::Instant>,
    /// Instant computer switching with Ctrl+Shift+1..9 (see
    /// Config::hotkey_switch_enabled), live copy of the setting.
    hotkey_switch_enabled: bool,
    /// Sender's reverse-scroll setting (see Config::reverse_scroll):
    /// loop-local copy taken at drive start. Wheel deltas are negated
    /// before pinch expansion and the downgrade debt.
    reverse_scroll: bool,
}

/// Stall-breaker trip thresholds: this many consecutive un-sent inputs
/// AND this long with nothing getting through end the episode at once
/// instead of grinding one multi-second timeout per event with
/// suppression held. Either signal alone stays driving: brief loss
/// bursts (high count, short time) recover, and a slow trickle (long
/// time, low count) is congestion, not death. Pure-adjacent consts
/// for the Forward arm below.
const SEND_STALL_BREAKER: u32 = 30;
const SEND_STALL_BREAKER_MS: u64 = 2000;

/// Cold-open bound for a fresh episode dial inside the Handoff arm (see
/// the timeout there): the endpoint knock alone can run 60s on a dead
/// address, and awaiting it inline stalls the whole drive task — no
/// routing, no heartbeat, no probe ticks. 8s fails a dead peer fast
/// (LAN dials land in ms; the 5s pre-warm already covers slow-but-alive
/// peers) while the failed-episode cooldown paces redials.
const COLD_OPEN_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(8);

/// Parked-resume bound (see the Handoff arm): the resume replays a
/// Handoff frame plus state on a stored stream, which is normally instant
/// — but a half-dead park hangs the ordered writes with no timeout of
/// their own. 3s drops the dead park and falls through to the bounded
/// fresh open instead of wedging the drive task.
const PARKED_RESUME_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(3);

/// Stall-breaker predicate: trip only on sustained silence (count AND
/// duration). Pure for tests (the arm owns the counting and clock).
fn stall_breaker_tripped(strikes: u32, stalled_ms: u64) -> bool {
    strikes >= SEND_STALL_BREAKER && stalled_ms >= SEND_STALL_BREAKER_MS
}

/// Yield trigger thresholds (see probe_inbound_yield): a single stray
/// inbound input (echo, resting noise, one redialed-event) must never
/// yank control home mid-display. A peer that truly takes the cursor
/// always sends a Handoff first (the `driving` flag), so intent-gated
/// singles still yield instantly while Handoff-less noise needs a
/// sustained run. Pure for tests.
const INBOUND_YIELD_MIN_GROWTH: u64 = 5;

/// How recently the peer must have moved for its "I took the cursor"
/// claim to count as an ACTIVE takeover (see snapshot_inbound_inputs).
/// A genuine takeover is re-stamped by every inbound event plus the
/// handoff itself, so it stays inside this window for as long as the
/// peer's user is actually driving. Past it the claim is history: the
/// dial-back session is still open, but nobody is at the other
/// keyboard, and yielding on that history is what produced the
/// "control is yanked home 5s into every crossing" flap.
const PEER_DRIVE_FRESH_MS: u64 = 2_500;

/// Inbound-yield predicate: fire on a sustained run of fresh peer input,
/// or on ANY fresh input once the peer has taken the cursor (Handoff).
/// Pure for tests (the probe owns the snapshot and baseline).
fn inbound_yield_fires(growth: u64, peer_driving: bool) -> bool {
    growth >= INBOUND_YIELD_MIN_GROWTH || (growth > 0 && peer_driving)
}

/// Drop a captured event that was already in flight when this drive
/// opened. Releases always pass: a barrier-dropped release strands the
/// hold on the receiver. `session_barrier` is the triggering event of
/// the crossing, not a later snapshot, so a click queued just after
/// that motion still crosses.
fn event_passes_barrier(
    event_id: u64,
    discarded: u64,
    session_barrier: Option<u64>,
    is_release: bool,
) -> bool {
    is_release || (event_id > discarded && session_barrier.is_none_or(|barrier| event_id > barrier))
}

/// Stuck-edge telemetry state (see [`report_stuck_edge`]): the last
/// clamp/resync/barrier story already logged, plus when. Process-wide
/// and lock-free enough for the per-event path: a poisoned or contended
/// lock only skips one report, never input.
struct StuckEdgeLog {
    // Keyed by (reason, edge) only: a held push moves x/y every event,
    // and keying on the position turned the 10s rate limit into one
    // INFO line per event (observed ~140/s while pushing an unlinked
    // edge) - log I/O on the input path is exactly the lag to avoid.
    clamp: Option<(ClampReason, kvm_core::Edge)>,
    resync: Option<(u32, u32, u32)>,
    at: Option<std::time::Instant>,
}

fn stuck_edge_log() -> &'static std::sync::Mutex<StuckEdgeLog> {
    static LOG: std::sync::OnceLock<std::sync::Mutex<StuckEdgeLog>> = std::sync::OnceLock::new();
    LOG.get_or_init(|| {
        std::sync::Mutex::new(StuckEdgeLog {
            clamp: None,
            resync: None,
            at: None,
        })
    })
}

/// Barrier-drop counter for the stuck-edge line below (events that
/// arrive but die before routing — silent by construction).
static DROPPED_BARRIER_COUNT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

/// Count one event dropped at the teardown barrier (see
/// [`event_passes_barrier`]). Returns the process-wide total.
fn note_barrier_drop() -> u64 {
    DROPPED_BARRIER_COUNT.fetch_add(1, std::sync::atomic::Ordering::Relaxed) + 1
}

/// Name a locally-clamped push in the journal (see [`ClampReason`]):
/// which silent gate held it, where, and how hard the user pushes.
/// Rate-limited (new story logs at once, a held push re-logs every
/// 10s): normal budget accumulation stays off this line unless a push
/// is truly stuck saving up — which is exactly the shape to see.
/// Also carries the latest truth-resync run restart (scale mismatch
/// eats near-edge pushes silently) and the barrier-drop count (routed
/// input starving before the router). Call after every locally-routed
/// motion; quiet when there is nothing new to say.
fn report_stuck_edge(router: &EdgeRouter) {
    let clamp = router.last_clamp().map(|stamp| {
        (
            stamp.reason,
            stamp.edge,
            stamp.cursor_x,
            stamp.cursor_y,
            stamp.overflow_px,
        )
    });
    let resync = router
        .last_resync_reset()
        .map(|reset| (reset.jump_px, reset.cursor_x, reset.cursor_y));
    let Ok(mut slot) = stuck_edge_log().lock() else {
        return;
    };
    let now = std::time::Instant::now();
    let clamp_key = clamp.map(|(reason, edge, _, _, _)| (reason, edge));
    let fresh_clamp = clamp_key.is_some_and(|key| Some(key) != slot.clamp);
    let fresh_resync = resync.is_some_and(|reset| Some(reset) != slot.resync);
    let due = slot
        .at
        .is_none_or(|at| now.duration_since(at) >= std::time::Duration::from_secs(10));
    let Some((reason, edge, x, y, overflow)) = clamp else {
        return;
    };
    if !(fresh_clamp || fresh_resync || (due && (clamp.is_some() || resync.is_some()))) {
        return;
    }
    slot.clamp = clamp_key;
    slot.resync = resync;
    slot.at = Some(now);
    let gate = match reason {
        ClampReason::Locked => "locked (ScrollLock holds all crossings)",
        ClampReason::NoTarget => "unlinked edge (no peer arranged there)",
        ClampReason::StartupGate => "fresh-entry gate (come inside once, then push out)",
        ClampReason::PostReturn => "post-return refractory (pull inside, then push out)",
        ClampReason::PushBudget => "push budget still saving up",
    };
    tracing::info!(
        ?edge,
        x,
        y,
        overflow_px = overflow,
        startup_gate = router.startup_gate_held(),
        resync_jump_px = resync.map(|reset| reset.0),
        barrier_dropped = DROPPED_BARRIER_COUNT.load(std::sync::atomic::Ordering::Relaxed),
        "stuck edge: push held locally ({gate})"
    );
}

/// Process-wide barrier-drop count read by the stuck-edge line above.
static DROPPED_BARRIER_LOG_AT: std::sync::OnceLock<std::sync::Mutex<Option<std::time::Instant>>> =
    std::sync::OnceLock::new();

/// Divert/echo fast path: the counters are process-wide and cumulative,
/// so the OLD rule ("more than N since the drive started") is a
/// one-shot trap — a short tail of the previous episode's injected
/// events lands after the new baseline and trips it instantly, yanking
/// a fresh crossing home ~200ms after it opened (observed on the Mint
/// driver with a peer's parked episode still draining). Rate instead:
/// fire only on a burst that keeps arriving *while this drive is open*.
/// Pure for tests.
fn divert_burst_fires(delta: u64, open_for: Duration) -> bool {
    open_for >= DIVERT_SETTLE && delta >= INBOUND_YIELD_MIN_GROWTH
}

/// Settling window after a drive opens during which divert growth is
/// ignored: the peer's in-flight tail from the episode we just left (or
/// a hand-off storm while the injector devices appear) lands inside it
/// and is absorbed, never mistaken for "the peer is driving us back".
const DIVERT_SETTLE: Duration = Duration::from_millis(600);

/// Native-presence reclaim (BothWays fairness): while a peer drives THIS
/// machine, the human physically here must be able to take the cursor
/// back — absolute placement otherwise snaps every native move back to
/// the peer's tracked point and the native machine reads as ignored.
/// The signal that the peer is actively driving is growth of the
/// inbound-echo counter (peer-injected arrivals observed by our hooks);
/// the trigger is sustained native motion (or any native key/button
/// press) while that growth is present. Firing ends only the peer's
/// inbound session (soft drop — link and trust survive, the peer may
/// re-drive on its next push once the native hand rests).
///
/// State machine per native event:
/// - echo unchanged since the last reset: peer quiet — forget any
///   partial accumulation and re-baseline;
/// - echo grew: accumulate this event's motion; fire on a press or on
///   >=96px accumulated with growth >=3, then re-baseline + cooldown so
///   one reclaim cannot spam the control pipe and a settling tail of
///   the ended drive cannot re-fire instantly.
#[derive(Debug, Default)]
struct NativeReclaim {
    seen_echo: u64,
    accum_px: i64,
    last_fire: Option<std::time::Instant>,
}

const NATIVE_RECLAIM_MIN_ECHO_GROWTH: u64 = 3;
const NATIVE_RECLAIM_MOTION_PX: i64 = 96;
const NATIVE_RECLAIM_COOLDOWN: Duration = Duration::from_secs(5);

impl NativeReclaim {
    fn on_native_event(
        &mut self,
        event: &InputEvent,
        echo_now: u64,
        now: std::time::Instant,
    ) -> bool {
        if echo_now <= self.seen_echo {
            self.accum_px = 0;
            self.seen_echo = echo_now;
            return false;
        }
        let growth = echo_now - self.seen_echo;
        let press = matches!(
            event,
            InputEvent::Key(k) if k.pressed
        ) || matches!(event, InputEvent::MouseButton { pressed: true, .. });
        if let InputEvent::MouseMove { dx, dy } = event {
            self.accum_px = self
                .accum_px
                .saturating_add(i64::from(dx.abs()))
                .saturating_add(i64::from(dy.abs()));
        }
        let cooled = self
            .last_fire
            .is_none_or(|at| now.duration_since(at) >= NATIVE_RECLAIM_COOLDOWN);
        if growth >= NATIVE_RECLAIM_MIN_ECHO_GROWTH
            && cooled
            && (press || self.accum_px >= NATIVE_RECLAIM_MOTION_PX)
        {
            self.seen_echo = echo_now;
            self.accum_px = 0;
            self.last_fire = Some(now);
            return true;
        }
        false
    }

    /// Forget any partial accumulation and re-baseline to `echo_now`
    /// (peer went idle/idle-parked: stale growth must never fire later).
    fn reset(&mut self, echo_now: u64) {
        self.seen_echo = echo_now;
        self.accum_px = 0;
    }
}

/// Whether a peer's "I took the cursor" claim is evidence of a takeover
/// happening NOW (see snapshot_inbound_inputs, PEER_DRIVE_FRESH_MS).
///
/// The `driving` flag is sticky for the whole session, so on its own it
/// only says "the peer took the cursor at some point since we linked".
/// Requiring the freshness stamp to agree is what keeps a settled,
/// quiet remote session from reading as an active counter-drive — the
/// cause of the "control is yanked home ~5s into every crossing" flap.
///
/// A missing stamp means an older daemon that does not report input
/// age. We then refuse to pre-empt on the flag at all and let the
/// (unambiguous) input-growth probe decide, rather than guessing.
/// Pure for tests.
fn peer_drive_is_active(driving: bool, last_input_age_ms: Option<u64>) -> bool {
    driving && last_input_age_ms.is_some_and(|age| age <= PEER_DRIVE_FRESH_MS)
}

async fn handle_topology_event(
    mut captured: CapturedEvent,
    context: TopologyEventContext<'_>,
) -> Result<()> {
    // Drive-task heartbeat for the suppression watchdog (see
    // TASK_HEARTBEAT_MS): every routed capture event proves this task is
    // alive and draining.
    stamp_task_heartbeat();
    drive_step(1);
    let TopologyEventContext {
        router,
        identity,
        peers,
        capture_control,
        active,
        parked,
        link,
        last_transfer,
        last_failed_episode,
        node_name,
        sequence,
        request_lock_screen,
        mode,
        local_geometry,
        clipboard_enabled,
        initial_clipboard,
        clipboard_revision,
        clipboard_max_bytes,
        dir,
        discarded_event_barrier,
        local_wheel_dropped,
        last_resync,
        last_dims_check,
        suppression_requested,
        last_peer_progress,
        unacked_pings,
        divert_baseline,
        native_reclaim,
        inbound_baselines_fresh,
        last_yield,
        last_outbound_input,
        want_udp_motion,
        send_strikes,
        send_stall_since,
        hotkey_switch_enabled,
        reverse_scroll,
    } = context;

    // Ctrl+Shift+number instant switching (user request): the chord is
    // consumed here, in the daemon's capture path, so it works while
    // this machine is driving another computer (the peer OS never sees
    // it) and while it is local. Number 1 returns here; 2..N drives the
    // Nth *placed* trusted computer in Devices order. It is a
    // controller-side action: a machine that may not drive (ClientOnly)
    // opens nothing, exactly like an edge crossing; in bidirectional
    // mode every computer can do it from its own keyboard. Explicit
    // switching is the alternative to edge-dragging the cursor, so it
    // opens the same drive episode the router would have opened.
    if hotkey_switch_enabled && !router.is_locked() {
        // Snapshot only for Key events: hotkey_switch_number early-returns
        // None for everything else, but the snapshot() call itself (mutex
        // + Vec alloc) ran on EVERY motion packet before that check.
        let hotkey_hit = matches!(captured.event, InputEvent::Key(_))
            .then(|| hotkey_switch_number(&captured.event, &capture_control.snapshot().state));
        if let Some(Some(number)) = hotkey_hit {
            let local = router.local_screen();
            let target = if number == 1 {
                local
            } else {
                let mut seen = 1usize;
                let mut found = None;
                for peer in &peers.peers {
                    let placed = router
                        .layout()
                        .screens
                        .iter()
                        .find(|screen| {
                            screen.peer_fingerprint.as_deref()
                                == Some(peer.fingerprint_hex.as_str())
                        })
                        .map(|screen| screen.id);
                    if let Some(id) = placed {
                        seen += 1;
                        if seen == number {
                            found = Some(id);
                            break;
                        }
                    }
                }
                match found {
                    Some(id) => id,
                    None => {
                        tracing::warn!(number, "hotkey switch: no placed computer has that number");
                        return Ok(());
                    }
                }
            };
            if target == local {
                // 1 = This computer: park the drive and come home now.
                if let Some(session) = active.take() {
                    let from = session.target;
                    release_suppression(capture_control, Some(&mut *suppression_requested));
                    tokio::spawn(session.finish());
                    *discarded_event_barrier =
                        (*discarded_event_barrier).max(capture_control.snapshot().last_event_id);
                    let _ = router.restore_local(from);
                    resync_home_to_truth(router, capture_control);
                    let (x, y) = router.cursor_position();
                    let _ = capture_control.warp_cursor(x, y);
                    *last_transfer = Some(std::time::Instant::now());
                    eprintln!("THEKVM_STATUS local");
                    tracing::info!("hotkey switch: control returned to this computer");
                } else if let Some(stale) = parked.take() {
                    tokio::spawn(stale.finish());
                }
                return Ok(());
            }
            if active
                .as_ref()
                .is_some_and(|session| session.target == target)
            {
                return Ok(());
            }
            // A direct switch replaces the current drive. Finish it (one
            // parked slot is not enough to hold several old peers); the
            // next crossing re-dials in the normal way.
            if let Some(session) = active.take() {
                let from = session.target;
                release_suppression(capture_control, Some(&mut *suppression_requested));
                tokio::spawn(session.finish());
                *discarded_event_barrier =
                    (*discarded_event_barrier).max(capture_control.snapshot().last_event_id);
                let _ = router.restore_local(from);
                resync_home_to_truth(router, capture_control);
            }
            if let Some(stale) = parked.take() {
                tokio::spawn(stale.finish());
            }
            if let Some(from) = router.active_remote() {
                let _ = router.restore_local(from);
            }
            let (cx, cy) = router
                .screen(target)
                .map(|screen| (screen.width / 2, screen.height / 2))
                .unwrap_or((0, 0));
            if !router
                .handoff_to(target, cx, cy)
                .map_err(anyhow::Error::msg)?
            {
                eprintln!("THEKVM_STATUS local");
                return Ok(());
            }
            let snapshot = capture_control.snapshot();
            let opened = tokio::time::timeout(
                COLD_OPEN_TIMEOUT,
                open_topology_session(TopologyOpen {
                    router,
                    identity,
                    peers,
                    node_name,
                    target,
                    target_x: cx,
                    target_y: cy,
                    state: snapshot.state,
                    event_barrier: captured.event_id,
                    first_event: None,
                    request_lock_screen,
                    mode,
                    local_geometry,
                    clipboard_enabled,
                    initial_clipboard: initial_clipboard.clone(),
                    clipboard_revision,
                    clipboard_max_bytes,
                    sequence,
                    dir,
                    link_id: link.and_then(|link| link.link_id),
                    want_udp_motion,
                }),
            )
            .await;
            match opened {
                Ok(Ok(session)) => {
                    capture_control.set_exclusive(true)?;
                    *suppression_requested = true;
                    *last_peer_progress = None;
                    *unacked_pings = 0;
                    *last_transfer = Some(std::time::Instant::now());
                    *last_outbound_input = Some(std::time::Instant::now());
                    *send_strikes = 0;
                    *send_stall_since = None;
                    let target_geometry_fp = router
                        .screen(target)
                        .and_then(|s| s.peer_fingerprint.clone());
                    adopt_peer_geometry(
                        router,
                        target_geometry_fp.as_deref(),
                        session.peer_geometry,
                    );
                    router.set_overshoot_entry(session.peer_overshoot_entry);
                    *active = Some(session);
                    *divert_baseline = kvm_platform::capture::inbound_while_driving_count();
                    *inbound_baselines_fresh = false;
                    let name = router
                        .screen(target)
                        .map(|screen| screen.name.clone())
                        .unwrap_or_else(|| format!("screen {}", target.0));
                    tracing::info!(?target, number, "hotkey switch activated");
                    eprintln!("THEKVM_STATUS driving {name}");
                }
                Ok(Err(error)) => {
                    if is_link_ended_rejection(&error) {
                        eprintln!(
                            "THEKVM_STATUS {}",
                            ban_ended_status(link.and_then(|link| link.link_id))
                        );
                        return Err(error);
                    }
                    *last_failed_episode = Some(std::time::Instant::now());
                    release_suppression(capture_control, Some(&mut *suppression_requested));
                    let _ = router.restore_local(target);
                    resync_home_to_truth(router, capture_control);
                    let (x, y) = router.cursor_position();
                    let _ = capture_control.warp_cursor(x, y);
                    tracing::warn!(%error, ?target, number, "hotkey switch failed; control remains local");
                }
                Err(_) => {
                    *last_failed_episode = Some(std::time::Instant::now());
                    release_suppression(capture_control, Some(&mut *suppression_requested));
                    let _ = router.restore_local(target);
                    resync_home_to_truth(router, capture_control);
                    let (x, y) = router.cursor_position();
                    let _ = capture_control.warp_cursor(x, y);
                    tracing::warn!(
                        ?target,
                        number,
                        "hotkey switch timed out; control remains local"
                    );
                }
            }
            return Ok(());
        }
    }

    // OS-pointer truth resync (Deskflow jump-zone half of the phantom fix):
    // Raw deltas keep flowing after the OS pointer has stopped at the edge,
    // so the integrated virtual cursor runs AHEAD of the visible one and a
    // later push looks like it started "near" the edge. Re-pin to truth at
    // 20Hz while local; the router ignores it while driving remotely, and
    // Wayland (no query) simply skips — the push threshold still guards.
    if matches!(captured.event, InputEvent::MouseMove { .. })
        && router.current_screen() == router.local_screen()
        && router.active_remote().is_none()
    {
        // Near a crossing edge truth goes stale fastest (the virtual
        // cursor runs ahead while the OS pointer sits pinned at the
        // border), so re-pin more often there — but NEVER every event:
        // a fresh X connect + query per motion event at 500-1000Hz
        // stalls the routing task and reads as local-mouse lag near
        // edges. 20ms near / 50ms far keeps edge truth fresh without
        // the storm.
        let near = router.near_crossing_edge(64);
        // Near-edge truth freshness decides fast-flick crossing fractions.
        // Windows GetCursorPos is a local syscall (no IPC), so re-pin on
        // EVERY near-edge motion event there — the 20ms cache let a fast
        // flick's virtual cursor run ahead of the visible one and pick a
        // stale entry fraction. X11 keeps 20ms (a round-trip per event
        // at 500-1000Hz stalls the routing task).
        let throttle_ms = if near {
            if cfg!(target_os = "windows") {
                0
            } else {
                20
            }
        } else {
            50
        };
        let due = last_resync
            .map(|when| when.elapsed() >= Duration::from_millis(throttle_ms))
            .unwrap_or(true);
        if due {
            *last_resync = Some(Instant::now());
            match kvm_platform::capture::current_cursor_position() {
                // Guarded adoption: park residue at the Windows drive
                // centre must never overwrite a just-landed edge (the
                // "re-entry starts in the middle" amplifier). Genuine
                // local truth — including roaming through the centre —
                // still adopts (see adopt_local_truth).
                Ok(Some((x, y))) => {
                    adopt_local_truth(router, x, y);
                    // Post-pin delta clamp (fling-tail phantom fix): the
                    // virtual cursor now sits exactly on OS truth, so
                    // this event's delta may only move it a bounded step
                    // from truth. A synthetic park-relative mega-delta
                    // (queued hook event sampled against the park before
                    // release, recorded after the homecoming barrier)
                    // otherwise routes a ~1000px phantom jump from the
                    // landing and instant-re-crosses — the fast-fling
                    // "re-enters wrong / bounces" evidence (crossing
                    // records 2026-12-12). Genuine per-event hand deltas
                    // (incl. 3-fold bursts) stay far under the cap; any
                    // excess re-pins on the next due resync anyway.
                    if let InputEvent::MouseMove { dx, dy } = &mut captured.event {
                        *dx = (*dx).clamp(-96, 96);
                        *dy = (*dy).clamp(-96, 96);
                    }
                    let _ = (x, y);
                }
                Ok(None) => {}
                Err(error) => {
                    tracing::debug!(%error, "truth resync unavailable");
                }
            }
        }
        // Display truth can change mid-drive (resolution/scale switch):
        // the router pins dims once per child, so a stale fallback keeps
        // firing crossings the user sees far from any visible edge.
        // Re-adopt on change at a slow cadence — adopt clamps cursors and
        // restarts push runs by construction, so it can never teleport.
        let dims_due = last_dims_check
            .map(|when| when.elapsed() >= Duration::from_secs(5))
            .unwrap_or(true);
        if dims_due {
            *last_dims_check = Some(Instant::now());
            match kvm_platform::capture::screen_size() {
                Ok(Some((width, height))) => {
                    let current = router
                        .layout()
                        .screen(router.local_screen())
                        .map(|screen| (screen.width, screen.height));
                    if current.is_some_and(|dims| dims != (width, height))
                        && router.adopt_local_screen_size(width, height).is_some()
                    {
                        tracing::info!(
                            width,
                            height,
                            "topology local geometry re-adopted mid-drive"
                        );
                    }
                }
                Ok(None) => {}
                Err(error) => {
                    tracing::debug!(%error, "dims re-check unavailable");
                }
            }
        }
    }
    // ScrollLock toggles the Deskflow-style screen lock (consumed, never
    // forwarded): locking returns home first so it always means "held
    // locally", never "stranded remotely".
    if is_scroll_lock_press(&captured.event) {
        if router.is_locked() {
            router.set_locked(false);
            tracing::info!("edge control unlocked");
            eprintln!("THEKVM_STATUS local");
        } else {
            if let Some(session) = active.take() {
                let target = session.target;
                // Suppression first (see yield_drive_to_inbound), stream
                // teardown after: same freeze shape as every other path.
                release_suppression(capture_control, Some(&mut *suppression_requested));
                tokio::spawn(session.finish());
                *discarded_event_barrier =
                    (*discarded_event_barrier).max(capture_control.snapshot().last_event_id);
                let _ = router.restore_local(target);
                resync_home_to_truth(router, capture_control);
                let (x, y) = router.cursor_position();
                let _ = capture_control.warp_cursor(x, y);
            }
            // A lock is total: the parked stream goes too, so nothing
            // resumes under the lock.
            if let Some(stale) = parked.take() {
                tokio::spawn(stale.finish());
            }
            router.set_locked(true);
            tracing::info!("edge control locked to this computer");
            eprintln!("THEKVM_STATUS locked");
        }
        return Ok(());
    }
    // Auto-yield to a concurrent inbound drive (see divert_baseline):
    // while WE drive the peer, peer-injected arrivals counted against
    // our held suppression mean the peer is driving US back into our
    // own grab — every one of their motions/clicks diverts into the
    // invisible grab window. Park ours and release the grab so their
    // input lands; our parked stream resumes on the next push.
    // Baseline-gated, so stale counts from an older drive never fire.
    // Desensitized (see divert_burst_fires): a single stray diverted event
    // (echo, resting noise, the tail of the episode we just left) must
    // never yank control home mid-display — a peer truly driving back
    // produces a run of them within one probe tick.
    if active.is_some() {
        let diverted = kvm_platform::capture::inbound_while_driving_count();
        // Cumulative-since-drive-start here (the per-event path cannot
        // measure a rate: it runs per event), so only the settle gate
        // separates a real peer takeover from the in-flight tail of the
        // episode we just left. The per-tick probes below carry the
        // rate-based rule.
        let open_for = last_transfer
            .map(|when| std::time::Instant::now().saturating_duration_since(when))
            .unwrap_or_default();
        if diverted > (*divert_baseline).saturating_add(INBOUND_YIELD_MIN_GROWTH - 1)
            && open_for >= DIVERT_SETTLE
        {
            yield_drive_to_inbound(
                router,
                active,
                parked,
                capture_control,
                discarded_event_barrier,
                last_transfer,
                last_yield,
                suppression_requested,
                diverted,
            )
            .await;
            return Ok(());
        }
    }
    // Native-presence reclaim (see NativeReclaim): while nobody is driven
    // outbound, fresh peer echo growth plus sustained native input (or
    // any native press) means the peer is driving THIS machine and the
    // human here wants it back. End only the peer's inbound session
    // (soft drop): the link survives and the peer may re-drive on its
    // next push once this hand rests. Fire-and-forget so a slow control
    // round trip never stalls routing.
    if active.is_none()
        && router.active_remote().is_none()
        && router.current_screen() == router.local_screen()
    {
        let echo_now = kvm_platform::capture::inbound_while_driving_count();
        if native_reclaim.on_native_event(&captured.event, echo_now, std::time::Instant::now()) {
            if let Some(link) = link {
                tracing::info!(
                    peer = %link.fingerprint,
                    "native input reclaim: ending peer inbound drive (link kept)"
                );
                request_drop_inbound_session(link.fingerprint.clone());
            }
        }
    }
    let cursor_before = router.cursor_position();
    let _arm = ArmTimer::new("route", Duration::from_millis(100));
    let routed = router.route(captured.event);
    drive_step(2);
    if let RoutedEvent::Forward {
        event: InputEvent::MouseMove { dx, dy },
        ..
    } = &routed
    {
        motion_trace(*dx, *dy, cursor_before, router.cursor_position());
    }
    match routed {
        RoutedEvent::Local(event) => {
            // Scroll that arrives with nobody driven stays local (scroll
            // alone never opens a crossing): count it so the journal
            // distinguishes "hook is dead" from "scrolled while local".
            if matches!(event, InputEvent::Wheel(_) | InputEvent::SmoothWheel { .. }) {
                *local_wheel_dropped += 1;
            }
            // Stuck-edge telemetry (see report_stuck_edge): a push dying
            // in a silent gate names itself here instead of reading as a
            // dead mouse. Motion only — keys/buttons route Local by
            // design, and wheels have their own counter above.
            if matches!(event, InputEvent::MouseMove { .. }) {
                report_stuck_edge(router);
                // Wayland compositors expose no client pointer query and
                // apply their own acceleration curve, so an unanchored
                // virtual cursor drifts from the visible one — and a
                // drifted virtual cursor can never open an edge crossing
                // (the user pushes at the visible edge while the router
                // still believes it is mid-screen). Lock the visible
                // cursor to the router's coordinate via the kernel-level
                // uinput absolute pointer on every local move, so visible
                // and router stay 1:1 and every edge fires exactly where
                // the cursor visibly touches it. This must stay
                // continuous, not edge-gated: any unlocked mid-screen
                // roam re-opens the drift (acceleration compounds per
                // event with no truth to re-pin to), and the next push
                // dies in the dead zone between the visible edge and the
                // lagging virtual cursor. Slow motion — where feel is
                // judged — is nearly unaffected (acceleration is ~1:1
                // there, so each warp is a no-op); only fast flicks run
                // linear, which is the price of exact crossings on a
                // truth-less platform.
                #[cfg(target_os = "linux")]
                if kvm_platform::capture::is_wayland_session() {
                    let (cx, cy) = router.cursor_position();
                    if let Some(screen) = router.layout().screen(router.local_screen()) {
                        let _ = kvm_platform::inject::sync_cursor_uinput(
                            cx,
                            cy,
                            screen.width,
                            screen.height,
                        );
                    }
                }
            }
            // Portal release policy: a compositor portal may have
            // activated a barrier while this step routes Local. Release
            // ONLY when the edge truly has nowhere to go (NoTarget) or
            // crossings are locked — releasing on every Local step (the
            // old behavior) also fired on PushBudget accumulation, so
            // the capture deactivated and repositioned the cursor 1px
            // inside the barrier after the first excess pixel, and the
            // push budget could never accumulate across events. During
            // PushBudget/StartupGate/PostReturn the portal stays active
            // and excess keeps arriving until the budget opens the
            // crossing (or the user retreats).
            if matches!(
                router.last_clamp().map(|stamp| stamp.reason),
                Some(ClampReason::NoTarget | ClampReason::Locked)
            ) {
                capture_control.release_capture()?;
            }
        }
        RoutedEvent::Forward { target, event } => {
            let Some(session) = active.as_mut() else {
                let _ = router.restore_local(target);
                resync_home_to_truth(router, capture_control);
                let (x, y) = router.cursor_position();
                let _ = capture_control.warp_cursor(x, y);
                return Ok(());
            };
            if session.target != target {
                bail!("topology router/session target mismatch");
            }
            // Outbound-activity stamp for the idle-dual arbitration (see
            // probe_inbound_yield): any event routed to the peer proves
            // this drive is live, not stalled.
            *last_outbound_input = Some(std::time::Instant::now());
            // Pinch gestures expand-or-pass HERE, per this session's peer
            // capability (see `pinch_for_send`): capable peers get raw
            // gestures with no synthetic modifier anywhere; older peers
            // get Ctrl+wheel ordered with everything else on this one
            // reliable stream. Each expanded event then flows through the
            // normal census/downgrade/send below. (The synthetic Ctrl is
            // deliberately NOT recorded in capture state — like all
            // transient gesture state it lives and dies with the session;
            // a mid-gesture StateSync may release it early, degrading the
            // gesture tail to plain scroll instead of sticking anything.)
            // State snapshot only where it is consulted: pinch expansion
            // (Ctrl) and wheel lane order (any held key). Plain motion —
            // the overwhelming majority of Forward events — took a mutex
            // lock + Vec allocation per packet for values it never reads.
            let needs_state = matches!(
                event,
                InputEvent::Wheel(_) | InputEvent::SmoothWheel { .. } | InputEvent::Pinch { .. }
            );
            let (physical_ctrl, keys_held) = if needs_state {
                let snapshot = capture_control.snapshot();
                (
                    snapshot.state.pressed_keys.contains(&HID_LEFT_CTRL),
                    !snapshot.state.pressed_keys.is_empty(),
                )
            } else {
                (false, false)
            };
            // Any held key (Ctrl for zoom, Shift for horizontal, ...) pins
            // wheel to the episode stream with it: only one stream keeps
            // key/wheel order, and order is what makes Ctrl+wheel zoom
            // instead of plain scroll. Key-free wheel may ride the lane.
            let peer_pinch = session.peer_pinch;
            let event = apply_reverse_scroll(event, reverse_scroll);
            let send_list =
                pinch_for_send(event, peer_pinch, physical_ctrl, &mut session.pinch_held);
            for event in send_list {
                // Sub-detent touchpad motion with nothing whole to report yet
                // stays silent (the remainder is kept): an older peer must never
                // see raw 120ths, and sending zeroes would only waste the wire.
                // Census: proves per session what the hook captured vs what the
                // peer accepted, so a silent scroll drop is diagnosable from the
                // journal instead of a mystery (captured counts arrivals here,
                // forwarded counts wire sends).
                match event {
                    InputEvent::Wheel(_) => session.wheel_captured += 1,
                    InputEvent::SmoothWheel { x, y } => {
                        session.smooth_captured += 1;
                        session.wheel_sum_x += i64::from(x);
                        session.wheel_sum_y += i64::from(y);
                    }
                    InputEvent::MouseMove { dx, dy } => {
                        session.motion_captured += 1;
                        if session.motion_first.is_none() {
                            session.motion_first = Some((dx, dy));
                        }
                        if dx == 0 && dy == 0 {
                            session.motion_zero_deltas += 1;
                        }
                        session.motion_sum_dx += i64::from(dx);
                        session.motion_sum_dy += i64::from(dy);
                    }
                    _ => {}
                }
                let Some(mut outgoing) =
                    outgoing_wheel_event(event, session.peer_smooth, &mut session.wheel_debt)
                else {
                    continue;
                };
                // Banked stall travel rides along with the next wheel
                // send (merged, in 120ths; detents re-quantized with
                // the remainder staying banked).
                if session.wheel_stall_debt != (0, 0) {
                    let (dx120, dy120) = session.wheel_stall_debt;
                    outgoing = match outgoing {
                        InputEvent::SmoothWheel { x, y } => InputEvent::SmoothWheel {
                            x: x.saturating_add(dx120),
                            y: y.saturating_add(dy120),
                        },
                        InputEvent::Wheel(delta) => {
                            let tx = i32::from(delta.x) * 120 + dx120;
                            let ty = i32::from(delta.y) * 120 + dy120;
                            session.wheel_stall_debt = (tx % 120, ty % 120);
                            InputEvent::Wheel(kvm_core::WheelDelta {
                                x: (tx / 120).clamp(i16::MIN as i32, i16::MAX as i32) as i16,
                                y: (ty / 120).clamp(i16::MIN as i32, i16::MAX as i32) as i16,
                            })
                        }
                        other => other,
                    };
                    // SmoothWheel carries the banked 120ths in full;
                    // the detent arm above already kept only its
                    // sub-detent remainder banked. Motion events leave
                    // the bank untouched for the next wheel send.
                    if matches!(outgoing, InputEvent::SmoothWheel { .. }) {
                        session.wheel_stall_debt = (0, 0);
                    }
                }
                if matches!(
                    outgoing,
                    InputEvent::Wheel(_) | InputEvent::SmoothWheel { .. }
                ) {
                    session.wheel_forwarded += 1;
                }
                let outgoing_is_motion = matches!(outgoing, InputEvent::MouseMove { .. });
                let outgoing_is_datagram = matches!(
                    outgoing,
                    InputEvent::MouseMove { .. }
                        | InputEvent::Wheel(_)
                        | InputEvent::SmoothWheel { .. }
                );
                *sequence = sequence.wrapping_add(1);
                // Pointer motion rides the UDP fast path when negotiated
                // (encrypted datagrams on their own socket — no stream,
                // no head-of-line blocking, no 3s write stall), else the
                // motion lane when negotiated (own QUIC stream, own loss
                // domain), else the episode stream. The shared sequence
                // spans all paths so the receiver's dedup works unchanged.
                // UDP is fire-and-forget per packet: a dropped delta is
                // superseded by the next one instead of ending the episode.
                if session.udp_motion {
                    drive_step(3);
                    if let InputEvent::MouseMove { dx, dy } = outgoing {
                        if send_motion_udp(session.udp_sender.as_ref(), *sequence, dx, dy) {
                            session.udp_packets_sent += 1;
                            if outgoing_is_motion {
                                session.motion_forwarded += 1;
                            }
                            // A delivered delta proves the path alive: clear
                            // any stream-stall strikes so UDP success can
                            // never trip the breaker below (the mid-display
                            // exit shape on lossy links).
                            *send_strikes = 0;
                            *send_stall_since = None;
                            continue;
                        }
                        // Fast path missed (no sender, buffer full):
                        // fall through to the stream below.
                    }
                }
                // Tiered sends (freeze-proofing, both OSes): motion is
                // loss-tolerant — 120ms bound, then the delta DROPS
                // (superseded by the next; UDP carries it anyway). Awaiting
                // a dead stream per event is what wedged the drive task
                // with suppression held and froze the local desktop for
                // seconds per network blip. Wheel is loss-tolerant the
                // same way (the next delta supersedes a dropped scroll),
                // so it rides the motion lane when one is open and no key
                // or pinch gesture needs order with it (see
                // `wheel_use_lane`), else best-effort on the episode
                // stream — never the reliable write, so a stalled stream
                // drops a scroll instead of head-of-line-blocking the
                // clicks/keys behind it. Key/button PRESSES stay reliable
                // (500ms bound): they cannot drop silently. RELEASES get
                // the generous path (see send_release) plus a state-sync
                // reconcile on stall: a lost release is a stuck key.
                let outgoing_is_wheel = matches!(
                    outgoing,
                    InputEvent::Wheel(_) | InputEvent::SmoothWheel { .. }
                );
                let lane = match outgoing {
                    InputEvent::MouseMove { .. } => session.motion_send.as_mut(),
                    InputEvent::Wheel(_) | InputEvent::SmoothWheel { .. }
                        if wheel_use_lane(
                            session.motion_send.is_some(),
                            keys_held,
                            session.pinch_held,
                        ) =>
                    {
                        session.motion_send.as_mut()
                    }
                    _ => None,
                };
                drive_step(4);
                let send_outcome: Result<bool> = if outgoing.is_release() {
                    // Releases are never dropped silently: a lost release
                    // strands the hold on the receiver, where OS
                    // auto-repeat turns it into a runaway (one tap types
                    // forever). Generous bound plus a state-sync reconcile
                    // on stall (see below) — the hold always terminates.
                    send_release(&mut session.send, *sequence, outgoing).await
                } else if outgoing_is_motion || outgoing_is_wheel {
                    // Motion and key-free wheel share the best-effort
                    // path (lane when open, else the episode stream):
                    // both are superseded by the next delta on stall.
                    let stream = match lane {
                        Some(motion) => motion,
                        None => &mut session.send,
                    };
                    send_motion_best_effort(stream, *sequence, outgoing).await
                } else {
                    send_input(&session.connection, &mut session.send, *sequence, outgoing).await
                };
                let teardown: Option<anyhow::Error> = match send_outcome {
                    Ok(true) => {
                        *send_strikes = 0;
                        *send_stall_since = None;
                        if outgoing_is_motion {
                            session.motion_forwarded += 1;
                        }
                        if outgoing_is_datagram {
                            session.datagrams_sent += 1;
                        }
                        None
                    }
                    Ok(false) => {
                        // Best-effort stall: drop this delta, count the
                        // strike, keep driving — the heartbeat keeps
                        // stamping and the desktop stays alive. The breaker
                        // needs sustained silence (count AND seconds with
                        // nothing getting through): a loss burst drops and
                        // recovers, only a dead network ends the episode.
                        // Stalled RELEASES are reconciled, never dropped
                        // (see send_release): push a full state sync so a
                        // hold the wire ate still terminates remotely —
                        // best-effort, then the same breaker accounting.
                        if outgoing.is_release() {
                            // Fresh fetch on the stall path only (the
                            // per-event snapshot above is now gated to
                            // wheel/pinch events).
                            let state = capture_control.snapshot().state;
                            if send_state_sync(&mut session.send, state).await.is_err() {
                                tracing::warn!("release reconcile sync failed; drive continues");
                            } else {
                                tracing::warn!(
                                    strikes = *send_strikes + 1,
                                    "key/button release stalled on the episode stream; reconciled with state sync, drive continues"
                                );
                            }
                            session.input_dropped_stall += 1;
                        } else if outgoing_is_motion {
                            session.motion_dropped_stall += 1;
                        } else if outgoing_is_wheel {
                            session.wheel_dropped_stall += 1;
                            // Bank the travel (120ths per axis) instead of
                            // losing the distance: the next wheel send
                            // carries it merged (see the merge above).
                            let (bx, by) = match outgoing {
                                InputEvent::SmoothWheel { x, y } => (x, y),
                                InputEvent::Wheel(delta) => {
                                    (i32::from(delta.x) * 120, i32::from(delta.y) * 120)
                                }
                                _ => (0, 0),
                            };
                            session.wheel_stall_debt.0 =
                                session.wheel_stall_debt.0.saturating_add(bx);
                            session.wheel_stall_debt.1 =
                                session.wheel_stall_debt.1.saturating_add(by);
                        } else {
                            session.input_dropped_stall += 1;
                            tracing::warn!(
                                strikes = *send_strikes + 1,
                                "key/button stalled on the episode stream; dropped, drive continues"
                            );
                        }
                        *send_strikes += 1;
                        let since = send_stall_since.get_or_insert(std::time::Instant::now());
                        let stalled_ms =
                            since.elapsed().as_millis().min(u128::from(u64::MAX)) as u64;
                        if stall_breaker_tripped(*send_strikes, stalled_ms) {
                            Some(anyhow::anyhow!(
                                "motion stall breaker tripped after {} consecutive stalled sends over {}ms",
                                *send_strikes,
                                stalled_ms
                            ))
                        } else {
                            continue;
                        }
                    }
                    Err(error) => Some(error),
                };
                if let Some(error) = teardown {
                    // A dead episode ends the EPISODE, never the child: the
                    // link (and the next crossing) survives a wobbly network.
                    // This used to `return Err`, killing the whole child — one
                    // dropped datagram ended every future crossing until the
                    // UI noticed the exit and redialled. Suppression first
                    // (see yield_drive_to_inbound), teardown after.
                    tracing::warn!(%error, "topology episode send failed; control is local");
                    release_suppression(capture_control, Some(&mut *suppression_requested));
                    let session = active.take().expect("active session exists");
                    let target = session.target;
                    tokio::spawn(session.finish());
                    // The association itself is suspect: drop the park too, so
                    // the next push redials instead of resuming a dead stream.
                    if let Some(stale) = parked.take() {
                        tokio::spawn(stale.finish());
                    }
                    *discarded_event_barrier =
                        (*discarded_event_barrier).max(capture_control.snapshot().last_event_id);
                    let _ = router.restore_local(target);
                    resync_home_to_truth(router, capture_control);
                    let (x, y) = router.cursor_position();
                    let _ = capture_control.warp_cursor(x, y);
                    *last_failed_episode = Some(std::time::Instant::now());
                    eprintln!("THEKVM_STATUS local");
                    return Ok(());
                }
            }
        }
        RoutedEvent::ReturnHome {
            from,
            edge,
            entry_edge,
            armed,
        } => {
            drive_step(8);
            // Deskflow-style edge return: the virtual remote cursor came
            // back past the facing edge, so park the episode and land
            // edge-pinned on the mirrored home edge (Double inverse:
            // out the peer's left lands local-right, traveling
            // edge to edge — never the stale exit pixel, never
            // mid-screen) with proportional height. No network round
            // trip, no session death. The stream stays open
            // (parked): the next push resumes it with one Handoff frame
            // instead of a dial. The transfer stamp doubles as MWB
            // lastJump debounce against instant re-exit. Suppression
            // releases BEFORE the park/finish awaits (see
            // yield_drive_to_inbound): local input never waits on
            // network teardown.
            release_suppression(capture_control, Some(&mut *suppression_requested));
            // Warp BEFORE the ReleaseAll await (warp-while-hidden): the
            // shield hold keeps the cursor concealed at the park until
            // this warp lands it at the edge. Awaiting first showed the
            // arrow at screen centre for the await's duration — the
            // visible "cursor taken to the middle, then concealed" flash.
            *discarded_event_barrier =
                (*discarded_event_barrier).max(capture_control.snapshot().last_event_id);
            *last_transfer = Some(std::time::Instant::now());
            drive_step(9);
            let (x, y) = router.cursor_position();
            let _ = capture_control.warp_cursor(x, y);
            // A return parks the stream (and keeps pinging it), so any key
            // or button still held at the crossing would stay held on the
            // peer until the NEXT return replaces the park: the physical
            // release is routed locally and never reaches the peer. Send
            // ReleaseAll now (bounded), so a half-dead stream cannot gate
            // the homecoming (suppression is already released above).
            let mut release_poisoned = false;
            if let Some(session) = active.as_mut() {
                release_poisoned = write_frame_bounded(
                    &mut session.send,
                    &WireMessage::ReleaseAll,
                    Duration::from_millis(300),
                )
                .await
                .is_err();
            }
            if let Some(session) = active.take() {
                if release_poisoned {
                    // Partial frame: desynced stream — finish it instead
                    // of parking it for reuse (see the idle-home arm).
                    tokio::spawn(session.finish());
                } else if let Some(stale) = parked.replace(session) {
                    tokio::spawn(stale.finish());
                }
            }
            // Pre-restore Schmitt state rides the variant (see layout):
            // `armed=false` here means the drive never settled
            // (escape-hatch or peer-placed return); `armed=true` means
            // the cursor settled inside and then pushed back out past
            // the brush guard — the specified return gesture.
            tracing::info!(
                ?from,
                ?edge,
                ?entry_edge,
                armed,
                x,
                y,
                "topology edge return; control is local"
            );
            eprintln!("THEKVM_STATUS local");
        }
        RoutedEvent::Handoff {
            from,
            target,
            target_x,
            target_y,
            event,
            edge,
            ..
        } => {
            drive_step(5);
            if active.is_some() {
                bail!("topology router attempted a second active handoff");
            }
            // Opening the drive is itself fresh user activity. Without this
            // stamp the new drive inherits the machine's stale idle clock:
            // the very first idle-home tick (1s) fires with an already-zero
            // fresh window and control is returned home milliseconds after
            // every crossing. Every re-push then bounces off the transfer
            // debounce and the push budget keeps resetting on the user's
            // edge-wiggles, which made one edge look dead for minutes at a
            // time once a drive was opened from an idle machine.
            *last_outbound_input = Some(std::time::Instant::now());
            // Push-attempt telemetry: the router fired for this edge push.
            // If crossings silently never start, this line (or its absence
            // beside live capture) names the dead layer: no line with
            // motion flowing means the push never reached the router
            // (wrong edge/capture), while guard lines below mean the
            // router refused it (unlinked/debounce/cooldown).
            let (virtual_x, virtual_y) = router.cursor_position();
            tracing::info!(
                ?target,
                ?edge,
                target_x,
                target_y,
                virtual_x,
                virtual_y,
                event = ?event,
                overshoot_entry = router.overshoot_entry_enabled(),
                "edge push reaches router; opening crossing"
            );
            // MWB connected-guard, spatial edition: a linked child drives
            // its verified linked peer AND any other PLACED neighbour that
            // is pinned in the peer book (the 2x2 case: up to the linked
            // peer, right to the other linked neighbour). TLS pinning at
            // dial time still verifies the fingerprint. Anything else is
            // a stranger — clamp back local.
            if let Some(link) = link {
                let target_fp = router
                    .screen(target)
                    .and_then(|screen| screen.peer_fingerprint.clone());
                let linked = target_fp
                    .as_deref()
                    .is_some_and(|fp| fp == link.fingerprint)
                    || target_fp.as_deref().is_some_and(|fp| {
                        load_merged_peer_book(dir)
                            .peers
                            .iter()
                            .any(|peer| peer.fingerprint_hex.eq_ignore_ascii_case(fp))
                    });
                if !linked {
                    // INFO, not debug: a refused push reads as a freeze
                    // ("drag back and nothing happens"), so every refusal
                    // names itself in the journal under one grep.
                    tracing::info!(
                        ?target,
                        "crossing_refused: edge faces an unlinked screen; staying local"
                    );
                    let _ = router.restore_local(target);
                    resync_home_to_truth(router, capture_control);
                    park_inside(router, edge);
                    return Ok(());
                }
            }
            // MWB lastJump debounce: let the last transfer settle first.
            if transfer_debounced(*last_transfer) {
                tracing::info!(
                    ?target,
                    ?edge,
                    "crossing_refused: edge push debounced after a transfer"
                );
                let _ = router.restore_local(target);
                resync_home_to_truth(router, capture_control);
                park_inside(router, edge);
                return Ok(());
            }
            // Yield cooldown (see last_yield): this child just yielded
            // to an inbound drive, and the local user may still be
            // holding against the edge — refuse an instant re-push so
            // the drive cannot ping-pong while both hold their edges.
            if yield_cooling_down(*last_yield) {
                tracing::info!(
                    ?target,
                    ?edge,
                    "crossing_refused: edge push in yield cooldown after yielding to inbound"
                );
                let _ = router.restore_local(target);
                resync_home_to_truth(router, capture_control);
                park_inside(router, edge);
                return Ok(());
            }
            // Truth-at-crossing gate (see handoff_truth_veto): the visible
            // pointer must actually sit at the edge. A fast in-flight flick
            // can satisfy the push budget while the cursor is mid-screen
            // (settled read, 24px); a sustained push must be within the
            // push budget of the edge and is retried by the still-moving
            // gesture, with no punitive park. Genuine pushes proceed
            // instantly; if the pointer truth is unavailable the gate
            // fails open, never a new can't-cross.
            let single_fling = handoff_is_single_fling(event);
            let veto = handoff_truth_veto(router, from, edge, single_fling).await;
            if let Some((truth_x, truth_y)) = veto {
                tracing::info!(?target, ?edge, truth_x, truth_y, single_fling, "crossing_refused: OS pointer truth is not at the edge; keep pushing deliberately to cross");
                let _ = router.restore_local(target);
                resync_home_to_truth(router, capture_control);
                router.resync_if_local(truth_x, truth_y);
                if single_fling {
                    // A phantom flick must not re-fire on its own tail:
                    // step the pointer inside so the next crossing is a
                    // fresh deliberate gesture.
                    park_inside(router, edge);
                }
                return Ok(());
            }
            let snapshot = capture_control.snapshot();
            let opened_at = std::time::Instant::now();
            // Parked-stream reuse: a crossing on the live drive stream
            // costs one Handoff frame (~0ms on LAN), never a dial. Falls
            // back to a fresh episode when the park is stale or gone.
            let mut resumed = false;
            let mut session = match take_parked_for(parked, target).await {
                Some(parked_session) => {
                    // BOUNDED (see PARKED_RESUME_TIMEOUT): a half-dead
                    // parked stream would otherwise hang these ordered
                    // writes forever, wedging the whole drive task with
                    // no heartbeat and no probe ticks. On timeout the
                    // park is dropped and the fresh open below (itself
                    // bounded) redials.
                    match tokio::time::timeout(
                        PARKED_RESUME_TIMEOUT,
                        resume_parked_session(
                            parked_session,
                            router,
                            target,
                            target_x,
                            target_y,
                            snapshot.state.clone(),
                            Some(event),
                            initial_clipboard.clone(),
                            &mut *clipboard_revision,
                            clipboard_max_bytes,
                            &mut *sequence,
                            captured.event_id,
                        ),
                    )
                    .await
                    {
                        Ok(Ok(resumed_session)) => {
                            resumed = true;
                            Some(resumed_session)
                        }
                        Ok(Err(error)) => {
                            tracing::debug!(%error, ?target, "parked drive stream went stale; opening a fresh episode");
                            None
                        }
                        Err(_) => {
                            tracing::debug!(
                                ?target,
                                "parked resume timed out; opening a fresh episode"
                            );
                            None
                        }
                    }
                }
                None => None,
            };
            if session.is_none() {
                // Cooldown after a failed episode, scoped to the cold
                // open: the cursor sits at the edge pouring motion in,
                // and every event would otherwise open a full QUIC
                // handshake — the dial storm that flapped control. Parked
                // reuse above is exempt (no handshake can start there).
                // The user simply keeps pushing; a fresh crossing retries.
                if episode_cooling_down(*last_failed_episode) {
                    tracing::info!(
                        ?target,
                        ?edge,
                        "crossing_refused: edge push in failed-episode cooldown"
                    );
                    let _ = router.restore_local(target);
                    resync_home_to_truth(router, capture_control);
                    park_inside(router, edge);
                    return Ok(());
                }
                // BOUNDED cold open (see COLD_OPEN_TIMEOUT): dial_session
                // knocks for up to 60s on a dead address, and awaiting it
                // inline stalls this whole drive task — no routing, no
                // heartbeat, no probe ticks — while pushes queue behind.
                // A dead peer then reads as a minute-long freeze per push.
                // Fail fast instead: the cooldown above paces retries and
                // the next deliberate push redials.
                match tokio::time::timeout(
                    COLD_OPEN_TIMEOUT,
                    open_topology_session(TopologyOpen {
                        router,
                        identity,
                        peers,
                        node_name,
                        target,
                        target_x,
                        target_y,
                        state: snapshot.state,
                        event_barrier: captured.event_id,
                        first_event: Some(event),
                        request_lock_screen,
                        mode,
                        local_geometry,
                        clipboard_enabled,
                        initial_clipboard: initial_clipboard.clone(),
                        clipboard_revision,
                        clipboard_max_bytes,
                        sequence,
                        dir,
                        link_id: link.and_then(|link| link.link_id),
                        want_udp_motion,
                    }),
                )
                .await
                {
                    Ok(Ok(opened)) => session = Some(opened),
                    Ok(Err(error)) => {
                        // A banned epoch is a deliberate remote Disconnect: end
                        // the child so the UI reports it, instead of warning
                        // locally and retrying a dead link forever.
                        if is_link_ended_rejection(&error) {
                            eprintln!(
                                "THEKVM_STATUS {}",
                                ban_ended_status(link.and_then(|link| link.link_id))
                            );
                            return Err(error);
                        }
                        *last_failed_episode = Some(std::time::Instant::now());
                        // Single release path (belief-aware): the reaper
                        // heals any hold that outlives this either way.
                        release_suppression(capture_control, Some(&mut *suppression_requested));
                        let _ = router.restore_local(target);
                        resync_home_to_truth(router, capture_control);
                        park_inside(router, edge);
                        tracing::warn!(%error, ?target, "topology target unavailable; control remains local");
                    }
                    Err(_) => {
                        // Cold-open timeout (see COLD_OPEN_TIMEOUT): the
                        // peer is unreachable, asleep, or mid-restart —
                        // same handling as a refused dial, so one push at
                        // a dead peer costs seconds, never a minute, and
                        // the next deliberate push redials.
                        *last_failed_episode = Some(std::time::Instant::now());
                        release_suppression(capture_control, Some(&mut *suppression_requested));
                        let _ = router.restore_local(target);
                        resync_home_to_truth(router, capture_control);
                        park_inside(router, edge);
                        tracing::warn!(
                            ?target,
                            "topology cold open timed out; control remains local"
                        );
                    }
                }
            }
            if let Some(session) = session {
                // Snap the departing local cursor right to the exit
                // border before engaging suppression so the cursor never
                // appears stranded mid-screen on the exited machine.
                if let Some(local) = router.layout().screen(router.local_screen()) {
                    let (lx, ly) = router.local_cursor_position();
                    let (ex, ey) = match edge {
                        kvm_core::Edge::Left => (0, ly.min(local.height.saturating_sub(1))),
                        kvm_core::Edge::Right => (
                            local.width.saturating_sub(1),
                            ly.min(local.height.saturating_sub(1)),
                        ),
                        kvm_core::Edge::Top => (lx.min(local.width.saturating_sub(1)), 0),
                        kvm_core::Edge::Bottom => (
                            lx.min(local.width.saturating_sub(1)),
                            local.height.saturating_sub(1),
                        ),
                    };
                    let _ = capture_control.warp_cursor(ex, ey);
                }
                capture_control.set_exclusive(true)?;
                *suppression_requested = true;
                // Fresh episode: grace until the first Pong (see the
                // Progress signal); the watchdog enforces continued proof.
                *last_peer_progress = None;
                *unacked_pings = 0;
                *last_transfer = Some(std::time::Instant::now());
                // Fresh drive, fresh stall count: a dead network rebuilds
                // strikes in drops sustained over seconds, never in
                // per-event multi-second waits.
                *send_strikes = 0;
                *send_stall_since = None;
                let target_geometry_fp = router
                    .screen(target)
                    .and_then(|s| s.peer_fingerprint.clone());
                adopt_peer_geometry(router, target_geometry_fp.as_deref(), session.peer_geometry);
                router.set_overshoot_entry(session.peer_overshoot_entry);
                *active = Some(session);
                arm_motion_trace();
                // Baseline the inbound-while-driving signal for this
                // drive: only growth past this point means the peer is
                // driving us back (see the auto-yield above).
                *divert_baseline = kvm_platform::capture::inbound_while_driving_count();
                // Fresh drive, fresh activity baseline: the first yield
                // probe records instead of firing, so input the peer
                // sent on an older drive can never end this crossing.
                *inbound_baselines_fresh = false;
                let name = router
                    .screen(target)
                    .map(|screen| screen.name.clone())
                    .unwrap_or_else(|| format!("screen {}", target.0));
                // open_ms proves the crossing cost (a resumed park reads
                // ~0ms; a cold dial reads handshake + provisioning);
                // local_wheel names scroll that arrived while nobody was
                // driven.
                tracing::info!(
                    ?target,
                    open_ms = opened_at.elapsed().as_millis(),
                    resumed,
                    local_wheel = *local_wheel_dropped,
                    "topology handoff activated"
                );
                // Handoff-open diagnostic: how far the OS pointer truth
                // stood from the exit edge at the crossing moment.
                // Near-zero = a genuine sustained push; far = virtual and
                // truth disagree (input scaling), never a feel complaint.
                if let Ok(Some((truth_x, truth_y))) =
                    kvm_platform::capture::current_cursor_position()
                {
                    if let Some(local) = router.layout().screen(router.local_screen()) {
                        let gap = match edge {
                            kvm_core::Edge::Left => truth_x as i64,
                            kvm_core::Edge::Right => {
                                i64::from(local.width.saturating_sub(1)) - truth_x as i64
                            }
                            kvm_core::Edge::Top => truth_y as i64,
                            kvm_core::Edge::Bottom => {
                                i64::from(local.height.saturating_sub(1)) - truth_y as i64
                            }
                        };
                        tracing::info!(
                            ?edge,
                            truth_gap_px = gap,
                            "topology handoff opened this far from the edge"
                        );
                    }
                }
                eprintln!("THEKVM_STATUS driving {name}");
            }
        }
    }
    Ok(())
}

struct TopologyOpen<'a> {
    router: &'a EdgeRouter,
    identity: &'a Identity,
    peers: &'a PeerBook,
    node_name: &'a str,
    target: ScreenId,
    target_x: u32,
    target_y: u32,
    state: InputState,
    event_barrier: u64,
    first_event: Option<InputEvent>,
    request_lock_screen: bool,
    mode: Mode,
    local_geometry: Option<ScreenGeometry>,
    clipboard_enabled: bool,
    initial_clipboard: ClipboardInitial,
    clipboard_revision: &'a mut u64,
    /// Per-link clipboard cap (Settings, default 2MB): the initial sync
    /// sends chunked up to this, never more.
    clipboard_max_bytes: u64,
    sequence: &'a mut u64,
    dir: &'a std::path::Path,
    /// Administrative epoch both sides share (None for legacy children).
    link_id: Option<u64>,
    /// Dialer wants UDP fast-path motion for episodes on this link.
    want_udp_motion: bool,
}

async fn open_topology_session(request: TopologyOpen<'_>) -> Result<TopologySession> {
    let TopologyOpen {
        router,
        identity,
        peers,
        node_name,
        target,
        target_x,
        target_y,
        state,
        event_barrier,
        first_event,
        request_lock_screen,
        mode,
        local_geometry,
        clipboard_enabled,
        initial_clipboard,
        clipboard_revision,
        clipboard_max_bytes,
        sequence,
        dir,
        link_id,
        want_udp_motion,
    } = request;
    let screen = router
        .screen(target)
        .context("topology target screen disappeared")?;
    let fingerprint = screen
        .peer_fingerprint
        .as_deref()
        .context("target screen has no paired peer fingerprint")?;
    let peer_name = screen.name.clone();
    let policy = ConnectPolicy {
        node_name,
        request_lock_screen,
        mode,
        clipboard_enabled,
        screen_geometry: local_geometry,
        link_id,
        udp_motion: want_udp_motion,
    };
    // Warm first: an episode on the live association skips endpoint setup
    // and the QUIC handshake, so the crossing feels instant. A stale
    // association falls back to a cold dial, which re-warms the pool. Only
    // a cold dial teaches us anything new about the peer's address (it
    // heals the book across DHCP moves); warm episodes skip re-resolving.
    // Snapshot the live-remote fallback BEFORE take_warm_link drains the
    // pool: a failed warm episode still leaves its address behind for the
    // cold dial's second knock (see cold_topology_dial).
    let live_fallback = peek_live_remote(fingerprint);
    let (conn, mut send, recv, motion_send, capabilities, dialed_address) =
        match take_warm_link(fingerprint) {
            Some(warm) => match open_episode_stream(&warm, policy).await {
                Ok((send, recv, motion_send, capabilities)) => {
                    tracing::debug!(?target, "topology episode opened on the warm link");
                    (warm, send, recv, motion_send, capabilities, None)
                }
                Err(error) => {
                    tracing::debug!(%error, ?target, "warm link episode failed; re-dialling");
                    let (conn, send, recv, motion_send, capabilities, address) =
                        cold_topology_dial(
                            identity,
                            peers,
                            fingerprint,
                            &peer_name,
                            policy,
                            dir,
                            live_fallback,
                        )
                        .await?;
                    (conn, send, recv, motion_send, capabilities, Some(address))
                }
            },
            None => {
                let (conn, send, recv, motion_send, capabilities, address) = cold_topology_dial(
                    identity,
                    peers,
                    fingerprint,
                    &peer_name,
                    policy,
                    dir,
                    live_fallback,
                )
                .await?;
                (conn, send, recv, motion_send, capabilities, Some(address))
            }
        };
    store_warm_link(&conn, fingerprint);
    if let Some(address) = dialed_address {
        if let Ok(presented) = peer_fingerprint(&conn) {
            note_peer_address(dir, &presented, &address);
        }
    }
    let clipboard_enabled = capabilities.clipboard_enabled;
    // The session IS with this peer (fingerprint verified at dial), so
    // its Hello advertisement IS this target's geometry: match by
    // session, never by screen number. Local numbers never agree
    // across machines (both sides number themselves 2 here), so the
    // old screen_id filter dropped every advertisement and every wire
    // point flew blind (wire=None fleet-wide, entries clamped wrong).
    let (target_name, target_x, target_y, wire_geometry) = handoff_wire_target(
        router,
        target,
        target_x,
        target_y,
        capabilities.screen_geometry,
    )?;
    write_frame(
        &mut send,
        &WireMessage::PointerHandoff {
            screen_id: target.0,
            target_name,
            x: target_x,
            y: target_y,
            screen_geometry: wire_geometry,
        },
    )
    .await?;
    send_state_sync(&mut send, state).await?;
    if clipboard_enabled {
        send_initial_clipboard(
            &mut send,
            &initial_clipboard,
            clipboard_revision,
            clipboard_max_bytes,
        )
        .await?;
    }
    // UDP fast-path motion: the Hello above negotiated it, so arm the
    // outbound sender from the live association's peer address. Without
    // this every topology episode falls back to the QUIC stream (the
    // lag): only the fixed-peer path used to arm it.
    let udp_sender = if capabilities.udp_motion {
        if let Some(epoch) = link_id {
            arm_udp_motion_sender(
                &identity.fingerprint_hex(),
                fingerprint,
                epoch,
                conn.remote_address(),
            )
            .await
        } else {
            tracing::debug!("udp motion negotiated without a link epoch; motion stays on QUIC");
            None
        }
    } else {
        tracing::info!("peer did not accept udp motion; motion stays on QUIC");
        None
    };
    let mut session = spawn_episode_driver(
        conn,
        send,
        recv,
        motion_send,
        capabilities,
        udp_sender,
        target,
        event_barrier,
    );
    // Normalize the first event for this peer's scroll capability exactly
    // like every later event: an older peer gets detents, never raw 120ths
    // it would misread as hundreds of detents.
    let first_event = first_event.and_then(|event| {
        outgoing_wheel_event(event, session.peer_smooth, &mut session.wheel_debt)
    });
    if let Some(event) = first_event {
        *sequence = sequence.wrapping_add(1);
        // Keep the first post-handoff motion on the same ordered stream as
        // PointerHandoff. A datagram could otherwise race the stream frame
        // and be applied before the receiver knows which logical screen it
        // owns.
        write_frame(
            &mut session.send,
            &WireMessage::Input(InputPacket {
                sequence: *sequence,
                event,
            }),
        )
        .await?;
    }
    session.handed_off = true;
    Ok(session)
}

/// Policy every episode dial presents (fresh, reused, or pre-warmed): one
/// constructor so all three prove the same node, mode, clipboard, geometry
/// and link epoch.
fn episode_policy<'a>(
    config: &'a Config,
    link: Option<&'a TopologyLink>,
    local_geometry: Option<ScreenGeometry>,
) -> ConnectPolicy<'a> {
    ConnectPolicy {
        node_name: &config.device_name,
        request_lock_screen: config.allow_lock_screen_control,
        mode: config.mode,
        clipboard_enabled: config.clipboard_enabled,
        screen_geometry: local_geometry,
        link_id: link.and_then(|link| link.link_id),
        udp_motion: true, // UDP cemented: every dial offers motion fast path
    }
}

/// The session a peer frame belongs to: the live drive, or the parked
/// stream when this machine is local. Clipboard that arrives during a
/// rest has to land on the park, or the next resume throws it away.
fn signal_session<'a>(
    from_active: bool,
    active: &'a mut Option<TopologySession>,
    parked: &'a mut Option<TopologySession>,
) -> Option<&'a mut TopologySession> {
    if from_active {
        active.as_mut()
    } else {
        parked.as_mut()
    }
}

/// CB-07 ordering version. The wire still carries one `u64`, but the
/// value is now a hybrid logical clock rather than a bare per-process
/// counter:
///
/// ```text
/// [44-bit Unix milliseconds][12-bit sender tag][8-bit per-sender sequence]
/// ```
///
/// The timestamp makes versions comparable across machines; the
/// sender tag (first 12 bits of the local identity fingerprint) is
/// the deterministic tie-break for copies in the same millisecond;
/// the sequence orders multiple copies on one sender. Older peers
/// that still number events 1, 2, 3... remain intelligible: any
/// HLC version is numerically greater, while the u64 framing, cap
/// checks and deduplication (` revision <= watermark`) are
/// identical. Gap recovery is handled by the latest-copy replay on
/// every fresh, resumed or parked episode.
const CLIPBOARD_VERSION_MS_SHIFT: u32 = 20;
const CLIPBOARD_VERSION_SENDER_SHIFT: u32 = 8;
const CLIPBOARD_VERSION_SENDER_MASK: u64 = 0x0fff;
const CLIPBOARD_VERSION_SEQ_MASK: u64 = 0x00ff;
const CLIPBOARD_VERSION_MS_MASK: u64 = (1_u64 << 44) - 1;
static LAST_CLIPBOARD_VERSION: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

fn clipboard_version_candidate(now_ms: u64, sender_tag: u64, sequence: u64) -> u64 {
    ((now_ms & CLIPBOARD_VERSION_MS_MASK) << CLIPBOARD_VERSION_MS_SHIFT)
        | ((sender_tag & CLIPBOARD_VERSION_SENDER_MASK) << CLIPBOARD_VERSION_SENDER_SHIFT)
        | (sequence & CLIPBOARD_VERSION_SEQ_MASK)
}

fn clipboard_sender_tag() -> u64 {
    static TAG: std::sync::OnceLock<u64> = std::sync::OnceLock::new();
    *TAG.get_or_init(|| {
        let fingerprint = Identity::load_or_create(&data_dir())
            .map(|identity| identity.fingerprint)
            .unwrap_or_default();
        if fingerprint == [0_u8; 32] {
            // Test/headless fallback: stable for this process and still
            // a usable tie-break because it is distinct per process.
            let nanos = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap_or_default()
                .as_nanos();
            ((nanos ^ (std::process::id() as u128)) & 0x0fff) as u64
        } else {
            (((fingerprint[0] as u64) << 4) | ((fingerprint[1] as u64) >> 4))
                & CLIPBOARD_VERSION_SENDER_MASK
        }
    })
}

fn next_clipboard_version(previous: u64) -> u64 {
    static SEQUENCE: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let now_ms = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis() as u64;
    let sequence = SEQUENCE.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let candidate = clipboard_version_candidate(now_ms, clipboard_sender_tag(), sequence);
    if candidate <= previous {
        previous.saturating_add(1)
    } else {
        candidate
    }
}

/// Check a clipboard frame against both this stream's floor and the
/// process-wide high-water mark. This helper deliberately does not
/// advance the watermark: chunked transfers must be allowed to feed a
/// `Start`, intermediate chunks and the matching `End` under one
/// revision, while actual application (below) advances it exactly
/// once. Disabled streams stay quiet; a stale revision is logged so a
/// stuck counter is visible in the journal.
fn clipboard_frame_current(enabled: bool, revision: u64, remote: u64) -> bool {
    if !enabled {
        return false;
    }
    // One daemon may drive several peer links. CB-07 needs versions
    // compared across senders, so the receiver watermark is the
    // process-wide high-water mark; `remote` remains the per-stream
    // floor and is kept for stream-local diagnostics.
    let observed = LAST_CLIPBOARD_VERSION.load(std::sync::atomic::Ordering::Acquire);
    let watermark = remote.max(observed);
    if revision <= watermark {
        tracing::info!(
            revision,
            remote,
            observed,
            "dropping peer clipboard frame; revision is not newer"
        );
        return false;
    }
    true
}

/// Atomically advance the process-wide clipboard high-water mark.
/// Callers invoke this immediately before applying a completed paste:
/// returning false means a newer event from another sender won the
/// race and this completion must not clobber it.
fn clipboard_revision_advance(revision: u64) -> bool {
    loop {
        let observed = LAST_CLIPBOARD_VERSION.load(std::sync::atomic::Ordering::Acquire);
        if revision <= observed {
            return false;
        }
        if LAST_CLIPBOARD_VERSION
            .compare_exchange_weak(
                observed,
                revision,
                std::sync::atomic::Ordering::AcqRel,
                std::sync::atomic::Ordering::Acquire,
            )
            .is_ok()
        {
            return true;
        }
    }
}

/// Test-only reset for the process-wide watermark: keeps unit tests
/// independent of execution order and parallel scheduling.
#[cfg(test)]
fn reset_clipboard_watermark_for_tests() {
    LAST_CLIPBOARD_VERSION.store(0, std::sync::atomic::Ordering::Release);
}

/// How long a Pong still counts as proof that a parked stream is alive.
/// Keep-alive pings every 5s, so one missed interval still resumes
/// without a fresh round trip. Older than this, one 250ms Ping/Pong
/// decides; a miss finishes the park and the caller dials cold.
const PARKED_LIVENESS: Duration = Duration::from_secs(6);

enum ParkDrain {
    /// A Pong just arrived, or the last one is still inside
    /// [`PARKED_LIVENESS`].
    Fresh,
    /// Nothing proved the peer app recently. The caller may ping.
    Unknown,
    /// The peer closed the stream.
    Closed,
}

/// Move queued peer frames onto `session.deferred` instead of dropping
/// them. A Progress in that queue (or a recent `last_progress`) is
/// liveness. Clipboard that landed during the rest stays queued for the
/// drive loop. Bounded (see DEFERRED_CAP): an unresponsive drive loop
/// plus a chatty peer must not grow memory without limit over
/// hours-long links.
fn drain_parked_signals(session: &mut TopologySession) -> ParkDrain {
    let mut fresh = session
        .last_progress
        .is_some_and(|when| when.elapsed() < PARKED_LIVENESS);
    loop {
        match session.signals.try_recv() {
            Ok(RemoteSignal::Progress) => {
                fresh = true;
                session.last_progress = Some(std::time::Instant::now());
            }
            Ok(RemoteSignal::Closed) => return ParkDrain::Closed,
            Ok(other) => push_deferred_capped(session, other),
            Err(tokio::sync::mpsc::error::TryRecvError::Empty) => break,
            Err(tokio::sync::mpsc::error::TryRecvError::Disconnected) => return ParkDrain::Closed,
        }
    }
    if fresh {
        ParkDrain::Fresh
    } else {
        ParkDrain::Unknown
    }
}

/// Cap for queued peer frames on one session (see `deferred`): bounds
/// memory over hours-long links. Oldest drops first with a loud line;
/// Progress never queues (it folds into `last_progress`), so the cap
/// only ever bites clipboard bursts.
const DEFERRED_CAP: usize = 64;

/// Queue one peer frame on the session, dropping the oldest when the
/// cap is hit. Pure-ish for tests (the session owns the queue).
fn push_deferred_capped(session: &mut TopologySession, signal: RemoteSignal) {
    if deferred_overflowed(session.deferred.len()) {
        session.deferred.pop_front();
        tracing::warn!("parked session deferred queue full; dropping oldest peer frame");
    }
    session.deferred.push_back(signal);
}

/// Pure cap predicate for [`push_deferred_capped`]: the queue holds at
/// most DEFERRED_CAP frames. Pinned by test so hours-long links can
/// never grow it without limit.
fn deferred_overflowed(len: usize) -> bool {
    len >= DEFERRED_CAP
}

/// Take the parked drive stream when it already targets this screen and its
/// association is still alive. A stale park (wrong target, dead
/// association) is finished here — freeing the peer's input slot — so a
/// fresh episode follows instead of leaking a zombie.
async fn take_parked_for(
    parked: &mut Option<TopologySession>,
    target: ScreenId,
) -> Option<TopologySession> {
    let mut session = parked.take()?;
    if session.target != target || session.connection.close_reason().is_some() {
        // Reason-logged (not silent): every cold open pays a dial, so
        // the journal must say WHY the warm park was skipped.
        tracing::debug!(?target, parked_target = ?session.target, "parked drive stream skipped (wrong target or dead association); dialling fresh");
        tokio::spawn(session.finish());
        return None;
    }
    match drain_parked_signals(&mut session) {
        ParkDrain::Closed => {
            tracing::debug!(
                ?target,
                "parked drive stream skipped (peer closed); dialling fresh"
            );
            tokio::spawn(session.finish());
            return None;
        }
        ParkDrain::Fresh => return Some(session),
        ParkDrain::Unknown => {}
    }
    // No recent Pong. One bounded Ping/Pong proves the peer still reads
    // this stream. Non-progress frames (clipboard) are kept, not dropped.
    // 250ms: on LAN the Pong is milliseconds, and a miss dials fresh
    // instead of opening a silent drive.
    let verified = tokio::time::timeout(Duration::from_millis(250), async {
        write_frame(&mut session.send, &WireMessage::Ping { nonce: 0 }).await?;
        loop {
            match session.signals.recv().await {
                Some(RemoteSignal::Progress) => {
                    session.last_progress = Some(std::time::Instant::now());
                    return Ok::<(), anyhow::Error>(());
                }
                Some(RemoteSignal::Closed) | None => {
                    anyhow::bail!("parked drive stream closed");
                }
                Some(other) => push_deferred_capped(&mut session, other),
            }
        }
    })
    .await;
    match verified {
        Ok(Ok(())) => Some(session),
        Ok(Err(error)) => {
            tracing::debug!(%error, ?target, "parked drive stream failed liveness; dialling fresh");
            tokio::spawn(session.finish());
            None
        }
        Err(_) => {
            tracing::debug!(
                ?target,
                "parked drive stream liveness timed out; dialling fresh"
            );
            tokio::spawn(session.finish());
            None
        }
    }
}

/// Drive on an idle/pre-warmed or parked stream: Handoff + state + first
/// input go out on the ALREADY-ACCEPTED stream, so a crossing costs one
/// frame (~0ms on LAN), never a dial. Our fresh push wins: anything the
/// peer queued while parked is dropped before driving.
#[allow(clippy::too_many_arguments)]
async fn resume_parked_session(
    session: TopologySession,
    router: &EdgeRouter,
    target: ScreenId,
    target_x: u32,
    target_y: u32,
    state: InputState,
    first_event: Option<InputEvent>,
    initial_clipboard: ClipboardInitial,
    clipboard_revision: &mut u64,
    clipboard_max_bytes: u64,
    sequence: &mut u64,
    event_barrier: u64,
) -> Result<TopologySession> {
    let mut session = session;
    if matches!(drain_parked_signals(&mut session), ParkDrain::Closed) {
        anyhow::bail!("parked drive stream closed");
    }
    session.event_barrier = event_barrier;
    // Same session-scoping as the fresh open above: the parked
    // session's capabilities are this peer's advertisement (see
    // above) — never screen-number filtered.
    let (target_name, target_x, target_y, wire_geometry) =
        handoff_wire_target(router, target, target_x, target_y, session.peer_geometry)?;
    drive_step(61);
    write_frame(
        &mut session.send,
        &WireMessage::PointerHandoff {
            screen_id: target.0,
            target_name,
            x: target_x,
            y: target_y,
            screen_geometry: wire_geometry,
        },
    )
    .await?;
    drive_step(62);
    send_state_sync(&mut session.send, state).await?;
    drive_step(63);
    if session.clipboard_enabled {
        send_initial_clipboard(
            &mut session.send,
            &initial_clipboard,
            clipboard_revision,
            clipboard_max_bytes,
        )
        .await?;
    }
    drive_step(64);
    let first_event = first_event.and_then(|event| {
        outgoing_wheel_event(event, session.peer_smooth, &mut session.wheel_debt)
    });
    if let Some(event) = first_event {
        *sequence = sequence.wrapping_add(1);
        // Same ordering rule as a fresh open: the first post-handoff
        // motion rides the stream, never a datagram.
        write_frame(
            &mut session.send,
            &WireMessage::Input(InputPacket {
                sequence: *sequence,
                event,
            }),
        )
        .await?;
    }
    session.handed_off = true;
    Ok(session)
}

/// Pre-warm the drive stream at edge-ready (always-ready parity): open one
/// episode stream on the live association BEFORE any crossing, so even the
/// first push costs one Handoff frame instead of a dial plus a
/// just-in-time receiver provisioning (uinput create + helpers). Silent on
/// failure — the first real push opens cold exactly as before.
#[allow(clippy::too_many_arguments)]
async fn prewarm_link_stream(
    identity: &Identity,
    peers: &PeerBook,
    config: &Config,
    router: &EdgeRouter,
    link: &TopologyLink,
    dir: &std::path::Path,
    local_geometry: Option<ScreenGeometry>,
) -> Result<Option<TopologySession>> {
    let screen = router
        .layout()
        .screens
        .iter()
        .find(|screen| screen.peer_fingerprint.as_deref() == Some(link.fingerprint.as_str()));
    let Some(screen) = screen else {
        return Ok(None);
    };
    let target = screen.id;
    let policy = episode_policy(config, Some(link), local_geometry);
    let (conn, send, recv, motion_send, capabilities) = match take_warm_link(&link.fingerprint) {
        Some(warm) => match open_episode_stream(&warm, policy).await {
            Ok((send, recv, motion_send, capabilities)) => {
                (warm, send, recv, motion_send, capabilities)
            }
            Err(error) => {
                // A ban on the warm link is final (peer re-epoch'd): fail
                // the child loudly instead of idling a zombie that can
                // never drive again.
                if is_link_ended_rejection(&error) {
                    return Err(error);
                }
                // INFO, not debug: a silent prewarm miss reads as "first
                // crossing flaps/dies" with nothing in the journal.
                tracing::info!(%error, "pre-warm on the warm link failed; dialling cold");
                match cold_topology_dial(
                    identity,
                    peers,
                    &link.fingerprint,
                    &screen.name,
                    policy,
                    dir,
                    None,
                )
                .await
                {
                    Ok((conn, send, recv, motion_send, capabilities, _)) => {
                        store_warm_link(&conn, &link.fingerprint);
                        (conn, send, recv, motion_send, capabilities)
                    }
                    Err(error) => {
                        if is_link_ended_rejection(&error) {
                            return Err(error);
                        }
                        tracing::info!(%error, "pre-warm cold dial failed; first crossing opens cold");
                        return Ok(None);
                    }
                }
            }
        },
        None => {
            match cold_topology_dial(
                identity,
                peers,
                &link.fingerprint,
                &screen.name,
                policy,
                dir,
                None,
            )
            .await
            {
                Ok((conn, send, recv, motion_send, capabilities, _)) => {
                    store_warm_link(&conn, &link.fingerprint);
                    (conn, send, recv, motion_send, capabilities)
                }
                Err(error) => {
                    if is_link_ended_rejection(&error) {
                        return Err(error);
                    }
                    tracing::info!(%error, "pre-warm cold dial failed (no warm link); first crossing opens cold");
                    return Ok(None);
                }
            }
        }
    };
    tracing::info!(
        ?target,
        "link drive stream pre-warmed; first crossing needs no dial"
    );
    // Same arming as a fresh open (see above): a pre-warmed episode that
    // gets resumed directly must already have its sender, or its motion
    // falls back to QUIC until the next fresh open.
    let udp_sender = if capabilities.udp_motion {
        match link.link_id {
            Some(epoch) => {
                arm_udp_motion_sender(
                    &identity.fingerprint_hex(),
                    &link.fingerprint,
                    epoch,
                    conn.remote_address(),
                )
                .await
            }
            None => None,
        }
    } else {
        None
    };
    Ok(Some(spawn_episode_driver(
        conn,
        send,
        recv,
        motion_send,
        capabilities,
        udp_sender,
        target,
        0,
    )))
}

/// Adopt the linked peer's advertised dims into the driver router (see
/// EdgeRouter::adopt_peer_screen_size). The driver maps entry points,
/// virtual bounds, and return heights against the PEER screen: with the
/// stale configured fallback in force while both ends measure smaller
/// truth, entries land clamped to wrong heights, the virtual cursor
/// roams a screen that does not exist (phantom mid-screen exits), and
/// returns map through an identity that preserves nothing. Best-effort:
/// a missing/degenerate advertisement keeps the fallback and logs why.
fn adopt_peer_geometry(
    router: &mut EdgeRouter,
    fingerprint: Option<&str>,
    peer_geometry: Option<ScreenGeometry>,
) {
    let (Some(fingerprint), Some(geometry)) = (fingerprint, peer_geometry) else {
        tracing::debug!("peer geometry unavailable; keeping configured peer dims");
        return;
    };
    if geometry.width < 2 || geometry.height < 2 {
        tracing::debug!(
            ?geometry,
            "peer geometry degenerate; keeping configured peer dims"
        );
        return;
    }
    match router.adopt_peer_screen_size(fingerprint, geometry.width, geometry.height) {
        Some((width, height)) => tracing::info!(
            peer = fingerprint,
            width,
            height,
            "topology peer geometry adopted"
        ),
        None => tracing::info!(
            peer = fingerprint,
            "peer geometry matches no linked screen; keeping configured peer dims"
        ),
    }
}

/// Map an edge-entry point into the peer's current geometry and name the
/// target screen. Shared by fresh opens and parked resumes so both land
/// identically — entry at the proportional edge point, never mid-screen.
fn handoff_wire_target(
    router: &EdgeRouter,
    target: ScreenId,
    target_x: u32,
    target_y: u32,
    peer_geometry: Option<ScreenGeometry>,
) -> Result<(String, u32, u32, Option<ScreenGeometry>)> {
    let screen = router
        .screen(target)
        .context("topology target screen disappeared")?;
    let target_geometry = ScreenGeometry {
        screen_id: target.0,
        width: screen.width,
        height: screen.height,
    };
    let (x, y, wire_geometry) = match peer_geometry {
        Some(peer_geometry) => {
            let (x, y) = remap_position(target_x, target_y, Some(target_geometry), peer_geometry);
            (x, y, Some(peer_geometry))
        }
        None => (
            target_x.min(target_geometry.width.saturating_sub(1)),
            target_y.min(target_geometry.height.saturating_sub(1)),
            None,
        ),
    };
    Ok((screen.name.clone(), x, y, wire_geometry))
}

/// Build a drive session around an already-accepted episode stream — a
/// fresh dial and a parked reuse converge here: response drain, capability
/// snapshot, quiet census. Handoff/state/first-input go out next (fresh
/// open sends them inline below; parked reuse sends them in
/// `resume_parked_session`).
#[allow(clippy::too_many_arguments)]
fn spawn_episode_driver(
    connection: quinn::Connection,
    send: quinn::SendStream,
    recv: quinn::RecvStream,
    motion_send: Option<quinn::SendStream>,
    capabilities: SessionCapabilities,
    udp_sender: Option<UdpMotionSender>,
    target: ScreenId,
    event_barrier: u64,
) -> TopologySession {
    let (signal_tx, signal_rx) = tokio::sync::mpsc::unbounded_channel();
    let response_drain = tokio::spawn(drain_peer_responses(recv, signal_tx));
    TopologySession {
        target,
        connection,
        send,
        motion_send,
        signals: signal_rx,
        response_drain,
        event_barrier,
        clipboard_enabled: capabilities.clipboard_enabled,
        remote_clipboard_revision: 0,
        peer_smooth: capabilities.smooth_scroll,
        peer_pinch: capabilities.pinch_zoom,
        peer_overshoot_entry: capabilities.overshoot_entry,
        pinch_held: false,
        peer_geometry: capabilities.screen_geometry,
        handed_off: false,
        wheel_debt: WheelDowngrade::default(),
        wheel_stall_debt: (0, 0),
        wheel_captured: 0,
        smooth_captured: 0,
        wheel_forwarded: 0,
        wheel_sum_x: 0,
        wheel_sum_y: 0,
        motion_captured: 0,
        motion_forwarded: 0,
        motion_coalesced: 0,
        motion_dropped_stall: 0,
        wheel_dropped_stall: 0,
        input_dropped_stall: 0,
        motion_first: None,
        motion_zero_deltas: 0,
        motion_sum_dx: 0,
        motion_sum_dy: 0,
        datagrams_sent: 0,
        udp_motion: capabilities.udp_motion,
        udp_sender,
        udp_packets_sent: 0,
        deferred: std::collections::VecDeque::new(),
        last_progress: None,
    }
}

/// Cold dial for one topology episode: resolve the peer's daemon address
/// and run the full TLS handshake. Successful episodes re-warm the link
/// pool (see `open_topology_session`); the address also heals the peer
/// book across DHCP moves.
async fn cold_topology_dial(
    identity: &Identity,
    peers: &PeerBook,
    fingerprint: &str,
    peer_name: &str,
    policy: ConnectPolicy<'_>,
    dir: &std::path::Path,
    live_fallback: Option<String>,
) -> Result<(
    quinn::Connection,
    quinn::SendStream,
    quinn::RecvStream,
    Option<quinn::SendStream>,
    SessionCapabilities,
    String,
)> {
    let merged = load_merged_peer_book(dir);
    let book_ref = if merged.peers.is_empty() {
        peers
    } else {
        &merged
    };
    let address = resolve_peer_address(book_ref, fingerprint, peer_name).or_else(|_| {
        live_fallback
            .clone()
            .context("target screen peer has no saved address")
    })?;
    match dial_session(identity, book_ref, &address, policy, Some(fingerprint), dir).await {
        Ok((conn, send, recv, motion_send, capabilities)) => {
            Ok((conn, send, recv, motion_send, capabilities, address))
        }
        Err(first) => {
            // Stale book after a DHCP move: try the live association address
            // first, then active LAN discovery / history-based IP healing.
            if let Some(live) = live_fallback.filter(|live| *live != address) {
                tracing::info!(%first, book = %address, live = %live, "cold dial failed; retrying on the live association address");
                if let Ok((conn, send, recv, motion_send, capabilities)) =
                    dial_session(identity, book_ref, &live, policy, Some(fingerprint), dir).await
                {
                    return Ok((conn, send, recv, motion_send, capabilities, live));
                }
            }
            if let Some(healed) = heal_peer_address(dir, book_ref, &address).await {
                tracing::info!(%first, book = %address, healed = %healed, "cold dial failed; retrying on healed peer IP");
                let (conn, send, recv, motion_send, capabilities) =
                    dial_session(identity, book_ref, &healed, policy, Some(fingerprint), dir)
                        .await?;
                persist_verified_auto_connect(dir, fingerprint, &healed).await;
                return Ok((conn, send, recv, motion_send, capabilities, healed));
            }
            Err(first)
        }
    }
}

async fn drain_peer_responses(
    mut recv: quinn::RecvStream,
    signal: tokio::sync::mpsc::UnboundedSender<RemoteSignal>,
) {
    while let Ok(Some(message)) = read_frame(&mut recv).await {
        match message {
            WireMessage::HandoffRequest {
                screen_id,
                target_name,
                x,
                y,
                dx,
                dy,
                screen_geometry,
            } => {
                let _ = signal.send(RemoteSignal::Handoff(RemoteHandoff {
                    screen_id,
                    target_name,
                    x,
                    y,
                    dx,
                    dy,
                    screen_geometry,
                }));
            }
            WireMessage::ClipboardText { revision, text } => {
                let _ = signal.send(RemoteSignal::Clipboard { revision, text });
            }
            WireMessage::ClipboardImage {
                revision,
                png_base64,
                width,
                height,
            } => {
                let _ = signal.send(RemoteSignal::ClipboardImage {
                    revision,
                    png_base64,
                    width,
                    height,
                });
            }
            WireMessage::ClipboardStart {
                revision,
                total_bytes,
                chunks,
            } => {
                let _ = signal.send(RemoteSignal::ClipboardStart {
                    revision,
                    total_bytes,
                    chunks,
                });
            }
            WireMessage::ClipboardChunk {
                revision,
                index,
                data,
            } => {
                let _ = signal.send(RemoteSignal::ClipboardChunk {
                    revision,
                    index,
                    data,
                });
            }
            WireMessage::ClipboardImageStart {
                revision,
                total_bytes,
                chunks,
                width,
                height,
            } => {
                let _ = signal.send(RemoteSignal::ClipboardImageStart {
                    revision,
                    total_bytes,
                    chunks,
                    width,
                    height,
                });
            }
            WireMessage::ClipboardImageChunk {
                revision,
                index,
                data,
            } => {
                let _ = signal.send(RemoteSignal::ClipboardImageChunk {
                    revision,
                    index,
                    data,
                });
            }
            WireMessage::ClipboardImageEnd { revision } => {
                let _ = signal.send(RemoteSignal::ClipboardImageEnd { revision });
            }
            WireMessage::ClipboardFilesStart {
                revision,
                total_bytes,
                files,
            } => {
                let _ = signal.send(RemoteSignal::ClipboardFilesStart {
                    revision,
                    total_bytes,
                    files,
                });
            }
            WireMessage::ClipboardFileStart {
                revision,
                name,
                total_bytes,
                chunks,
            } => {
                let _ = signal.send(RemoteSignal::ClipboardFileStart {
                    revision,
                    name,
                    total_bytes,
                    chunks,
                });
            }
            WireMessage::ClipboardFileChunk {
                revision,
                index,
                data,
            } => {
                let _ = signal.send(RemoteSignal::ClipboardFileChunk {
                    revision,
                    index,
                    data,
                });
            }
            WireMessage::ClipboardFileEnd { revision } => {
                let _ = signal.send(RemoteSignal::ClipboardFileEnd { revision });
            }
            WireMessage::ClipboardFilesEnd { revision, files } => {
                let _ = signal.send(RemoteSignal::ClipboardFilesEnd { revision, files });
            }
            WireMessage::ClipboardEnd { revision } => {
                let _ = signal.send(RemoteSignal::ClipboardEnd { revision });
            }
            WireMessage::Pong { .. } => {
                let _ = signal.send(RemoteSignal::Progress);
            }
            WireMessage::Reject { .. } => break,
            _ => {}
        }
    }
    let _ = signal.send(RemoteSignal::Closed);
}

/// Sender capture factory: on Windows, capture in a SYSTEM helper when
/// the service can spawn one (see windows_helper::create_system_capture_backend
/// — foreground integrity/UIPI otherwise blinds medium-IL hooks whenever
/// an elevated window is focused), falling back to the in-process hook
/// backend when no service owns the machine (portable installs) or the
/// spawn failed recently. `THEKVM_SYSTEM_CAPTURE=0` forces in-process
/// capture (the pre-fix behavior) for A/B diagnosis and rollback.
fn create_sender_capture(
    prefer_wayland: bool,
    exclusive: bool,
) -> Result<Box<dyn kvm_platform::capture::CaptureBackend>> {
    #[cfg(target_os = "windows")]
    {
        static LAST_HELPER_FAILURE: std::sync::OnceLock<
            std::sync::Mutex<Option<std::time::Instant>>,
        > = std::sync::OnceLock::new();
        let disabled = std::env::var("THEKVM_SYSTEM_CAPTURE").as_deref() == Ok("0");
        let recently_failed = LAST_HELPER_FAILURE
            .get_or_init(|| std::sync::Mutex::new(None))
            .lock()
            .ok()
            .and_then(|guard| *guard)
            .is_some_and(|at| at.elapsed() < std::time::Duration::from_secs(60));
        if !disabled && !recently_failed {
            match crate::windows_helper::create_system_capture_backend() {
                Ok(backend) => {
                    tracing::info!("sender capture via SYSTEM helper (foreground-integrity proof)");
                    return Ok(backend);
                }
                Err(error) => {
                    if let Some(slot) = LAST_HELPER_FAILURE.get() {
                        if let Ok(mut guard) = slot.lock() {
                            *guard = Some(std::time::Instant::now());
                        }
                    }
                    tracing::debug!(
                        %error,
                        "SYSTEM capture helper unavailable; using in-process capture"
                    );
                }
            }
        }
    }
    match kvm_platform::capture::create_capture(prefer_wayland, exclusive) {
        Ok(backend) => Ok(backend),
        Err(error) => Err(anyhow::Error::from(error)),
    }
}

fn start_capture(
    exclusive: bool,
    prefer_wayland: bool,
) -> Result<(
    tokio::sync::mpsc::Receiver<CapturedEvent>,
    tokio::sync::mpsc::Receiver<CapturedEvent>,
    CaptureGuard,
)> {
    let mut capture = create_sender_capture(prefer_wayland, exclusive)?;
    let applied_exclusive = capture.exclusive_applied_flag();
    let show_cursor_flag = capture.show_cursor_flag();
    capture
        .set_exclusive(exclusive)
        .map_err(|error| anyhow::anyhow!(error.to_string()))?;
    // Key/button transitions must not be dropped, but an unbounded queue
    // would let a stalled peer consume all memory. A bounded reliable queue
    // applies backpressure only to the capture worker until the receiver is
    // closed; motion remains lossy in its separate bounded channel.
    let (priority_tx, priority_rx) = tokio::sync::mpsc::channel::<CapturedEvent>(256);
    let (motion_tx, motion_rx) = tokio::sync::mpsc::channel::<CapturedEvent>(256);
    let stop = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let thread_stop = stop.clone();
    let requested_exclusive = Arc::new(std::sync::atomic::AtomicBool::new(exclusive));
    let thread_exclusive = requested_exclusive.clone();
    let release = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let thread_release = release.clone();
    let state = Arc::new(std::sync::Mutex::new(CapturedState::default()));
    let thread_state = state.clone();
    let thread = std::thread::Builder::new()
        .name("thekvm-input-capture".into())
        .spawn(move || {
            // A capture backend can die mid-link (an X11 grab rejected
            // while a menu holds one, a torn-down hook thread, ...):
            // rebuild it with backoff instead of killing the child, so a
            // transient platform flake costs a beat, not the link. Event
            // ids stay monotonic across rebuilds (shared state), so
            // barriers never discard the resumed stream. Past a burst of
            // consecutive failures the backend is really gone: exit, so
            // the channels close and the child bails for a fresh redial.
            // This thread is the sender's front door: it spends its life
            // blocked in the backend's poll/read, so it can safely hold
            // the top scheduling slot (see kvm_platform::process). Under
            // CPU/memory pressure this is the difference between reading
            // the device now and reading it whenever the load permits.
            kvm_platform::process::raise_current_thread_priority();
            // Overflow accumulators: when the lossy motion channel is
            // full (drive task busy behind a send, machine loaded), the
            // old code DROPPED the delta — the remote cursor silently
            // fell behind the hand and then lurched to catch up, the
            // "glitchy after a couple of moves under load" feel. Deltas
            // now accumulate and merge into the next successful send, so
            // displacement is conserved under pressure exactly as it is
            // when idle. (dx, dy, event_id of the first overflowed event.)
            let mut pending_move: Option<(i32, i32, u64)> = None;
            let mut pending_wheel: Option<(i32, i32, u64)> = None;
            let mut backend = Some(capture);
            let mut failures = 0u32;
            let mut last_warn: Option<std::time::Instant> = None;
            'capture: loop {
                if thread_stop.load(std::sync::atomic::Ordering::Acquire) {
                    break 'capture;
                }
                // Suppression watchdog, capture-thread half (see
                // TASK_HEARTBEAT_MS): this plain OS thread survives a
                // wedged tokio drive task, and it OWNS the backend — so a
                // wedged task costs local input for 8s max, never forever.
                // A recovered task re-engages on its next transition; the
                // independent watchdog thread covers the rest.
                watchdog_release_if_task_wedged(&mut backend, &thread_exclusive);
                let Some(active) = backend.as_mut() else {
                    std::thread::sleep(std::time::Duration::from_millis(500));
                    match create_sender_capture(prefer_wayland, false) {
                        Ok(rebuilt) => {
                            backend = Some(rebuilt);
                            continue;
                        }
                        Err(error) => {
                            failures += 1;
                            tracing::debug!(%error, failures, "input capture rebuild failed");
                            if failures > 20 {
                                tracing::warn!(
                                    failures,
                                    "input capture backend keeps failing; stopping capture"
                                );
                                break 'capture;
                            }
                            continue;
                        }
                    }
                };
                let event =
                    match active.next_event(&thread_stop, &thread_exclusive, &thread_release) {
                        Ok(event) => {
                            failures = 0;
                            event
                        }
                        Err(error) => {
                            if thread_stop.load(std::sync::atomic::Ordering::Acquire) {
                                break 'capture;
                            }
                            failures += 1;
                            let due = last_warn.is_none_or(|when| {
                                when.elapsed() > std::time::Duration::from_secs(30)
                            });
                            if due {
                                last_warn = Some(std::time::Instant::now());
                                tracing::warn!(%error, failures, "input capture backend failed; rebuilding");
                            }
                            backend = None;
                            // A dying backend mid-pinch never emits
                            // PinchEnd: synthesize one so downstream
                            // per-session pinch holds (legacy synthetic
                            // Ctrl, native touch contacts) terminate
                            // instead of sticking past the rebuild.
                            // Best-effort and bounded — a wedged task is
                            // the loop-top watchdog's job, not this
                            // rebuild path's.
                            let end_id = thread_state
                                .lock()
                                .map(|mut state| state.next_event_id())
                                .unwrap_or(0);
                            if !capture_send_bounded(
                                &priority_tx,
                                CapturedEvent {
                                    event: InputEvent::PinchEnd,
                                    event_id: end_id,
                                },
                                &thread_stop,
                                &mut backend,
                                &thread_exclusive,
                            ) {
                                break 'capture;
                            }
                            if failures > 20 {
                                tracing::warn!(
                                    failures,
                                    "input capture backend keeps failing; stopping capture"
                                );
                                break 'capture;
                            }
                            std::thread::sleep(std::time::Duration::from_millis(500));
                            continue;
                        }
                    };
                // Pinch-to-zoom gestures ride the reliable priority channel
                // RAW (see `pinch_for_send`): the peer's capability is only
                // known downstream at the send sites (sessions, links), so
                // expansion-or-passthrough happens there — never here, where
                // one choice would be wrong for mixed-version topologies.
                // Unrecorded (gestures carry no capture hold-state), but
                // barrier-clocked like everything else. Bounded send (see
                // below): a wedged task must never park this thread — the
                // watchdog check above is what releases suppression then.
                if matches!(event, InputEvent::Pinch { .. } | InputEvent::PinchEnd) {
                    // Flush banked travel first (see the Key/Button arm):
                    // it predates this gesture in event_id order.
                    if let Some((px, py, pid)) = pending_wheel.take() {
                        let flush = CapturedEvent {
                            event: InputEvent::SmoothWheel { x: px, y: py },
                            event_id: pid,
                        };
                        match motion_tx.try_send(flush) {
                            Ok(()) => {}
                            Err(tokio::sync::mpsc::error::TrySendError::Full(back)) => {
                                if priority_tx.try_send(back).is_err() {
                                    pending_wheel = Some((px, py, pid));
                                }
                            }
                            Err(tokio::sync::mpsc::error::TrySendError::Closed(_)) => {
                                break 'capture;
                            }
                        }
                    }
                    if let Some((px, py, pid)) = pending_move.take() {
                        let flush = CapturedEvent {
                            event: InputEvent::MouseMove { dx: px, dy: py },
                            event_id: pid,
                        };
                        if motion_tx.try_send(flush).is_err() {
                            pending_move = Some((px, py, pid));
                        }
                    }
                    let event_id = thread_state
                        .lock()
                        .map(|mut state| state.next_event_id())
                        .unwrap_or(0);
                    let captured = CapturedEvent { event, event_id };
                    if !capture_send_bounded(
                        &priority_tx,
                        captured,
                        &thread_stop,
                        &mut backend,
                        &thread_exclusive,
                    ) {
                        break 'capture;
                    }
                    continue;
                }
                let captured = match thread_state.lock() {
                    Ok(mut state) => {
                        let Some(captured) = state.record(event) else {
                            // Deduped transitions only (held-button
                            // re-press, spurious release): key typematic
                            // repeats always pass record (see its docs —
                            // Windows renders hold-repeat from them).
                            continue;
                        };
                        captured
                    }
                    Err(_) => CapturedEvent { event, event_id: 0 },
                };
                // Never let a stalled network session block the OS hook or
                // evdev reader: key and button transitions stay reliable
                // within the bounded queue, but the wait is BOUNDED (20ms
                // retries) so a wedged task parks this thread in slices,
                // never forever — the watchdog above keeps releasing
                // suppression while it does. Motion stays lossy; WHEEL
                // overflows to the reliable queue instead of dying
                // silently (see below).
                if matches!(event, InputEvent::Key(_) | InputEvent::MouseButton { .. }) {
                    // Flush first: travel banked during a motion-channel
                    // stall predates this priority event (event_id order)
                    // and must not be overtaken by it — a click that jumps
                    // ahead of the motion that preceded it lands at the
                    // wrong position and breaks double-click distance.
                    // (This flush was previously unreachable dead code:
                    // every event kind continued past it.)
                    if let Some((px, py, pid)) = pending_wheel.take() {
                        let flush = CapturedEvent {
                            event: InputEvent::SmoothWheel { x: px, y: py },
                            event_id: pid,
                        };
                        match motion_tx.try_send(flush) {
                            Ok(()) => {}
                            Err(tokio::sync::mpsc::error::TrySendError::Full(back)) => {
                                if priority_tx.try_send(back).is_err() {
                                    pending_wheel = Some((px, py, pid));
                                }
                            }
                            Err(tokio::sync::mpsc::error::TrySendError::Closed(_)) => {
                                break 'capture;
                            }
                        }
                    }
                    if let Some((px, py, pid)) = pending_move.take() {
                        let flush = CapturedEvent {
                            event: InputEvent::MouseMove { dx: px, dy: py },
                            event_id: pid,
                        };
                        if motion_tx.try_send(flush).is_err() {
                            pending_move = Some((px, py, pid));
                        }
                    }
                    if !capture_send_bounded(
                        &priority_tx,
                        captured,
                        &thread_stop,
                        &mut backend,
                        &thread_exclusive,
                    ) {
                        break 'capture;
                    }
                    continue;
                }
                // Scroll shares the lossy motion channel — but a fast mouse
                // flood must never starve it there: a full motion queue
                // used to drop every wheel event queued behind motion, so
                // scrolling only worked when the mouse sat still (and
                // "scroll after a click" only worked because the click
                // rode the priority queue above). Overflow wheels to the
                // priority queue instead — NON-BLOCKING (try_send, drop
                // when that is full too): scroll stays ordered with keys
                // (Ctrl+wheel zoom needs it) and is never dropped by
                // motion floods, while a wheel flood can never queue
                // behind keys and lag them (the next wheel supersedes a
                // dropped one; a dropped keypress does not come back).
                // Pointer motion itself stays lossy — the next delta
                // supersedes a dropped one.
                // Smooth wheel: merge any overflowed travel (see the
                // accumulator note at the thread top) so a glide that
                // outruns a loaded drive task keeps its full distance
                // instead of shedding events.
                if let InputEvent::SmoothWheel { x, y } = captured.event {
                    let (mx, my) = match pending_wheel.take() {
                        Some((px, py, _)) => (px.saturating_add(x), py.saturating_add(y)),
                        None => (x, y),
                    };
                    let merged = CapturedEvent {
                        event: InputEvent::SmoothWheel { x: mx, y: my },
                        event_id: captured.event_id,
                    };
                    match motion_tx.try_send(merged) {
                        Ok(()) => {}
                        Err(tokio::sync::mpsc::error::TrySendError::Closed(_)) => {
                            break 'capture;
                        }
                        Err(tokio::sync::mpsc::error::TrySendError::Full(returned)) => {
                            // Park on the priority queue when it has room;
                            // if that is full too, accumulate instead of
                            // dropping the travel.
                            match priority_tx.try_send(returned) {
                                Ok(()) => {}
                                Err(tokio::sync::mpsc::error::TrySendError::Full(back))
                                | Err(tokio::sync::mpsc::error::TrySendError::Closed(back)) => {
                                    if let InputEvent::SmoothWheel { x: bx, y: by } = back.event {
                                        pending_wheel = Some((bx, by, back.event_id));
                                    }
                                }
                            }
                        }
                    }
                    continue;
                }
                if matches!(event, InputEvent::Wheel(_)) {
                    match motion_tx.try_send(captured) {
                        Ok(()) => {}
                        Err(tokio::sync::mpsc::error::TrySendError::Closed(_)) => {
                            break 'capture;
                        }
                        Err(tokio::sync::mpsc::error::TrySendError::Full(returned)) => {
                            // try_send never consumes on Full: park the
                            // event on the priority queue when it has room,
                            // else drop it (flood regime — superseded).
                            let _ = priority_tx.try_send(returned);
                        }
                    }
                    continue;
                }
                // Pointer motion: merge overflowed displacement (see the
                // accumulator note at the thread top) and, on a still-full
                // queue, accumulate rather than drop — the cursor must
                // never silently fall behind the hand under load.
                if let InputEvent::MouseMove { dx, dy } = captured.event {
                    let (mx, my) = match pending_move.take() {
                        Some((px, py, _)) => (px.saturating_add(dx), py.saturating_add(dy)),
                        None => (dx, dy),
                    };
                    let merged = CapturedEvent {
                        event: InputEvent::MouseMove { dx: mx, dy: my },
                        event_id: captured.event_id,
                    };
                    match motion_tx.try_send(merged) {
                        Ok(()) => {}
                        Err(tokio::sync::mpsc::error::TrySendError::Closed(_)) => {
                            break 'capture;
                        }
                        Err(tokio::sync::mpsc::error::TrySendError::Full(returned)) => {
                            if let InputEvent::MouseMove { dx: bx, dy: by } = returned.event {
                                pending_move = Some((bx, by, returned.event_id));
                            }
                        }
                    }
                    continue;
                }
                // Any other event: give accumulated wheel + move travel
                // their chance to flush first (room may have appeared),
                // then proceed. Wheel flushes FIRST (it is older travel
                // than the move accumulated after it).
                if let Some((px, py, pid)) = pending_wheel.take() {
                    let flush = CapturedEvent {
                        event: InputEvent::SmoothWheel { x: px, y: py },
                        event_id: pid,
                    };
                    match motion_tx.try_send(flush) {
                        Ok(()) => {}
                        Err(tokio::sync::mpsc::error::TrySendError::Full(back)) => {
                            if priority_tx.try_send(back).is_err() {
                                pending_wheel = Some((px, py, pid));
                            }
                        }
                        Err(tokio::sync::mpsc::error::TrySendError::Closed(_)) => {
                            break 'capture;
                        }
                    }
                }
                if let Some((px, py, pid)) = pending_move.take() {
                    let flush = CapturedEvent {
                        event: InputEvent::MouseMove { dx: px, dy: py },
                        event_id: pid,
                    };
                    if motion_tx.try_send(flush).is_err() {
                        pending_move = Some((px, py, pid));
                    }
                }
                if motion_tx.try_send(captured).is_err() && motion_tx.is_closed() {
                    break 'capture;
                }
            }
            // Capture is ending: last-chance flush of parked travel so a
            // glide tail never strands behind a dead queue.
            if let Some((px, py, pid)) = pending_wheel.take() {
                let flush = CapturedEvent {
                    event: InputEvent::SmoothWheel { x: px, y: py },
                    event_id: pid,
                };
                if motion_tx.try_send(flush).is_err() {
                    let _ = priority_tx.try_send(flush);
                }
            }
            if let Some((px, py, pid)) = pending_move.take() {
                let flush = CapturedEvent {
                    event: InputEvent::MouseMove { dx: px, dy: py },
                    event_id: pid,
                };
                let _ = motion_tx.try_send(flush);
            }
            if let Some(active) = backend.as_mut() {
                let _ = active.set_exclusive(false);
            }
        })
        .context("start capture thread")?;
    Ok((
        priority_rx,
        motion_rx,
        CaptureGuard {
            stop,
            exclusive: requested_exclusive,
            release,
            state,
            applied_exclusive,
            show_cursor: show_cursor_flag,
            join: Some(thread),
        },
    ))
}

#[cfg(any(target_os = "linux", target_os = "freebsd", target_os = "windows"))]
struct ClipboardAgent {
    changes: tokio::sync::mpsc::UnboundedReceiver<ClipboardChanged>,
    commands: std::sync::mpsc::Sender<ClipboardChanged>,
    stop: Arc<std::sync::atomic::AtomicBool>,
    join: Option<std::thread::JoinHandle<()>>,
}

#[cfg(not(any(target_os = "linux", target_os = "freebsd", target_os = "windows")))]
struct ClipboardAgent;

fn start_clipboard_agent(enabled: bool, max_bytes: u64) -> Option<ClipboardAgent> {
    if !enabled {
        return None;
    }

    #[cfg(any(target_os = "linux", target_os = "freebsd", target_os = "windows"))]
    {
        // Windows: arboard's Clipboard::new() always succeeds, so a
        // LocalSystem (Session 0) service got a forever-present but
        // session-blind agent — it polled the empty session-0 clipboard
        // and "applied" peer pastes invisibly there. Only run the agent
        // when this process actually lives in the active console
        // session; otherwise the UI relay (logged-in session) is the
        // sole clipboard owner, which is the correct election.
        #[cfg(target_os = "windows")]
        {
            use windows::Win32::System::RemoteDesktop::ProcessIdToSessionId;
            use windows::Win32::System::Threading::GetCurrentProcessId;
            let own_session = unsafe {
                let mut sid = 0u32;
                ProcessIdToSessionId(GetCurrentProcessId(), &mut sid).ok().map(|_| sid)
            };
            let console_session = crate::windows_helper::active_console_session_id().ok();
            if own_session.is_some() && own_session != console_session {
                tracing::debug!(
                    ?own_session,
                    ?console_session,
                    "clipboard agent disabled: not in the active console session (UI relay owns the clipboard)"
                );
                return None;
            }
        }
        let (change_tx, changes) = tokio::sync::mpsc::unbounded_channel();
        let (command_tx, command_rx) = std::sync::mpsc::channel::<ClipboardChanged>();
        let (init_tx, init_rx) = std::sync::mpsc::sync_channel::<Result<(), String>>(1);
        let stop = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let thread_stop = stop.clone();
        let clipboard_max_bytes = max_bytes;
        let join = std::thread::Builder::new()
            .name("thekvm-clipboard-agent".into())
            .spawn(move || {
                let mut clipboard = match kvm_platform::clipboard::SystemClipboard::create() {
                    Ok(clipboard) => {
                        let _ = init_tx.send(Ok(()));
                        clipboard
                    }
                    Err(error) => {
                        let message = error.to_string();
                        let _ = init_tx.send(Err(message.clone()));
                        tracing::debug!(error = %message, "normal-session clipboard synchronization unavailable");
                        return;
                    }
                };
                // Best-effort OS change feed (see the loop below): a dead
                // feed only costs the old poll latency, never the sync.
                let watcher = match kvm_platform::clipboard::ClipboardWatcher::create() {
                    Ok(watcher) => {
                        tracing::debug!("clipboard change events armed");
                        Some(watcher)
                    }
                    Err(error) => {
                        tracing::debug!(%error, "clipboard change events unavailable; using timed poll");
                        None
                    }
                };
                // Establish the CB-01 baseline NOW instead of on the first loop
                // tick. Otherwise the first user copy after the daemon starts
                // was treated as "pre-existing clipboard" and swallowed,
                // forcing a second copy before anything reached the peer.
                let _ = clipboard.poll_user_text(false);
                let _ = clipboard.poll_user_files(false);
                let _ = clipboard.poll_user_image(false);
                // An empty clipboard must still count as seen, or the first
                // real copy is treated as the pre-existing baseline.
                clipboard.mark_baseline();
                // Image polls copy megabytes per call: gated to ownership
                // changes or a short cadence (see the loop), never per tick.
                let mut last_image_poll: Option<std::time::Instant> = None;
                let mut last_text_poll = std::time::Instant::now();
                let mut first_pass = true;
                while !thread_stop.load(std::sync::atomic::Ordering::Acquire) {
                    while let Ok(change) = command_rx.try_recv() {
                        match change {
                            ClipboardChanged::Text(text) => {
                                if let Err(error) = clipboard.set_text(text) {
                                    tracing::debug!(%error, "cannot apply remote clipboard text");
                                }
                            }
                            ClipboardChanged::Image(paste) => {
                                use base64::Engine as _;
                                let applied = base64::engine::general_purpose::STANDARD
                                    .decode(paste.png_base64.as_bytes())
                                    .map_err(|error| {
                                        kvm_platform::PlatformError::Clipboard(format!(
                                            "decode peer clipboard image: {error}"
                                        ))
                                    })
                                    .and_then(|png| {
                                        kvm_platform::clipboard::decode_image_png(&png)
                                    })
                                    .and_then(|(width, height, rgba)| {
                                        clipboard.set_image_data(width, height, rgba)
                                    });
                                if let Err(error) = applied {
                                    tracing::debug!(%error, "cannot apply remote clipboard image");
                                }
                            }
                            ClipboardChanged::ApplyFiles(paths) => {
                                if let Err(error) = clipboard.set_files(&paths) {
                                    tracing::debug!(%error, "cannot apply remote clipboard files");
                                }
                            }
                            ClipboardChanged::Files(_) | ClipboardChanged::FilesOverLimit { .. } => {
                                // Outbound-only changes never arrive here.
                            }
                        }
                    }
                    // Deep-OS change events: the OS wakes this loop the
                    // moment the user copies (XFixes on X11,
                    // WM_CLIPBOARDUPDATE on Windows), so a copy races the
                    // next drive handoff by milliseconds, not a 250ms poll
                    // quantum. When the OS event watcher is active, skip
                    // polling X11/Win32 clipboard contents on timeouts so
                    // idle CPU and X11 selection traffic stay at zero.
                    // The OS change feed is opportunistic. Sessions where
                    // it never fires used to leave this loop parked forever
                    // and no local copy ever reached a peer. Always keep a
                    // short timed fallback; the platform handle dedups.
                    let notice = if first_pass {
                        first_pass = false;
                        false
                    } else {
                        let notified = match &watcher {
                            Some(watch) => watch.wait_notice(Duration::from_millis(60)),
                            None => {
                                std::thread::sleep(Duration::from_millis(60));
                                false
                            }
                        };
                        let timed = last_text_poll.elapsed() >= Duration::from_millis(100);
                        if !notified && !timed {
                            continue;
                        }
                        if timed {
                            last_text_poll = std::time::Instant::now();
                        }
                        notified
                    };
                    match clipboard.poll_user_text(notice) {
                        Ok(Some(text)) => {
                            if !text.is_empty() {
                                // Linux file managers answer UTF8_STRING
                                // reads with the URI list for a file copy,
                                // so text-before-files used to ship the
                                // peer the URI string as a text paste
                                // first — and when the files leg then
                                // failed or lagged, URI text was the final
                                // clipboard state ("paste gives a path").
                                // If this text decodes to existing paths,
                                // suppress it: the files poll below emits
                                // the real file list for this same copy.
                                // Folders count too: they don't transfer
                                // as files, but leaking their URI text to
                                // the peer as a paste is strictly worse.
                                let uri_paths = kvm_platform::clipboard::uri_list_paths(&text);
                                let is_file_list = !uri_paths.is_empty()
                                    && uri_paths.iter().all(|path| path.exists());
                                if is_file_list {
                                    tracing::debug!(
                                        files = uri_paths.len(),
                                        "clipboard text is a file URI list; suppressing text leg, files leg follows"
                                    );
                                } else {
                                    let _ = change_tx.send(ClipboardChanged::Text(text));
                                }
                            }
                        }
                        Ok(None) => {}
                        Err(error) => {
                            tracing::debug!(%error, "cannot poll system clipboard");
                        }
                    }
                    // File lists are polled on notices (and on the timed
                    // fallback): the X11 conversion round-trip is
                    // per-notice, never per tick.
                    let mut files_emitted = false;
                    if notice
                        || last_image_poll.is_none_or(|when: std::time::Instant| {
                            when.elapsed() >= Duration::from_millis(600)
                        })
                    {
                        match clipboard.poll_user_files(notice) {
                            Ok(Some(paths)) => {
                                let total =
                                    kvm_platform::clipboard::file_list_total_bytes(&paths);
                                if total > clipboard_max_bytes {
                                    files_emitted = true;
                                    // CB-05: never transfer, never replace
                                    // the peer clipboard; the drive loop
                                    // raises the not-too-big notification.
                                    let _ = change_tx.send(ClipboardChanged::FilesOverLimit {
                                        total_bytes: total,
                                        limit_bytes: clipboard_max_bytes,
                                    });
                                } else {
                                    match kvm_platform::clipboard::load_file_list(&paths) {
                                        Ok(files) if files.len() > 64 => {
                                            // The wire header rejects >64 files
                                            // and a send error tears the whole
                                            // episode down. Drop loudly instead.
                                            tracing::warn!(
                                                files = files.len(),
                                                "file clipboard over 64 entries; not offered"
                                            );
                                        }
                                        Ok(files) => {
                                            files_emitted = true;
                                            let _ = change_tx.send(ClipboardChanged::Files(files));
                                        }
                                        Err(error) => {
                                            tracing::debug!(%error, "cannot load copied files");
                                        }
                                    }
                                }
                            }
                            Ok(None) => {}
                            Err(error) => {
                                tracing::debug!(%error, "cannot poll system file clipboard");
                            }
                        }
                    }
                    // Image polling is gated, not per-tick: reading pixels
                    // copies megabytes per call, so it runs on an ownership
                    // change or a short cadence — never in the hot text path.
                    let image_due = last_image_poll
                        .is_none_or(|when: std::time::Instant| when.elapsed() >= Duration::from_millis(800));
                    if notice || image_due {
                        last_image_poll = Some(std::time::Instant::now());
                        // Flavour race: a file copy an image-capable source
                        // (image file) can also read as pixels. The files
                        // leg already won this tick — consume the image
                        // sighting silently so the peer keeps the files.
                        if files_emitted {
                            let _ = clipboard.poll_user_image(notice);
                        } else {
                        match clipboard.poll_user_image(notice) {
                            Ok(Some((width, height, rgba))) => {
                                let encoded = kvm_platform::clipboard::encode_image_png(
                                    width, height, &rgba,
                                )
                                .map(|png| {
                                    use base64::Engine as _;
                                    base64::engine::general_purpose::STANDARD.encode(&png)
                                });
                                match encoded {
                                    Ok(png_base64) => {
                                        let _ = change_tx.send(ClipboardChanged::Image(
                                            ImagePaste {
                                                png_base64,
                                                width: width as u32,
                                                height: height as u32,
                                            },
                                        ));
                                    }
                                    Err(error) => {
                                        tracing::debug!(%error, "cannot encode clipboard image");
                                    }
                                }
                            }
                            Ok(None) => {}
                            Err(error) => {
                                tracing::debug!(%error, "cannot poll system clipboard image");
                            }
                        }
                        }
                    }
                }
            })
            .ok()?;
        match init_rx.recv() {
            Ok(Ok(())) => {}
            Ok(Err(error)) => {
                tracing::debug!(%error, "normal-session clipboard synchronization unavailable");
                let _ = join.join();
                return None;
            }
            Err(_) => {
                let _ = join.join();
                return None;
            }
        }
        Some(ClipboardAgent {
            changes,
            commands: command_tx,
            stop,
            join: Some(join),
        })
    }

    #[cfg(not(any(target_os = "linux", target_os = "freebsd", target_os = "windows")))]
    {
        let _ = enabled;
        None
    }
}

impl ClipboardAgent {
    async fn recv(&mut self) -> Option<ClipboardChanged> {
        self.changes.recv().await
    }

    fn apply_text(&self, text: String) -> Result<()> {
        self.commands
            .send(ClipboardChanged::Text(text))
            .map_err(|error| anyhow::anyhow!("clipboard agent stopped: {error}"))
    }

    fn apply_image(&self, paste: ImagePaste) -> Result<()> {
        self.commands
            .send(ClipboardChanged::Image(paste))
            .map_err(|error| anyhow::anyhow!("clipboard agent stopped: {error}"))
    }

    fn apply_files(&self, paths: Vec<std::path::PathBuf>) -> Result<()> {
        self.commands
            .send(ClipboardChanged::ApplyFiles(paths))
            .map_err(|error| anyhow::anyhow!("clipboard agent stopped: {error}"))
    }
}

#[cfg(not(any(target_os = "linux", target_os = "freebsd", target_os = "windows")))]
impl ClipboardAgent {
    async fn recv(&mut self) -> Option<ClipboardChanged> {
        std::future::pending().await
    }

    fn apply_text(&self, _text: String) -> Result<()> {
        Ok(())
    }

    fn apply_image(&self, _paste: ImagePaste) -> Result<()> {
        Ok(())
    }

    fn apply_files(&self, _paths: Vec<std::path::PathBuf>) -> Result<()> {
        Ok(())
    }
}

impl Drop for ClipboardAgent {
    fn drop(&mut self) {
        #[cfg(any(target_os = "linux", target_os = "freebsd", target_os = "windows"))]
        {
            self.stop.store(true, std::sync::atomic::Ordering::Release);
            if let Some(join) = self.join.take() {
                let _ = join.join();
            }
        }
    }
}

async fn receive_clipboard(
    clipboard: &mut Option<ClipboardAgent>,
    enabled: bool,
) -> Option<ClipboardChanged> {
    if !enabled {
        return std::future::pending().await;
    }
    let agent = clipboard.as_mut()?;
    agent.recv().await
}

/// Apply one fully-received paste (single-shot or assembled) to the
/// local clipboard. Shared by the connect drive loop and the serve loop
/// so both directions behave identically. Always stashes to the UI
/// relay too: a session agent applies it directly where one exists,
/// and the logged-in UI takes it where headless (the service case) —
/// the UI's equality check makes a double landing a no-op.
fn apply_inbound_clipboard(
    clipboard: &Option<ClipboardAgent>,
    latest_clipboard: &mut Option<String>,
    session_remote_revision: &mut u64,
    revision: u64,
    text: String,
) -> Result<()> {
    if !clipboard_revision_advance(revision) {
        return Ok(());
    }
    *session_remote_revision = revision;
    if let Some(agent) = clipboard.as_ref() {
        if let Err(error) = agent.apply_text(text.clone()) {
            tracing::debug!(%error, "clipboard agent apply failed; UI relay carries the paste");
        }
    }
    stash_inbound_clipboard(
        revision,
        kvm_protocol::control::ClipboardKind::Text,
        &text,
        0,
        0,
    );
    *latest_clipboard = Some(text);
    Ok(())
}

/// Image half of [`apply_inbound_clipboard`]: same agent-then-relay
/// rule, same revision bookkeeping, plus the latest-image slot that
/// seeds the next episode open (copy-then-cross for screenshots).
fn apply_inbound_clipboard_image(
    clipboard: &Option<ClipboardAgent>,
    latest_image: &mut Option<ImagePaste>,
    session_remote_revision: &mut u64,
    revision: u64,
    paste: ImagePaste,
) -> Result<()> {
    if !clipboard_revision_advance(revision) {
        return Ok(());
    }
    *session_remote_revision = revision;
    if let Some(agent) = clipboard.as_ref() {
        if let Err(error) = agent.apply_image(paste.clone()) {
            tracing::debug!(%error, "clipboard image agent apply failed; UI relay carries the paste");
        }
    }
    stash_inbound_clipboard(
        revision,
        kvm_protocol::control::ClipboardKind::ImagePng,
        &paste.png_base64,
        paste.width,
        paste.height,
    );
    *latest_image = Some(paste);
    Ok(())
}

/// Wire-sized clipboard pieces: chunks stay inside the 64KB framing with
/// JSON overhead to spare (matches MAX_CLIPBOARD_TEXT_BYTES, the
/// single-shot ceiling).
const CLIPBOARD_CHUNK_BYTES: usize = 48 * 1024;

/// Split pasted text into wire-sized chunks on UTF-8 char boundaries.
/// Pure for tests.
fn split_clipboard_chunks(text: &str) -> Vec<&str> {
    if text.len() <= CLIPBOARD_CHUNK_BYTES {
        return vec![text];
    }
    let mut chunks = Vec::new();
    let mut start = 0;
    while start < text.len() {
        let mut end = (start + CLIPBOARD_CHUNK_BYTES).min(text.len());
        while !text.is_char_boundary(end) {
            end -= 1;
        }
        chunks.push(&text[start..end]);
        start = end;
    }
    chunks
}

/// Send one locally-observed clipboard change on the live episode
/// stream (text or image), enforcing the per-link cap.
///
/// Ok(None): over the cap — stays local, never half-sent. Ok(Some):
/// sent, carrying the adopted revision and the change back for the
/// caller to stash as latest. Err: the caller tears its own loop down
/// (every loop tears down differently — drive parks, serve breaks),
/// so this only sends.
async fn send_clipboard_change(
    send: &mut quinn::SendStream,
    revision: u64,
    change: ClipboardChanged,
    max_bytes: u64,
) -> Result<Option<(u64, ClipboardChanged)>> {
    let bytes = match &change {
        ClipboardChanged::Text(text) => text.len() as u64,
        ClipboardChanged::Image(paste) => paste.png_base64.len() as u64,
        ClipboardChanged::Files(files) => files.iter().map(|(_, bytes)| bytes.len() as u64).sum(),
        ClipboardChanged::ApplyFiles(_) | ClipboardChanged::FilesOverLimit { .. } => {
            // Apply-only and notify-only changes never touch the wire.
            return Ok(None);
        }
    };
    if bytes > max_bytes {
        tracing::debug!(bytes, "skipping oversized clipboard paste");
        return Ok(None);
    }
    let revision = next_clipboard_version(revision);
    match change {
        ClipboardChanged::Text(text) => {
            send_clipboard_text(send, revision, text.clone()).await?;
            Ok(Some((revision, ClipboardChanged::Text(text))))
        }
        ClipboardChanged::Image(paste) => {
            send_clipboard_image(send, revision, paste.clone()).await?;
            Ok(Some((revision, ClipboardChanged::Image(paste))))
        }
        ClipboardChanged::Files(files) => {
            if files.is_empty() {
                // Never put a `files: 0` header on the wire: validation
                // rejects it and the caller would tear the episode down.
                return Ok(None);
            }
            send_clipboard_files(send, revision, &files).await?;
            Ok(Some((revision, ClipboardChanged::Files(files))))
        }
        // Return early above; never reached.
        ClipboardChanged::ApplyFiles(_) | ClipboardChanged::FilesOverLimit { .. } => Ok(None),
    }
}

/// Send one clipboard update: single-shot for small pastes, a
/// Start/Chunk/End stream for large ones (same revision throughout, so
/// the receiver attributes every chunk). The caller enforces the
/// configured per-link cap before calling; the wire validator enforces
/// the absolute ceilings on both ends.
async fn send_clipboard_text(
    send: &mut quinn::SendStream,
    revision: u64,
    text: String,
) -> Result<()> {
    // Bounded (2s, freeze-proofing): an unbounded paste write pends
    // forever on a half-dead association and stalls the drive loop with
    // suppression held. Callers already tear the episode down on Err,
    // so a timeout just hurries that along instead of freezing input.
    tokio::time::timeout(
        Duration::from_secs(2),
        send_clipboard_text_inner(send, revision, text),
    )
    .await
    .map_err(|_| anyhow::anyhow!("clipboard send stalled"))??;
    Ok(())
}

async fn send_clipboard_text_inner(
    send: &mut quinn::SendStream,
    revision: u64,
    text: String,
) -> Result<()> {
    if text.len() <= kvm_protocol::wire::MAX_CLIPBOARD_TEXT_BYTES {
        write_frame(send, &WireMessage::ClipboardText { revision, text }).await?;
        return Ok(());
    }
    let chunks = split_clipboard_chunks(&text);
    write_frame(
        send,
        &WireMessage::ClipboardStart {
            revision,
            total_bytes: text.len() as u64,
            chunks: chunks.len() as u32,
        },
    )
    .await?;
    for (index, data) in chunks.into_iter().enumerate() {
        write_frame(
            send,
            &WireMessage::ClipboardChunk {
                revision,
                index: index as u32,
                data: data.to_owned(),
            },
        )
        .await?;
    }
    write_frame(send, &WireMessage::ClipboardEnd { revision }).await?;
    Ok(())
}

/// Send one file-list paste: FilesStart, then one FileStart/Chunk/End
/// per file (base64 chunks like the image path), then FilesEnd with the
/// count the receiver recompares. A file list is one multi-frame message
/// on the shared control stream, so the bound must scale with the bytes:
/// a flat 2s abort turned a legitimate multi-MB copy into a torn-down
/// episode. Budget ~1 MB/s plus a fixed margin, capped at three minutes.
async fn send_clipboard_files(
    send: &mut quinn::SendStream,
    revision: u64,
    files: &[(String, Vec<u8>)],
) -> Result<()> {
    let total_bytes: u64 = files.iter().map(|(_, bytes)| bytes.len() as u64).sum();
    let budget = Duration::from_secs(10)
        .saturating_add(Duration::from_millis(total_bytes / 1_000))
        .min(Duration::from_secs(180));
    tokio::time::timeout(budget, send_clipboard_files_inner(send, revision, files))
        .await
        .map_err(|_| anyhow::anyhow!("clipboard files send stalled"))??;
    Ok(())
}

async fn send_clipboard_files_inner(
    send: &mut quinn::SendStream,
    revision: u64,
    files: &[(String, Vec<u8>)],
) -> Result<()> {
    use base64::Engine as _;
    let total_bytes: u64 = files.iter().map(|(_, bytes)| bytes.len() as u64).sum();
    write_frame(
        send,
        &WireMessage::ClipboardFilesStart {
            revision,
            total_bytes,
            files: files.len() as u32,
        },
    )
    .await?;
    for (name, bytes) in files {
        let encoded = base64::engine::general_purpose::STANDARD.encode(bytes);
        let chunks = split_base64_chunks(&encoded);
        write_frame(
            send,
            &WireMessage::ClipboardFileStart {
                revision,
                name: sanitize_file_name(name),
                total_bytes: bytes.len() as u64,
                chunks: chunks.len() as u32,
            },
        )
        .await?;
        for (index, data) in chunks.into_iter().enumerate() {
            write_frame(
                send,
                &WireMessage::ClipboardFileChunk {
                    revision,
                    index: index as u32,
                    data: data.to_owned(),
                },
            )
            .await?;
        }
        write_frame(send, &WireMessage::ClipboardFileEnd { revision }).await?;
    }
    write_frame(
        send,
        &WireMessage::ClipboardFilesEnd {
            revision,
            files: files.len() as u32,
        },
    )
    .await?;
    Ok(())
}

/// Apply a fully received peer file list: stash the bytes for the
/// copy-then-cross initial and publish the staged paths as a file-list
/// clipboard via the agent (CB-04). Ordering is the caller's revision
/// check; this only runs after a count-exact FilesEnd.
fn apply_inbound_clipboard_files(
    clipboard: &Option<ClipboardAgent>,
    latest_files: &mut Option<Vec<(String, Vec<u8>)>>,
    revision: u64,
    staged: &[std::path::PathBuf],
) -> Result<bool> {
    if !clipboard_revision_advance(revision) {
        // Stale: applied=false so callers must NOT stash `latest_files`
        // (still holding the previous list) under this revision —
        // doing so re-applied old files over newer content.
        return Ok(false);
    }
    let mut files = Vec::with_capacity(staged.len());
    for path in staged {
        let bytes = std::fs::read(path)
            .map_err(|error| anyhow::anyhow!("read staged file {}: {error}", path.display()))?;
        let name = path
            .file_name()
            .and_then(|name| name.to_str())
            .unwrap_or("file")
            .to_owned();
        files.push((name, bytes));
    }
    *latest_files = Some(files);
    if let Some(agent) = clipboard {
        agent.apply_files(staged.to_vec())?;
    }
    let _ = revision;
    Ok(true)
}

/// Split base64 into wire-sized chunks. Base64 is ASCII, so any split
/// point is safe — no char-boundary walk like the text path. Pure for
/// tests.
fn split_base64_chunks(encoded: &str) -> Vec<&str> {
    if encoded.len() <= CLIPBOARD_CHUNK_BYTES {
        return vec![encoded];
    }
    let bytes = encoded.as_bytes();
    let mut chunks = Vec::new();
    let mut start = 0;
    while start < bytes.len() {
        let end = (start + CLIPBOARD_CHUNK_BYTES).min(bytes.len());
        chunks.push(&encoded[start..end]);
        start = end;
    }
    chunks
}

/// Send the last known clipboard state when a fresh episode opens
/// (copy-then-cross: the copy happened while nobody was driven).
/// Text first, then image, so the final OS state on the peer matches
/// the final local state. Over-cap pastes stay local, never half-sent.
/// Signature of the last `ClipboardInitial` actually sent. Every handoff
/// used to re-send the current clipboard with a fresh revision, so the
/// peer re-applied stale text/files every time the mouse crossed (and
/// overwrote anything newer it had). Send only when the content changed.
static LAST_INITIAL_CLIPBOARD_SIG: std::sync::atomic::AtomicU64 =
    std::sync::atomic::AtomicU64::new(0);

/// Memoized initial-clipboard signature: crossings hash the WHOLE
/// payload to answer "unchanged since last send?" — multi-MB SipHash
/// inline in the handoff path, on every crossing, even when nothing
/// changed. The cache keys on the payload allocations' identities and
/// keeps a clone of the hashed payload alive, so a freed address can
/// never be recycled into a false hit. Identical content at a new
/// allocation simply rehashes (correct, just uncached).
fn clipboard_initial_signature_cached(initial: &ClipboardInitial) -> u64 {
    fn key_of(initial: &ClipboardInitial) -> (usize, usize, usize) {
        (
            initial
                .text
                .as_ref()
                .map(|s| s.as_ptr() as usize)
                .unwrap_or(0),
            initial
                .image
                .as_ref()
                .map(|i| i.png_base64.as_ptr() as usize)
                .unwrap_or(0),
            initial
                .files
                .as_ref()
                .map(|v| v.as_ptr() as usize)
                .unwrap_or(0),
        )
    }
    static CACHE: std::sync::OnceLock<
        std::sync::Mutex<Option<((usize, usize, usize), u64, ClipboardInitial)>>,
    > = std::sync::OnceLock::new();
    let key = key_of(initial);
    let slot = CACHE.get_or_init(|| std::sync::Mutex::new(None));
    if let Ok(guard) = slot.lock() {
        if let Some((cached_key, signature, _held)) = guard.as_ref() {
            if *cached_key == key {
                return *signature;
            }
        }
    }
    let signature = clipboard_initial_signature(initial);
    if let Ok(mut guard) = slot.lock() {
        *guard = Some((key, signature, initial.clone()));
    }
    signature
}

fn clipboard_initial_signature(initial: &ClipboardInitial) -> u64 {
    use std::hash::{Hash, Hasher};
    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    initial.text.hash(&mut hasher);
    if let Some(image) = initial.image.as_ref() {
        image.png_base64.hash(&mut hasher);
        image.width.hash(&mut hasher);
        image.height.hash(&mut hasher);
    }
    if let Some(files) = initial.files.as_ref() {
        for (name, bytes) in files {
            name.hash(&mut hasher);
            bytes.hash(&mut hasher);
        }
    }
    hasher.finish()
}

async fn send_initial_clipboard(
    send: &mut quinn::SendStream,
    initial: &ClipboardInitial,
    clipboard_revision: &mut u64,
    clipboard_max_bytes: u64,
) -> Result<()> {
    let signature = clipboard_initial_signature_cached(initial);
    if signature == LAST_INITIAL_CLIPBOARD_SIG.load(std::sync::atomic::Ordering::Relaxed) {
        // Copy-then-cross with unchanged content: the peer already has
        // this exact state. Re-stamping it overwrote newer remote
        // clipboard content on every mouse crossing.
        return Ok(());
    }
    if let Some(text) = initial.text.as_ref() {
        if (text.len() as u64) <= clipboard_max_bytes {
            *clipboard_revision = next_clipboard_version(*clipboard_revision);
            send_clipboard_text(send, *clipboard_revision, text.clone()).await?;
        } else {
            tracing::debug!(
                bytes = text.len(),
                "skipping oversized initial clipboard text"
            );
        }
    }
    if let Some(paste) = initial.image.as_ref() {
        if (paste.png_base64.len() as u64) <= clipboard_max_bytes {
            *clipboard_revision = next_clipboard_version(*clipboard_revision);
            send_clipboard_image(send, *clipboard_revision, paste.clone()).await?;
        } else {
            tracing::debug!(
                bytes = paste.png_base64.len(),
                "skipping oversized initial clipboard image"
            );
        }
    }
    if let Some(files) = initial.files.as_ref() {
        let total: u64 = files.iter().map(|(_, bytes)| bytes.len() as u64).sum();
        if total <= clipboard_max_bytes && !files.is_empty() {
            *clipboard_revision = next_clipboard_version(*clipboard_revision);
            send_clipboard_files(send, *clipboard_revision, files).await?;
        } else {
            tracing::debug!(bytes = total, "skipping oversized initial clipboard files");
        }
    }
    LAST_INITIAL_CLIPBOARD_SIG.store(signature, std::sync::atomic::Ordering::Relaxed);
    Ok(())
}

/// Send one image paste: single-shot for small screenshots, an
/// ImageStart/Chunk/End stream for large ones (same revision
/// throughout). Same 2s freeze-proof bound as the text path.
async fn send_clipboard_image(
    send: &mut quinn::SendStream,
    revision: u64,
    paste: ImagePaste,
) -> Result<()> {
    tokio::time::timeout(
        Duration::from_secs(2),
        send_clipboard_image_inner(send, revision, paste),
    )
    .await
    .map_err(|_| anyhow::anyhow!("clipboard image send stalled"))??;
    Ok(())
}

async fn send_clipboard_image_inner(
    send: &mut quinn::SendStream,
    revision: u64,
    paste: ImagePaste,
) -> Result<()> {
    let ImagePaste {
        png_base64,
        width,
        height,
    } = paste;
    if png_base64.len() <= kvm_protocol::wire::MAX_CLIPBOARD_TEXT_BYTES {
        write_frame(
            send,
            &WireMessage::ClipboardImage {
                revision,
                width,
                height,
                png_base64,
            },
        )
        .await?;
        return Ok(());
    }
    let chunks = split_base64_chunks(&png_base64);
    write_frame(
        send,
        &WireMessage::ClipboardImageStart {
            revision,
            total_bytes: png_base64.len() as u64,
            chunks: chunks.len() as u32,
            width,
            height,
        },
    )
    .await?;
    for (index, data) in chunks.into_iter().enumerate() {
        write_frame(
            send,
            &WireMessage::ClipboardImageChunk {
                revision,
                index: index as u32,
                data: data.to_owned(),
            },
        )
        .await?;
    }
    write_frame(send, &WireMessage::ClipboardImageEnd { revision }).await?;
    Ok(())
}

/// Receiver-side assembly of one chunked paste. The buffer can never
/// exceed the configured cap (Start over cap is refused before the first
/// chunk, and every chunk is checked against the declared total), so a
/// hostile peer cannot force unbounded buffering.
#[derive(Default)]
struct ClipboardAssembly {
    revision: u64,
    total_bytes: u64,
    expected_chunks: u32,
    next_index: u32,
    received_bytes: u64,
    buffer: String,
}

enum ClipboardFeed {
    /// Not part of a transfer, over cap, or a mismatch (assembly reset):
    /// nothing buffered.
    Dropped,
    /// Chunk buffered, transfer still open.
    Pending,
    /// Transfer complete and byte-exact: apply this text.
    Ready(String),
}

impl ClipboardAssembly {
    /// Open a chunked paste. Anything over the per-link cap (or empty,
    /// or chunkless) is refused before the first chunk arrives.
    fn feed_start(
        &mut self,
        revision: u64,
        total_bytes: u64,
        chunks: u32,
        max_bytes: u64,
    ) -> ClipboardFeed {
        *self = Self::default();
        if total_bytes == 0 || total_bytes > max_bytes || chunks == 0 {
            return ClipboardFeed::Dropped;
        }
        self.revision = revision;
        self.total_bytes = total_bytes;
        self.expected_chunks = chunks;
        ClipboardFeed::Pending
    }

    /// Append one chunk. Anything out of order, over the declared total,
    /// or for another revision aborts the whole transfer (the sender
    /// retries from Start on its next change, like any new paste).
    fn feed_chunk(&mut self, revision: u64, index: u32, data: &str) -> ClipboardFeed {
        if revision != self.revision
            || self.expected_chunks == 0
            || index != self.next_index
            || self.received_bytes + data.len() as u64 > self.total_bytes
        {
            *self = Self::default();
            return ClipboardFeed::Dropped;
        }
        self.buffer.push_str(data);
        self.received_bytes += data.len() as u64;
        self.next_index += 1;
        ClipboardFeed::Pending
    }

    /// Close a chunked paste. Applies only when the revision matches an
    /// open assembly, every expected chunk arrived, and the received
    /// bytes equal the declared total (truncation fails closed).
    fn feed_end(&mut self, revision: u64) -> ClipboardFeed {
        if revision != self.revision
            || self.expected_chunks == 0
            || self.next_index != self.expected_chunks
            || self.received_bytes != self.total_bytes
        {
            *self = Self::default();
            return ClipboardFeed::Dropped;
        }
        let text = std::mem::take(&mut self.buffer);
        *self = Self::default();
        ClipboardFeed::Ready(text)
    }
}

/// One fully-observed local image paste: PNG bytes as base64 plus the
/// decoded dimensions (the UI sizes the paste from these without
/// decoding first).
#[derive(Debug, Clone)]
struct ImagePaste {
    png_base64: String,
    width: u32,
    height: u32,
}

/// Relay payload for a file paste (ClipboardKind::Files): JSON
/// `{"files":[{"name","b64"}]}`. Parses back on the far side.
fn relay_files_json(files: &[(String, Vec<u8>)]) -> String {
    use base64::Engine as _;
    let entries: Vec<String> = files
        .iter()
        .map(|(name, bytes)| {
            format!(
                "{{\"name\":{},\"b64\":{}}}",
                serde_json::to_string(name).unwrap_or_else(|_| "\"file\"".into()),
                serde_json::to_string(&base64::engine::general_purpose::STANDARD.encode(bytes))
                    .unwrap_or_else(|_| "\"\"".into())
            )
        })
        .collect();
    format!("{{\"files\":[{}]}}", entries.join(","))
}

fn parse_relay_files(payload: &str) -> Option<Vec<(String, Vec<u8>)>> {
    use base64::Engine as _;
    let value: serde_json::Value = serde_json::from_str(payload).ok()?;
    let list = value.get("files")?.as_array()?;
    let mut files = Vec::with_capacity(list.len());
    for entry in list {
        let name = entry.get("name")?.as_str()?.to_owned();
        let b64 = entry.get("b64")?.as_str()?;
        let bytes = base64::engine::general_purpose::STANDARD
            .decode(b64.as_bytes())
            .ok()?;
        files.push((name, bytes));
    }
    Some(files)
}

/// One locally-observed clipboard change, text or image or files. The agent
/// thread owns OS touch and reports these; the drive loop forwards
/// them on the live episode (or stashes them for the next open).
#[derive(Debug, Clone)]
enum ClipboardChanged {
    Text(String),
    Image(ImagePaste),
    /// A file copy under the link cap, bytes loaded (CB-04). The agent
    /// loads them only after the aggregate stat is under the cap.
    Files(Vec<(String, Vec<u8>)>),
    /// Apply-only directive for the agent thread: publish these already-
    /// staged paths as the OS file-list clipboard (CB-04 paste). Never
    /// sent on the wire (see `send_clipboard_change`).
    ApplyFiles(Vec<std::path::PathBuf>),
    /// A file copy over the configured limit: nothing transfers and the
    /// peer clipboard is untouched; the drive loop raises the CB-05
    /// notification on the copying machine with the limit.
    FilesOverLimit {
        total_bytes: u64,
        limit_bytes: u64,
    },
}

/// The last known clipboard state in both flavors, sent as the initial
/// paste when a fresh episode opens (copy-then-cross: the copy happened
/// while nobody was driven, so no live episode carried it).
#[derive(Debug, Clone, Default)]
struct ClipboardInitial {
    text: Option<String>,
    image: Option<ImagePaste>,
    /// Last observed file copy (CB-04): resent on episode open exactly
    /// like the text/image initial, so copy-then-cross delivers it.
    files: Option<Vec<(String, Vec<u8>)>>,
}

/// Receiver-side assembly of one chunked IMAGE paste. Mirrors
/// ClipboardAssembly exactly (same caps, same fail-closed rules); the
/// buffer holds base64 (ASCII, so any split point is safe) and decodes
/// once, at End, in the applier.
#[derive(Default)]
struct ImageAssembly {
    revision: u64,
    total_bytes: u64,
    expected_chunks: u32,
    next_index: u32,
    received_bytes: u64,
    buffer: String,
    width: u32,
    height: u32,
}

enum ImageFeed {
    /// Not part of a transfer, over cap, or a mismatch (assembly reset):
    /// nothing buffered.
    Dropped,
    /// Chunk buffered, transfer still open.
    Pending,
    /// Transfer complete and byte-exact: apply this base64 image.
    Ready(ImagePaste),
}

impl ImageAssembly {
    /// Open a chunked image paste. Same refusal rules as the text
    /// header, plus sane dimensions (they size the UI-side decode).
    fn feed_start(
        &mut self,
        revision: u64,
        total_bytes: u64,
        chunks: u32,
        width: u32,
        height: u32,
        max_bytes: u64,
    ) -> ImageFeed {
        *self = Self::default();
        if total_bytes == 0
            || total_bytes > max_bytes
            || chunks == 0
            || width == 0
            || height == 0
            || width > 16384
            || height > 16384
        {
            return ImageFeed::Dropped;
        }
        self.revision = revision;
        self.total_bytes = total_bytes;
        self.expected_chunks = chunks;
        self.width = width;
        self.height = height;
        ImageFeed::Pending
    }

    /// Append one base64 chunk. Same abort rules as the text path.
    fn feed_chunk(&mut self, revision: u64, index: u32, data: &str) -> ImageFeed {
        if revision != self.revision
            || self.expected_chunks == 0
            || index != self.next_index
            || self.received_bytes + data.len() as u64 > self.total_bytes
        {
            *self = Self::default();
            return ImageFeed::Dropped;
        }
        self.buffer.push_str(data);
        self.received_bytes += data.len() as u64;
        self.next_index += 1;
        ImageFeed::Pending
    }

    /// Close a chunked image paste. Same byte-exactness rule as text.
    fn feed_end(&mut self, revision: u64) -> ImageFeed {
        if revision != self.revision
            || self.expected_chunks == 0
            || self.next_index != self.expected_chunks
            || self.received_bytes != self.total_bytes
        {
            *self = Self::default();
            return ImageFeed::Dropped;
        }
        let png_base64 = std::mem::take(&mut self.buffer);
        let paste = ImagePaste {
            png_base64,
            width: self.width,
            height: self.height,
        };
        *self = Self::default();
        ImageFeed::Ready(paste)
    }
}

/// Receiver-side assembly of one file-list transfer. One open transfer at
/// a time (per link): a FilesStart header, then one FileStart/Chunk/End
/// per file, then FilesEnd. Every size is counted decoded; the aggregate
/// is checked against the link cap at FilesStart and per-file at
/// FileStart, so a hostile peer can never force unbounded buffering
/// (CB-08). Completed files are staged to `dir/clipboard-files/<rev>/`
/// and published as one file-list clipboard at FilesEnd.
#[derive(Default)]
struct FilesAssembly {
    active: bool,
    revision: u64,
    expected_files: u32,
    done_files: u32,
    aggregate_bytes: u64, // decoded bytes across completed files
    name: String,
    per_file_total: u64,     // decoded bytes for the current file
    per_file_total_b64: u64, // base64 length the chunks must sum to
    per_file_chunks: u32,
    per_file_index: u32,
    per_file_received: u64,
    buffer: String,
    staged: Vec<std::path::PathBuf>,
}

enum FilesFeed {
    Dropped,
    Pending,
    /// One file decoded and staged: path it landed at.
    FileReady(std::path::PathBuf),
    /// Whole list complete and count-exact.
    Ready(Vec<std::path::PathBuf>),
}

impl FilesAssembly {
    fn new() -> Self {
        Self::default()
    }

    fn feed_start(
        &mut self,
        revision: u64,
        total_bytes: u64,
        files: u32,
        max_bytes: u64,
    ) -> FilesFeed {
        let old = std::mem::take(self);
        // Stale staging from an aborted transfer is deleted on replace.
        cleanup_staged_dir(&old.staged);
        if total_bytes > max_bytes || files == 0 || files > 64 {
            return FilesFeed::Dropped;
        }
        self.active = true;
        self.revision = revision;
        self.expected_files = files;
        FilesFeed::Pending
    }

    /// Per-file header. Resets the previous file's buffer; the aggregate
    /// plus this file must stay inside the transfer total.
    fn feed_file_start(
        &mut self,
        revision: u64,
        name: &str,
        total_bytes: u64,
        chunks: u32,
        max_bytes: u64,
    ) -> FilesFeed {
        if !self.active || revision != self.revision || chunks == 0 || name.trim().is_empty() {
            return FilesFeed::Dropped;
        }
        let aggregate = self.aggregate_bytes.saturating_add(total_bytes);
        if aggregate > max_bytes {
            return FilesFeed::Dropped;
        }
        self.name = name.to_owned();
        self.per_file_total = total_bytes;
        // Chunks carry base64: the wire chunk count covers the CHARACTERS
        // (4 * ceil(bytes/3)), not the decoded bytes. The validator's
        // min-chunk rule is shared, so per-file chunk comparisons must be
        // made in the same unit.
        self.per_file_total_b64 = 4 * total_bytes.div_ceil(3);
        self.per_file_chunks = chunks;
        self.per_file_index = 0;
        self.per_file_received = 0;
        self.buffer.clear();
        FilesFeed::Pending
    }

    fn feed_file_chunk(&mut self, revision: u64, index: u32, data: &str) -> FilesFeed {
        if !self.active
            || revision != self.revision
            || self.per_file_chunks == 0
            || index != self.per_file_index
            || self.per_file_received + data.len() as u64 > self.per_file_total_b64
        {
            return FilesFeed::Dropped;
        }
        self.buffer.push_str(data);
        self.per_file_received += data.len() as u64;
        self.per_file_index += 1;
        FilesFeed::Pending
    }

    /// Decode + stage the current file. Empty names were refused at the
    /// header; the staged root is `dir/clipboard-files/<revision>` (see
    /// [`stage_files_dir`]) and the cap-bounded sizes above mean the
    /// decode can never allocate past the limit.
    fn feed_file_end(&mut self, revision: u64, dir: &std::path::Path) -> FilesFeed {
        if !self.active
            || revision != self.revision
            || self.per_file_chunks == 0
            || self.per_file_index != self.per_file_chunks
            || self.per_file_received != self.per_file_total_b64
        {
            return FilesFeed::Dropped;
        }
        use base64::Engine as _;
        let bytes = match base64::engine::general_purpose::STANDARD.decode(self.buffer.as_bytes()) {
            Ok(bytes) if bytes.len() as u64 == self.per_file_total => bytes,
            _ => return FilesFeed::Dropped,
        };
        let root = stage_files_root(dir).join(format!("{revision}"));
        // Each file gets its OWN numbered directory, not a numbered
        // filename prefix: the staged basename must stay the user's real
        // name because it becomes the pasted filename, while the directory
        // keeps same-named files from different folders apart.
        let file_dir = root.join(format!("{:08}", self.done_files));
        if std::fs::create_dir_all(&file_dir).is_err() {
            return FilesFeed::Dropped;
        }
        let safe = sanitize_file_name(&self.name);
        let path = file_dir.join(&safe);
        if std::fs::write(&path, &bytes).is_err() {
            return FilesFeed::Dropped;
        }
        self.aggregate_bytes += self.per_file_total;
        self.done_files += 1;
        self.staged.push(path.clone());
        self.per_file_chunks = 0;
        FilesFeed::FileReady(path)
    }

    fn feed_files_end(&mut self, revision: u64, files: u32) -> FilesFeed {
        if !self.active
            || revision != self.revision
            || files != self.expected_files
            || self.done_files != self.expected_files
            || self.per_file_chunks != 0
        {
            return FilesFeed::Dropped;
        }
        let staged = std::mem::take(&mut self.staged);
        *self = Self::default();
        FilesFeed::Ready(staged)
    }
}

/// Staging root for received file pastes under the daemon dir.
fn stage_files_root(dir: &std::path::Path) -> std::path::PathBuf {
    dir.join("clipboard-files")
}

/// CB-09 offline queue: the newest post-activation copy is persisted so a
/// temporarily unreachable peer still gets it on reconnect. Only the
/// latest of each flavor is kept (never a growing queue); stale slots
/// are replaced, not appended.
fn persist_clipboard_queue(
    dir: &std::path::Path,
    text: &Option<String>,
    files: &Option<Vec<(String, Vec<u8>)>>,
) {
    let payload = relay_files_json(&files.clone().unwrap_or_default());
    let value = serde_json::json!({
        "text": text,
        "files": if files.is_some() { Some(payload) } else { None },
    });
    if let Some(parent) = dir.parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    let bytes = serde_json::to_vec(&value).unwrap_or_default();
    let path = dir.join("clipboard-queue.json");
    let _ = std::fs::write(path, bytes);
}

/// The CB-09 offline queue: stashed text plus (name, bytes) file payloads.
type ClipboardQueue = (Option<String>, Option<Vec<(String, Vec<u8>)>>);

/// Load the CB-09 offline queue at drive-loop startup. Old/absent/corrupt
/// state falls back to empty (CB-09-safe: never resurrected garbage).
fn load_clipboard_queue(dir: &std::path::Path) -> ClipboardQueue {
    let Ok(bytes) = std::fs::read(dir.join("clipboard-queue.json")) else {
        return (None, None);
    };
    let Ok(value) = serde_json::from_slice::<serde_json::Value>(&bytes) else {
        return (None, None);
    };
    let text = value
        .get("text")
        .and_then(|text| text.as_str())
        .map(str::to_owned);
    let files = value
        .get("files")
        .and_then(|files| files.as_str())
        .and_then(parse_relay_files);
    (text, files)
}

/// Delete staged files from an aborted transfer.
fn cleanup_staged_dir(staged: &[std::path::PathBuf]) {
    for path in staged {
        let _ = std::fs::remove_file(path);
        // Files now live one-per-numbered-directory; drop the empty dir too.
        if let Some(parent) = path.parent() {
            let _ = std::fs::remove_dir(parent);
        }
    }
}

/// Bare basename for staged bytes: no separators, no control characters,
/// so a hostile name can never escape the staging dir. Clamp the length at
/// a UTF-8 boundary below the wire's 255-byte cap (keeping the extension),
/// because an over-long name is rejected by validation and would tear down
/// the whole transfer.
fn sanitize_file_name(name: &str) -> String {
    // Windows-safe on every host OS: a Linux name like `a:b.pdf` or
    // `con.txt` passed the wire validator and then failed `fs::write`
    // on the Windows receiver, dropping the WHOLE list. Strip the
    // Windows-reserved set here too, and prefix reserved device names.
    let cleaned: String = name
        .chars()
        .map(|c| {
            if c.is_control() || matches!(c, '/' | '\\' | '<' | '>' | ':' | '"' | '|' | '?' | '*')
            {
                '_'
            } else {
                c
            }
        })
        .collect();
    let cleaned = cleaned.trim_matches('.').trim().to_owned();
    let cleaned = {
        let stem = cleaned
            .split('.')
            .next()
            .unwrap_or("")
            .trim_end_matches(|c: char| c == '.' || c.is_whitespace());
        let upper = stem.to_ascii_uppercase();
        const RESERVED: [&str; 13] = [
            "CON", "PRN", "AUX", "NUL", "COM1", "COM2", "COM3", "COM4", "COM5", "COM6", "COM7",
            "COM8", "COM9",
        ];
        const RESERVED_LPT: [&str; 9] = [
            "LPT1", "LPT2", "LPT3", "LPT4", "LPT5", "LPT6", "LPT7", "LPT8", "LPT9",
        ];
        if RESERVED.contains(&upper.as_str()) || RESERVED_LPT.contains(&upper.as_str()) {
            format!("_{cleaned}")
        } else {
            cleaned
        }
    };
    let mut cleaned = if cleaned.is_empty() {
        "file".to_owned()
    } else {
        cleaned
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

/// Headless-receiver clipboard relay: the serve loop usually runs as a
/// system service with no user session, so no in-process agent can
/// touch the OS clipboard there. Fully-received peer pastes land in
/// this single latest slot, and the logged-in UI takes them chunk by
/// chunk via ClipboardPoll and applies them with its own session
/// clipboard. Revisions order it; the UI tracks what it already
/// applied, so a re-poll never double-pastes.
#[derive(Debug, Clone)]
struct RelayPaste {
    revision: u64,
    kind: kvm_protocol::control::ClipboardKind,
    /// Pre-sliced payload chunks (char-boundary safe for text, plain
    /// slices for base64): the UI takes one per poll call.
    chunks: Vec<String>,
    total_bytes: u64,
    width: u32,
    height: u32,
}

static CLIPBOARD_RELAY: std::sync::OnceLock<std::sync::Mutex<Option<RelayPaste>>> =
    std::sync::OnceLock::new();

fn clipboard_relay() -> &'static std::sync::Mutex<Option<RelayPaste>> {
    CLIPBOARD_RELAY.get_or_init(|| std::sync::Mutex::new(None))
}

/// Revision notifications for waiting ClipboardPoll callers: every stash
/// wakes the long-poll so the UI applies a peer paste the moment it
/// lands instead of on its next timer tick. The value is only a change
/// counter; poll_inbound_clipboard re-reads the slot.
static CLIPBOARD_RELAY_NOTIFY: std::sync::OnceLock<tokio::sync::watch::Sender<u64>> =
    std::sync::OnceLock::new();

fn clipboard_relay_notify() -> &'static tokio::sync::watch::Sender<u64> {
    CLIPBOARD_RELAY_NOTIFY.get_or_init(|| {
        let (sender, _receiver) = tokio::sync::watch::channel(0);
        sender
    })
}

/// Slice a relay payload into poll-sized pieces: char-boundary safe for
/// TEXT and FILES (both carry UTF-8; the files payload is JSON with the
/// user's raw filenames), plain slices for base64 images (ASCII, any split
/// point is safe). Pure for tests.
fn split_relay_payload(payload: &str, char_safe: bool) -> Vec<String> {
    if payload.len() <= CLIPBOARD_CHUNK_BYTES {
        return vec![payload.to_owned()];
    }
    if !char_safe {
        return payload
            .as_bytes()
            .chunks(CLIPBOARD_CHUNK_BYTES)
            .map(|chunk| String::from_utf8_lossy(chunk).into_owned())
            .collect();
    }
    let mut chunks = Vec::new();
    let mut start = 0;
    while start < payload.len() {
        let mut end = (start + CLIPBOARD_CHUNK_BYTES).min(payload.len());
        while !payload.is_char_boundary(end) {
            end -= 1;
        }
        chunks.push(payload[start..end].to_owned());
        start = end;
    }
    chunks
}

fn next_relay_revision(requested: u64) -> u64 {
    static RELAY_REVISION: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let mut current = RELAY_REVISION.load(std::sync::atomic::Ordering::Relaxed);
    loop {
        let next = current.saturating_add(1).max(requested);
        match RELAY_REVISION.compare_exchange_weak(
            current,
            next,
            std::sync::atomic::Ordering::AcqRel,
            std::sync::atomic::Ordering::Relaxed,
        ) {
            Ok(_) => return next,
            Err(actual) => current = actual,
        }
    }
}

/// Stash one fully-received peer paste for UI take. Called for every
/// paste (agent or not): when a session agent applied it directly the
/// UI's equality check makes the take a no-op, and when headless the
/// take is the only path that lands the paste.
pub(crate) fn stash_inbound_clipboard(
    revision: u64,
    kind: kvm_protocol::control::ClipboardKind,
    payload: &str,
    width: u32,
    height: u32,
) {
    let revision = next_relay_revision(revision);
    let chunks = split_relay_payload(
        payload,
        matches!(
            kind,
            kvm_protocol::control::ClipboardKind::Text
                | kvm_protocol::control::ClipboardKind::Files
        ),
    );
    let total_bytes = payload.len() as u64;
    tracing::info!(
        revision,
        total_bytes,
        chunks = chunks.len(),
        "peer clipboard stashed for UI take"
    );
    if let Ok(mut slot) = clipboard_relay().lock() {
        *slot = Some(RelayPaste {
            revision,
            kind,
            chunks: chunks.clone(),
            total_bytes,
            width,
            height,
        });
    }
    // Wake any long-polling UI: the paste is ready to take now.
    let _ = clipboard_relay_notify().send(revision);

    // If this process is a supervised `connect` child, also push the paste
    // over local control IPC (`ClipboardStash`) to the `serve` daemon so the
    // UI's `ClipboardPoll` long-poll receives pastes that arrived on the
    // outbound episode stream.
    if SUPERVISED_BY_UI.load(std::sync::atomic::Ordering::Relaxed) {
        if let Ok(handle) = tokio::runtime::Handle::try_current() {
            let total_chunks = chunks.len() as u32;
            let dirs = daemon_control_candidates(&data_dir());
            handle.spawn(async move {
                for dir in dirs {
                    let mut all_ok = true;
                    for (index, data) in chunks.iter().enumerate() {
                        let req = kvm_protocol::control::ControlRequest::ClipboardStash {
                            generation: revision,
                            kind,
                            total_chunks,
                            index: index as u32,
                            data: data.clone(),
                            width,
                            height,
                        };
                        if tokio::time::timeout(
                            Duration::from_millis(500),
                            crate::control::request(dir.clone(), req),
                        )
                        .await
                        .is_err()
                        {
                            all_ok = false;
                            break;
                        }
                    }
                    if all_ok {
                        break;
                    }
                }
            });
        }
    }
}

/// A local copy the logged-in UI offered. `generation` is the UI's
/// counter, not a wire revision: the latest complete generation wins.
#[derive(Debug, Clone)]
struct LocalClipboardOffer {
    generation: u64,
    kind: kvm_protocol::control::ClipboardKind,
    payload: String,
    width: u32,
    height: u32,
}

#[derive(Debug)]
struct OfferAssembly {
    generation: u64,
    kind: kvm_protocol::control::ClipboardKind,
    total_chunks: u32,
    chunks: Vec<Option<String>>,
    width: u32,
    height: u32,
}

impl Default for OfferAssembly {
    fn default() -> Self {
        Self {
            generation: 0,
            kind: kvm_protocol::control::ClipboardKind::Text,
            total_chunks: 0,
            chunks: Vec::new(),
            width: 0,
            height: 0,
        }
    }
}

impl OfferAssembly {
    /// Push one chunk. `Ok(Some)` is a finished paste. A new generation
    /// throws away a partial older one. Malformed input is `Err`.
    #[allow(clippy::too_many_arguments)]
    fn push(
        &mut self,
        generation: u64,
        kind: kvm_protocol::control::ClipboardKind,
        total_chunks: u32,
        index: u32,
        data: String,
        width: u32,
        height: u32,
    ) -> Result<Option<LocalClipboardOffer>, &'static str> {
        if generation == 0 || total_chunks == 0 || total_chunks > 512 || index >= total_chunks {
            return Err("clipboard offer is malformed");
        }
        if data.len() > CLIPBOARD_CHUNK_BYTES {
            return Err("clipboard offer chunk is too large");
        }
        if self.generation != generation || self.total_chunks != total_chunks {
            self.generation = generation;
            self.kind = kind;
            self.total_chunks = total_chunks;
            self.chunks = vec![None; total_chunks as usize];
            self.width = width;
            self.height = height;
        }
        let Some(slot) = self.chunks.get_mut(index as usize) else {
            return Err("clipboard offer chunk does not match the transfer");
        };
        *slot = Some(data);
        if self.chunks.iter().any(Option::is_none) {
            return Ok(None);
        }
        let payload = self
            .chunks
            .iter()
            .map(|chunk| chunk.as_deref().unwrap_or(""))
            .collect();
        let offer = LocalClipboardOffer {
            generation,
            kind: self.kind,
            payload,
            width: self.width,
            height: self.height,
        };
        *self = Self::default();
        Ok(Some(offer))
    }
}

static LOCAL_CLIPBOARD_OFFERS: std::sync::OnceLock<
    tokio::sync::watch::Sender<Option<LocalClipboardOffer>>,
> = std::sync::OnceLock::new();

static OFFER_ASSEMBLY: std::sync::OnceLock<std::sync::Mutex<OfferAssembly>> =
    std::sync::OnceLock::new();

fn local_offer_sender() -> &'static tokio::sync::watch::Sender<Option<LocalClipboardOffer>> {
    LOCAL_CLIPBOARD_OFFERS.get_or_init(|| {
        let (sender, _receiver) = tokio::sync::watch::channel(None);
        sender
    })
}

fn subscribe_local_clipboard_offers() -> tokio::sync::watch::Receiver<Option<LocalClipboardOffer>> {
    local_offer_sender().subscribe()
}

fn offer_assembly() -> &'static std::sync::Mutex<OfferAssembly> {
    OFFER_ASSEMBLY.get_or_init(|| std::sync::Mutex::new(OfferAssembly::default()))
}

static STASH_ASSEMBLY: std::sync::OnceLock<std::sync::Mutex<OfferAssembly>> =
    std::sync::OnceLock::new();

fn stash_assembly() -> &'static std::sync::Mutex<OfferAssembly> {
    STASH_ASSEMBLY.get_or_init(|| std::sync::Mutex::new(OfferAssembly::default()))
}

/// Accept one chunk of an inbound peer paste forwarded by a supervised
/// `connect` child, and stash the finished paste into `CLIPBOARD_RELAY`.
pub(crate) fn submit_inbound_clipboard_stash_chunk(
    generation: u64,
    kind: kvm_protocol::control::ClipboardKind,
    total_chunks: u32,
    index: u32,
    data: String,
    width: u32,
    height: u32,
) -> kvm_protocol::control::ControlResponse {
    use kvm_protocol::control::ControlResponse;
    let mut assembly = match stash_assembly().lock() {
        Ok(assembly) => assembly,
        Err(_) => {
            return ControlResponse::Error {
                message: "clipboard stash lock poisoned".into(),
            };
        }
    };
    match assembly.push(generation, kind, total_chunks, index, data, width, height) {
        Ok(Some(stashed)) => {
            drop(assembly);
            stash_inbound_clipboard(
                stashed.generation,
                stashed.kind,
                &stashed.payload,
                stashed.width,
                stashed.height,
            );
            ControlResponse::Applied {
                restart_required: false,
            }
        }
        Ok(None) => ControlResponse::Applied {
            restart_required: false,
        },
        Err(message) => ControlResponse::Error {
            message: message.into(),
        },
    }
}

/// Accept one chunk of a UI-offered local copy. A finished generation is
/// published for every live episode (serve and direct capture) to forward.
pub(crate) fn submit_local_clipboard_chunk(
    generation: u64,
    kind: kvm_protocol::control::ClipboardKind,
    total_chunks: u32,
    index: u32,
    data: String,
    width: u32,
    height: u32,
) -> kvm_protocol::control::ControlResponse {
    use kvm_protocol::control::ControlResponse;
    let mut assembly = match offer_assembly().lock() {
        Ok(assembly) => assembly,
        Err(_) => {
            return ControlResponse::Error {
                message: "clipboard offer lock poisoned".into(),
            };
        }
    };
    match assembly.push(generation, kind, total_chunks, index, data, width, height) {
        Ok(Some(offer)) => {
            let generation = offer.generation;
            let _ = local_offer_sender().send(Some(offer));
            tracing::info!(generation, "local clipboard offer published");
            ControlResponse::Applied {
                restart_required: false,
            }
        }
        Ok(None) => ControlResponse::Applied {
            restart_required: false,
        },
        Err(message) => ControlResponse::Error {
            message: message.into(),
        },
    }
}

/// Send one published local offer on an episode stream. Callers skip a
/// generation they already sent. Content equality is not a reason to
/// skip: a re-copy of the same text must still win.
async fn forward_local_clipboard_offer(
    send: &mut quinn::SendStream,
    offer: &LocalClipboardOffer,
    clipboard_revision: &mut u64,
    max_bytes: u64,
) -> Result<bool> {
    let change = match offer.kind {
        kvm_protocol::control::ClipboardKind::Text => ClipboardChanged::Text(offer.payload.clone()),
        kvm_protocol::control::ClipboardKind::ImagePng => ClipboardChanged::Image(ImagePaste {
            png_base64: offer.payload.clone(),
            width: offer.width,
            height: offer.height,
        }),
        kvm_protocol::control::ClipboardKind::Files => match parse_relay_files(&offer.payload) {
            Some(files) if !files.is_empty() => ClipboardChanged::Files(files),
            _ => {
                // An empty/malformed list would serialise as `files: 0`,
                // which the wire validator rejects and tears the episode
                // down. Skip it instead.
                tracing::warn!(
                    generation = offer.generation,
                    "dropping empty or malformed local file offer"
                );
                return Ok(false);
            }
        },
    };
    match send_clipboard_change(send, *clipboard_revision, change, max_bytes).await? {
        Some((revision, _)) => {
            *clipboard_revision = revision;
            tracing::info!(
                generation = offer.generation,
                revision,
                "forwarded local clipboard offer to the peer"
            );
            Ok(true)
        }
        None => Ok(false),
    }
}

/// Serve one UI take: the chunk at `next_index` when the slot holds a
/// paste newer than `last_seen_revision`, else an empty update
/// (revision 0) meaning "nothing new". `enabled` echoes the local
/// clipboard setting so the UI stays honest without a Status call.
pub(crate) fn poll_inbound_clipboard(
    last_seen_revision: u64,
    next_index: u32,
    enabled: bool,
) -> kvm_protocol::control::ControlResponse {
    use kvm_protocol::control::{ClipboardUpdate, ControlResponse};
    let empty = || {
        ControlResponse::ClipboardUpdate(ClipboardUpdate {
            revision: 0,
            kind: kvm_protocol::control::ClipboardKind::Text,
            total_bytes: 0,
            total_chunks: 0,
            index: 0,
            data: String::new(),
            width: 0,
            height: 0,
            enabled: Some(enabled),
        })
    };
    let Ok(slot) = clipboard_relay().lock() else {
        return empty();
    };
    let Some(paste) = slot.as_ref() else {
        return empty();
    };
    if paste.revision == 0 || paste.revision <= last_seen_revision {
        return empty();
    }
    let Some(data) = paste.chunks.get(next_index as usize) else {
        return empty();
    };
    ControlResponse::ClipboardUpdate(ClipboardUpdate {
        revision: paste.revision,
        kind: paste.kind,
        total_bytes: paste.total_bytes,
        total_chunks: paste.chunks.len() as u32,
        index: next_index,
        data: data.clone(),
        width: paste.width,
        height: paste.height,
        enabled: Some(enabled),
    })
}

/// Long-polling take (see `ControlRequest::ClipboardPoll::wait_ms`): hold
/// the request until a paste newer than `last_seen_revision` lands, or
/// answer "nothing new" at the deadline. Waking on the stash notify makes
/// a peer paste land in the UI the instant the transfer completes.
pub(crate) async fn await_inbound_clipboard(
    last_seen_revision: u64,
    next_index: u32,
    wait_ms: u32,
    enabled: bool,
) -> kvm_protocol::control::ControlResponse {
    use kvm_protocol::control::{ClipboardUpdate, ControlResponse};
    let nothing_new = |response: &ControlResponse| {
        matches!(
            response,
            ControlResponse::ClipboardUpdate(ClipboardUpdate { revision: 0, .. })
        )
    };
    // Subscribe BEFORE the first poll: a paste landing between a poll and
    // a late subscription would bump a version this waiter never sees and
    // sit unnoticed until the deadline.
    let mut notices = clipboard_relay_notify().subscribe();
    let first = poll_inbound_clipboard(last_seen_revision, next_index, enabled);
    let wait = std::time::Duration::from_millis(u64::from(wait_ms.min(MAX_CLIPBOARD_WAIT_MS)));
    if !nothing_new(&first) || wait.is_zero() {
        return first;
    }
    let deadline = tokio::time::Instant::now() + wait;
    loop {
        let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
        if remaining.is_zero() {
            break;
        }
        match tokio::time::timeout(remaining, notices.changed()).await {
            Ok(Ok(())) => {
                let update = poll_inbound_clipboard(last_seen_revision, next_index, enabled);
                if !nothing_new(&update) {
                    return update;
                }
                // A different (already-seen) paste woke us: keep waiting
                // for one this caller has not applied.
            }
            Ok(Err(_)) | Err(_) => break,
        }
    }
    poll_inbound_clipboard(last_seen_revision, next_index, enabled)
}

/// Upper bound for [`await_inbound_clipboard`]: a wedged UI must never pin
/// a control connection (and the take it is waiting for) indefinitely.
const MAX_CLIPBOARD_WAIT_MS: u32 = 10_000;

struct CaptureGuard {
    stop: Arc<std::sync::atomic::AtomicBool>,
    exclusive: Arc<std::sync::atomic::AtomicBool>,
    release: Arc<std::sync::atomic::AtomicBool>,
    state: Arc<std::sync::Mutex<CapturedState>>,
    /// Exclusivity the capture backend has ACKNOWLEDGED applying
    /// (SYSTEM-helper backends only; None for in-process backends,
    /// whose set_exclusive applies synchronously in this process).
    /// warp_cursor waits (bounded) for a pending release to flip this
    /// flag before warping — see warp_cursor.
    applied_exclusive: Option<Arc<std::sync::atomic::AtomicBool>>,
    /// "Show the local cursor now" request flag for SYSTEM-helper
    /// backends (None in-process, where warp_cursor calls the platform
    /// show directly). Set after every successful warp: the helper
    /// lifts its shield hold so the arrow appears AT the landing.
    show_cursor: Option<Arc<std::sync::atomic::AtomicBool>>,
    join: Option<std::thread::JoinHandle<()>>,
}

#[derive(Debug, Clone, Copy)]
struct CapturedEvent {
    event: InputEvent,
    event_id: u64,
}

#[derive(Debug, Clone, Default)]
struct CaptureSnapshot {
    state: InputState,
    last_event_id: u64,
}

#[derive(Default)]
struct CapturedState {
    last_event_id: u64,
    keys: std::collections::BTreeSet<HidUsage>,
    buttons: std::collections::BTreeSet<MouseButton>,
    /// Last time a typematic repeat was RECORDED per usage (see record):
    /// the repeat throttle reads this, so floods collapse here instead of
    /// in the bounded channel behind a future release.
    last_repeat: std::collections::HashMap<HidUsage, std::time::Instant>,
}

/// Repeat throttle: two repeats for the same key inside this window are
/// treated as one (the bounded channel must stay shallow so a release
/// never queues behind a flood of its own repeats). It must stay BELOW
/// the fastest genuine typematic interval (~32ms at 31/s on Windows):
/// at 33ms the throttle sat exactly on the OS rate and dropped every
/// other real repeat, which reads as a glitchy hold. 16ms leaves the
/// fastest hardware untouched while still capping a runaway at 62/s.
const REPEAT_THROTTLE_WINDOW: std::time::Duration = std::time::Duration::from_millis(16);

impl CapturedState {
    /// Fresh event id for unrecorded pass-through events (raw `Pinch` on
    /// its way to a capable peer): advances the barrier clock without
    /// touching key/button state, so pre-handoff gestures are skipped like
    /// any other stale capture while post-handoff ones flow.
    fn next_event_id(&mut self) -> u64 {
        self.last_event_id = self.last_event_id.wrapping_add(1);
        self.last_event_id
    }

    fn record(&mut self, event: InputEvent) -> Option<CapturedEvent> {
        let mut event = event;
        let changed = match &mut event {
            InputEvent::Key(key) => {
                if key.pressed {
                    if self.keys.contains(&key.usage) {
                        // Typematic repeat (press while already held): tag
                        // it so receivers can tell a live hold from a
                        // stranded one, and throttle to the fastest real
                        // typematic rate — a held key otherwise queues one
                        // QUIC frame + flush per OS tick, and under flood
                        // the key's own release waits behind its repeats
                        // (the mid-sentence WIIIIIL: native auto-repeat
                        // runs while the release is still queued).
                        key.repeat = true;
                        let now = std::time::Instant::now();
                        if self
                            .last_repeat
                            .get(&key.usage)
                            .is_some_and(|at| now.duration_since(*at) < REPEAT_THROTTLE_WINDOW)
                        {
                            return None;
                        }
                        self.last_repeat.insert(key.usage, now);
                    } else {
                        // Fresh press: not a repeat, and any stale
                        // throttle stamp from an older hold must not
                        // swallow the new hold's first repeats. Force
                        // the flag canonical (capture input never
                        // sets it).
                        key.repeat = false;
                        self.last_repeat.remove(&key.usage);
                    }
                    // Repeats MUST reach the receiver at the throttled
                    // rate (Windows does not auto-repeat injected holds,
                    // so the receiver re-taps them; Linux skips re-presses
                    // on held keys and repeats natively). Dropping them
                    // here is what made held keys emit one char remotely.
                    self.keys.insert(key.usage);
                    true
                } else {
                    self.last_repeat.remove(&key.usage);
                    if !self.keys.remove(&key.usage) {
                        // Press was never recorded (capture armed
                        // mid-hold): the receiver never held it either,
                        // so there is nothing to release.
                        return None;
                    }
                    // Releases are never repeats.
                    key.repeat = false;
                    true
                }
            }
            InputEvent::MouseButton { button, pressed } => {
                // Always forward. Deduping a press that is already held
                // drops every later click once one release was lost.
                if *pressed {
                    self.buttons.insert(*button);
                } else {
                    self.buttons.remove(button);
                }
                true
            }
            InputEvent::MouseMove { .. }
            | InputEvent::Wheel(_)
            | InputEvent::SmoothWheel { .. } => true,
            // Pinch gestures never reach record: the capture thread forwards
            // them raw (see below) and each send site expands-or-passes via
            // `pinch_for_send` against the peer's capability. Drop
            // defensively so one can never leak into snapshots (a gesture
            // carries no hold state on the native path, and the legacy
            // synthetic Ctrl is per-session send state, not capture state).
            InputEvent::Pinch { .. } | InputEvent::PinchEnd => false,
        };
        if !changed {
            return None;
        }
        self.last_event_id = self.last_event_id.wrapping_add(1);
        CapturedEvent {
            event,
            event_id: self.last_event_id,
        }
        .into()
    }

    fn snapshot(&self) -> CaptureSnapshot {
        CaptureSnapshot {
            state: InputState {
                pressed_keys: self.keys.iter().copied().collect(),
                pressed_buttons: self.buttons.iter().copied().collect(),
            },
            last_event_id: self.last_event_id,
        }
    }
}

/// USB HID usage for Left Ctrl — the zoom modifier (see pinch_expansion).
const HID_LEFT_CTRL: HidUsage = 0xe0;

/// Route a capture-side event toward the wire for a peer whose pinch
/// capability is known. Pure for tests. Peers that handle `Pinch`
/// (0.9.34+) receive gestures untouched — the receiver renders them as an
/// OS-level gesture (Windows touch injection) or a local Ctrl+wheel
/// fallback, with no synthetic modifier on the wire at all. Older peers
/// get the legacy `pinch_expansion` (Ctrl+wheel); non-gesture events pass
/// through either way.
fn pinch_for_send(
    event: InputEvent,
    peer_handles_pinch: bool,
    physical_ctrl_held: bool,
    pinch_held: &mut bool,
) -> Vec<InputEvent> {
    match event {
        InputEvent::Pinch { .. } | InputEvent::PinchEnd if peer_handles_pinch => vec![event],
        _ => pinch_expansion(event, physical_ctrl_held, pinch_held),
    }
}

/// Expand a capture-side pinch gesture into wire-ready events. Pure for
/// tests. A gesture start presses Ctrl (unless physically held — the
/// caller checks the capture state, so a real held Ctrl is never stolen
/// or released by us), each spread delta becomes one SmoothWheel (every
/// receiver zooms at its cursor on Ctrl+wheel, which is exactly
/// zoom-to-cursor: no focus coordinates cross the wire), and the gesture
/// end releases our synthetic Ctrl. `pinch_held` tracks OUR hold across
/// calls. Non-gesture events pass through untouched.
fn pinch_expansion(
    event: InputEvent,
    physical_ctrl_held: bool,
    pinch_held: &mut bool,
) -> Vec<InputEvent> {
    match event {
        InputEvent::Pinch { delta } => {
            let mut out = Vec::with_capacity(2);
            if !*pinch_held && !physical_ctrl_held {
                *pinch_held = true;
                out.push(InputEvent::Key(kvm_core::KeyEvent {
                    usage: HID_LEFT_CTRL,
                    pressed: true,
                    // Synthetic gesture modifier, not typematic: never
                    // marked repeat, never throttled in record().
                    repeat: false,
                }));
            }
            if delta != 0 {
                out.push(InputEvent::SmoothWheel { x: 0, y: delta });
            }
            out
        }
        InputEvent::PinchEnd => {
            if *pinch_held {
                *pinch_held = false;
                vec![InputEvent::Key(kvm_core::KeyEvent {
                    usage: HID_LEFT_CTRL,
                    pressed: false,
                    repeat: false,
                })]
            } else {
                Vec::new()
            }
        }
        other => vec![other],
    }
}

impl CaptureGuard {
    fn set_exclusive(&self, enabled: bool) -> Result<()> {
        self.exclusive
            .store(enabled, std::sync::atomic::Ordering::Release);
        kvm_platform::capture::set_exclusive(enabled);
        Ok(())
    }

    fn release_capture(&self) -> Result<()> {
        self.release
            .store(true, std::sync::atomic::Ordering::Release);
        Ok(())
    }

    fn warp_cursor(&self, x: u32, y: u32) -> Result<()> {
        // Wait (bounded) for a pending helper release to actually APPLY
        // before warping. The helper's samplers glue the cursor back to
        // the drive park on any motion seen while it is still exclusive
        // — including the motion this very warp generates — and a plain
        // readback-verify can pass BEFORE that glue fires (the warp
        // event is still queued in the hook), after which the cursor is
        // yanked to centre anyway. This was the residual "re-enters from
        // the middle, many times" path, worst under load when the
        // helper's hook/command threads lag. The ExclusiveDone ack
        // flips `applied_exclusive` only after the helper flipped its
        // suppression state, so a warp issued after the wait sticks.
        // In-process backends apply synchronously (no flag, no wait).
        let warp_started = std::time::Instant::now();
        let mut had_pending_release = false;
        let mut ack_waited_ms: u128 = 0;
        if !self.exclusive.load(std::sync::atomic::Ordering::Acquire) {
            if let Some(applied) = &self.applied_exclusive {
                had_pending_release = applied.load(std::sync::atomic::Ordering::Acquire);
                if had_pending_release {
                    let deadline = warp_started + std::time::Duration::from_millis(300);
                    while applied.load(std::sync::atomic::Ordering::Acquire)
                        && std::time::Instant::now() < deadline
                    {
                        std::thread::sleep(std::time::Duration::from_millis(2));
                    }
                    ack_waited_ms = warp_started.elapsed().as_millis();
                }
            }
        }
        // Verified warp as the belt: warp + readback retry (with a
        // delayed final confirmation inside — see warp_cursor_verified).
        let result = kvm_platform::capture::warp_cursor_verified(x, y).map_err(anyhow::Error::from);
        // Crossing record (scaffolding): every homecoming warp leaves
        // one structured line so fast-fling centre relapses can be read
        // straight out of the journal — target, ack wait, verdict.
        tracing::info!(
            target_x = x,
            target_y = y,
            had_pending_release,
            ack_waited_ms = ack_waited_ms.min(u128::from(u64::MAX)) as u64,
            verified_ok = result.is_ok(),
            "crossing record: homecoming warp"
        );
        // Post-warp drift probe (SYSTEM-helper path only, where a late
        // glue re-park is physically possible): sample the OS cursor at
        // +60/+180/+400ms; two or more samples inside the park box while
        // the target is outside it = relapse (the cursor was yanked back
        // to centre after the warp verified). User motion transiting the
        // centre box once does not trip it (needs 2 of 3 samples inside).
        if had_pending_release && self.applied_exclusive.is_some() {
            let target_is_park = kvm_platform::capture::virtual_centre()
                .is_some_and(|(cx, cy)| is_park_residue(x, y, cx, cy));
            if !target_is_park {
                // Gate on NOT-driving at sample time: a new drive that
                // engaged during the probe window legitimately parks the
                // cursor at centre (hidden) — sampling then would
                // false-positive a "relapse" (seen live 2026-12-12).
                let exclusive_flag = self.exclusive.clone();
                std::thread::spawn(move || {
                    let mut samples: Vec<(u32, u32)> = Vec::new();
                    for delay_ms in [60u64, 120, 220] {
                        std::thread::sleep(std::time::Duration::from_millis(delay_ms));
                        if exclusive_flag.load(std::sync::atomic::Ordering::Acquire) {
                            continue;
                        }
                        if let Ok(Some((cx, cy))) = kvm_platform::capture::current_cursor_position()
                        {
                            samples.push((cx, cy));
                        }
                    }
                    let park = kvm_platform::capture::virtual_centre();
                    let in_park: Vec<(u32, u32)> = samples
                        .iter()
                        .copied()
                        .filter(|(cx, cy)| {
                            park.is_some_and(|(px, py)| is_park_residue(*cx, *cy, px, py))
                        })
                        .collect();
                    if in_park.len() >= 2 {
                        tracing::warn!(
                            target_x = x,
                            target_y = y,
                            samples = ?samples,
                            "crossing record: POST-WARP PARK RELAPSE (cursor back at park after verified warp)"
                        );
                    }
                });
            }
        }
        // Show AFTER the warp, on both outcomes: success reveals the
        // arrow at the landing; failure reveals it wherever it rests
        // (visible-and-stuck beats hidden-and-stuck, and the 600ms hold
        // timer would show it anyway). In-process this lifts the shield
        // hold directly; helper backends frame ShowCursor from the
        // capture loop's next poll.
        match &self.show_cursor {
            Some(flag) => {
                flag.store(true, std::sync::atomic::Ordering::Release);
            }
            None => kvm_platform::capture::show_cursor(),
        }
        result
    }

    fn snapshot(&self) -> CaptureSnapshot {
        self.state
            .lock()
            .map(|state| state.snapshot())
            .unwrap_or_default()
    }
}

impl Drop for CaptureGuard {
    fn drop(&mut self) {
        self.exclusive
            .store(false, std::sync::atomic::Ordering::Release);
        self.release
            .store(true, std::sync::atomic::Ordering::Release);
        kvm_platform::capture::set_exclusive(false);
        self.stop.store(true, std::sync::atomic::Ordering::Release);
        if let Some(join) = self.join.take() {
            let _ = join.join();
        }
    }
}

#[allow(clippy::too_many_arguments)]
async fn run_capture_stream(
    connection: quinn::Connection,
    mut send: quinn::SendStream,
    recv: quinn::RecvStream,
    mut motion_send: Option<quinn::SendStream>,
    priority_rx: &mut tokio::sync::mpsc::Receiver<CapturedEvent>,
    motion_rx: &mut tokio::sync::mpsc::Receiver<CapturedEvent>,
    event_barrier: u64,
    clipboard: &mut Option<ClipboardAgent>,
    clipboard_enabled: bool,
    clipboard_revision: &mut u64,
    clipboard_max_bytes: u64,
    peer_smooth: bool,
    peer_pinch: bool,
    reverse_scroll: bool,
) -> Result<()> {
    // The receiver replies to pings on the same bidirectional stream. Drain
    // that direction so the QUIC receive window cannot fill during a long
    // capture session.
    let (remote_closed_tx, mut remote_closed_rx) = tokio::sync::oneshot::channel();
    let (remote_message_tx, mut remote_message_rx) =
        tokio::sync::mpsc::unbounded_channel::<WireMessage>();
    let response_drain = tokio::spawn(async move {
        let mut recv = recv;
        while let Ok(Some(message)) = read_frame(&mut recv).await {
            match message {
                WireMessage::ClipboardText { .. }
                | WireMessage::ClipboardStart { .. }
                | WireMessage::ClipboardChunk { .. }
                | WireMessage::ClipboardEnd { .. }
                | WireMessage::ClipboardImage { .. }
                | WireMessage::ClipboardImageStart { .. }
                | WireMessage::ClipboardImageChunk { .. }
                | WireMessage::ClipboardImageEnd { .. }
                | WireMessage::ClipboardFilesStart { .. }
                | WireMessage::ClipboardFileStart { .. }
                | WireMessage::ClipboardFileChunk { .. }
                | WireMessage::ClipboardFileEnd { .. }
                | WireMessage::ClipboardFilesEnd { .. } => {
                    if remote_message_tx.send(message).is_err() {
                        break;
                    }
                }
                WireMessage::Reject { .. } => break,
                _ => {}
            }
        }
        let _ = remote_closed_tx.send(());
    });

    tracing::info!("capturing input; press Ctrl+C to stop");
    let mut sequence = 0u64;
    let mut remote_clipboard_revision = 0u64;
    let mut latest_clipboard: Option<String> = None;
    // Last image paste applied from the peer (mirrors the text slot;
    // feeds the shared apply helper).
    let mut latest_image: Option<ImagePaste> = None;
    // Open chunked-paste assembly for this stream (see
    // ClipboardAssembly): bounded by the configured cap.
    let mut clipboard_assembly = ClipboardAssembly::default();
    // Open chunked-IMAGE assembly (see ImageAssembly): same cap.
    let mut image_assembly = ImageAssembly::default();
    let mut wheel_debt = WheelDowngrade::default();
    // Legacy pinch-expansion state for old peers (see pinch_for_send),
    // plus a shadow of the physical Ctrl hold: this stream sees every
    // key event reliably, so the shadow stays exact and a real held Ctrl
    // is never stolen by our synthetic one. (A session that STARTS with
    // Ctrl already held shadows false until the next press — the corner
    // heals on release and never sticks.)
    let mut pinch_held = false;
    let mut ctrl_shadow = false;
    let mut keep_alive = tokio::time::interval(Duration::from_secs(5));
    keep_alive.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    let mut watch_local_agent = clipboard.is_some();
    let mut local_offers = subscribe_local_clipboard_offers();
    let mut last_sent_offer = 0u64;
    if clipboard_enabled {
        let pending = local_offers.borrow().clone();
        if let Some(offer) = pending.filter(|offer| offer.generation > 0) {
            if forward_local_clipboard_offer(
                &mut send,
                &offer,
                clipboard_revision,
                clipboard_max_bytes,
            )
            .await?
            {
                last_sent_offer = offer.generation;
            }
        }
    }
    let result: Result<()> = loop {
        tokio::select! {
            biased;
            event = priority_rx.recv() => match event {
                // Releases bypass the barrier (see is_release): a dropped
                // release strands the hold on the receiver.
                Some(captured) if captured.event_id <= event_barrier && !captured.event.is_release() => continue,
                Some(captured) => {
                    // Drive-task heartbeat (see TASK_HEARTBEAT_MS).
                    stamp_task_heartbeat();
                    // ScrollLock restores local control immediately
                    // (consumed, never forwarded): the only key that can
                    // break a fullscreen takeover from the inside.
                    if is_scroll_lock_press(&captured.event) {
                        tracing::info!("ScrollLock pressed; restoring local control");
                        eprintln!("THEKVM_STATUS ended ScrollLock pressed — local control restored");
                        break Ok(());
                    }
                    if let InputEvent::Key(key) = captured.event {
                        if key.usage == HID_LEFT_CTRL {
                            ctrl_shadow = key.pressed;
                        }
                    }
                    let mut send_failed: Option<anyhow::Error> = None;
                    let reversed = apply_reverse_scroll(captured.event, reverse_scroll);
                    for expanded in pinch_for_send(
                        reversed,
                        peer_pinch,
                        ctrl_shadow,
                        &mut pinch_held,
                    ) {
                        // Same smooth->detent downgrade as the motion arm:
                        // overflow SmoothWheel parked on the priority queue
                        // must never cross raw to a pre-smooth peer (its
                        // decoder would reject the frame and kill the link).
                        let Some(outgoing) =
                            outgoing_wheel_event(expanded, peer_smooth, &mut wheel_debt)
                        else {
                            continue;
                        };
                        // Expanded synthetic Ctrl presses flow like any key
                        // (ordered with their wheels on this one reliable
                        // stream); native Pinch passes through untouched.
                        // Bounded like every other drive write (see
                        // send_input): an unbounded key write pends forever
                        // on a half-dead association with suppression held.
                        sequence = sequence.wrapping_add(1);
                        if let Err(error) = send_input(&connection, &mut send, sequence, outgoing).await {
                            send_failed = Some(error);
                            break;
                        }
                    }
                    if let Some(error) = send_failed {
                        break Err(error);
                    }
                }
                None => break Err(anyhow::anyhow!("priority input capture stopped")),
            },
            event = motion_rx.recv() => match event {
                Some(captured) if captured.event_id <= event_barrier && !captured.event.is_release() => continue,
                Some(captured) => {
                    // Drive-task heartbeat (see TASK_HEARTBEAT_MS).
                    stamp_task_heartbeat();
                    let reversed = apply_reverse_scroll(captured.event, reverse_scroll);
                    let Some(outgoing) =
                        outgoing_wheel_event(reversed, peer_smooth, &mut wheel_debt)
                    else {
                        continue;
                    };
                    sequence = sequence.wrapping_add(1);
                    // Pointer motion rides the motion lane when negotiated
                    // (own flow-control window and loss domain — a stalled
                    // motion packet never head-of-line-blocks keys). Wheel
                    // stays ordered with keys on the episode stream, but
                    // best-effort (120ms, then drop): a stalled stream drops
                    // a superseded scroll instead of wedging this loop
                    // behind a reliable press write while motion glides.
                    // Best-effort motion (freeze-proofing): a 120ms stall
                    // drops the delta instead of wedging this loop with
                    // suppression held; the next delta supersedes it.
                    let lane = match outgoing {
                        InputEvent::MouseMove { .. } => motion_send.as_mut(),
                        _ => None,
                    };
                    let send_result = match lane {
                        Some(motion) => {
                            send_motion_best_effort(motion, sequence, outgoing)
                                .await
                                .map(|_| ())
                        }
                        None => match outgoing {
                            InputEvent::MouseMove { .. } => {
                                send_motion_best_effort(&mut send, sequence, outgoing)
                                    .await
                                    .map(|_| ())
                            }
                            InputEvent::Wheel(_)
                            | InputEvent::SmoothWheel { .. } => {
                                send_motion_best_effort(&mut send, sequence, outgoing)
                                    .await
                                    .map(|_| ())
                            }
                            _ => {
                                send_input(&connection, &mut send, sequence, outgoing).await.map(|_| ())
                            }
                        },
                    };
                    if let Err(error) = send_result {
                        break Err(error);
                    }
                }
                None => break Err(anyhow::anyhow!("input capture stopped")),
            },
            change = receive_clipboard(clipboard, clipboard_enabled && watch_local_agent) => match change {
                Some(change) => {
                    match send_clipboard_change(
                        &mut send,
                        *clipboard_revision,
                        change,
                        clipboard_max_bytes,
                    )
                    .await
                    {
                        Ok(Some((revision, _))) => *clipboard_revision = revision,
                        Ok(None) => {}
                        Err(error) => break Err(error),
                    }
                }
                // The agent is gone. Stop watching it. Offers from the UI
                // and inbound pastes keep flowing.
                None => watch_local_agent = false,
            },
            offer_ready = local_offers.changed() => {
                if offer_ready.is_err() {
                    continue;
                }
                let offer = local_offers.borrow().clone();
                if let Some(offer) = offer
                    .filter(|offer| clipboard_enabled && offer.generation > last_sent_offer)
                {
                    match forward_local_clipboard_offer(
                        &mut send,
                        &offer,
                        clipboard_revision,
                        clipboard_max_bytes,
                    )
                    .await
                    {
                        Ok(true) => last_sent_offer = offer.generation,
                        Ok(false) => {}
                        Err(error) => break Err(error),
                    }
                }
            },
            remote = remote_message_rx.recv() => match remote {
                Some(WireMessage::ClipboardText { revision, text })
                    if clipboard_frame_current(clipboard_enabled, revision, remote_clipboard_revision) =>
                {
                    if text.len() as u64 > clipboard_max_bytes {
                        tracing::warn!(bytes = text.len(), "peer sent oversized clipboard text; dropped");
                    } else {
                        apply_inbound_clipboard(
                            clipboard,
                            &mut latest_clipboard,
                            &mut remote_clipboard_revision,
                            revision,
                            text,
                        )?;
                    }
                }
                Some(WireMessage::ClipboardStart {
                    revision,
                    total_bytes,
                    chunks,
                }) if clipboard_frame_current(clipboard_enabled, revision, remote_clipboard_revision) => {
                    if matches!(
                        clipboard_assembly.feed_start(
                            revision,
                            total_bytes,
                            chunks,
                            clipboard_max_bytes
                        ),
                        ClipboardFeed::Dropped
                    ) {
                        tracing::warn!(revision, total_bytes, "peer clipboard transfer refused (over cap or malformed header)");
                    }
                }
                Some(WireMessage::ClipboardChunk {
                    revision,
                    index,
                    data,
                }) if clipboard_frame_current(clipboard_enabled, revision, remote_clipboard_revision) => {
                    if matches!(
                        clipboard_assembly.feed_chunk(revision, index, &data),
                        ClipboardFeed::Dropped
                    ) {
                        tracing::warn!(revision, index, "peer clipboard transfer aborted (chunk mismatch)");
                    }
                }
                Some(WireMessage::ClipboardEnd { revision })
                    if clipboard_frame_current(clipboard_enabled, revision, remote_clipboard_revision) =>
                {
                    match clipboard_assembly.feed_end(revision) {
                        ClipboardFeed::Ready(text) => {
                            tracing::info!(bytes = text.len(), "peer clipboard transfer complete");
                            apply_inbound_clipboard(
                                clipboard,
                                &mut latest_clipboard,
                                &mut remote_clipboard_revision,
                                revision,
                                text,
                            )?;
                        }
                        ClipboardFeed::Dropped => {
                            tracing::warn!(revision, "peer clipboard transfer failed validation; dropped");
                        }
                        ClipboardFeed::Pending => {}
                    }
                }
                Some(WireMessage::ClipboardImage {
                    revision,
                    png_base64,
                    width,
                    height,
                }) if clipboard_frame_current(clipboard_enabled, revision, remote_clipboard_revision) => {
                    if png_base64.len() as u64 > clipboard_max_bytes {
                        tracing::warn!(bytes = png_base64.len(), "peer sent oversized clipboard image; dropped");
                    } else {
                        tracing::info!(bytes = png_base64.len(), "peer clipboard image received");
                        apply_inbound_clipboard_image(
                            clipboard,
                            &mut latest_image,
                            &mut remote_clipboard_revision,
                            revision,
                            ImagePaste {
                                png_base64,
                                width,
                                height,
                            },
                        )?;
                    }
                }
                Some(WireMessage::ClipboardImageStart {
                    revision,
                    total_bytes,
                    chunks,
                    width,
                    height,
                }) if clipboard_frame_current(clipboard_enabled, revision, remote_clipboard_revision) => {
                    if matches!(
                        image_assembly.feed_start(
                            revision,
                            total_bytes,
                            chunks,
                            width,
                            height,
                            clipboard_max_bytes
                        ),
                        ImageFeed::Dropped
                    ) {
                        tracing::warn!(revision, total_bytes, "peer clipboard image transfer refused (over cap or malformed header)");
                    }
                }
                Some(WireMessage::ClipboardImageChunk {
                    revision,
                    index,
                    data,
                }) if clipboard_frame_current(clipboard_enabled, revision, remote_clipboard_revision) => {
                    if matches!(
                        image_assembly.feed_chunk(revision, index, &data),
                        ImageFeed::Dropped
                    ) {
                        tracing::warn!(revision, index, "peer clipboard image transfer aborted (chunk mismatch)");
                    }
                }
                Some(WireMessage::ClipboardImageEnd { revision })
                    if clipboard_frame_current(clipboard_enabled, revision, remote_clipboard_revision) =>
                {
                    match image_assembly.feed_end(revision) {
                        ImageFeed::Ready(paste) => {
                            tracing::info!(bytes = paste.png_base64.len(), "peer clipboard image transfer complete");
                            apply_inbound_clipboard_image(
                                clipboard,
                                &mut latest_image,
                                &mut remote_clipboard_revision,
                                revision,
                                paste,
                            )?;
                        }
                        ImageFeed::Dropped => {
                            tracing::warn!(revision, "peer clipboard image transfer failed validation; dropped");
                        }
                        ImageFeed::Pending => {}
                    }
                }
                Some(_) => {}
                None => break Err(anyhow::anyhow!("peer clipboard stream closed")),
            },
            _ = keep_alive.tick() => {
                // Drive-task heartbeat (see TASK_HEARTBEAT_MS).
                stamp_task_heartbeat();
                // Bounded (freeze-proofing): an unbounded Ping pends
                // forever on a half-dead association and stalls this
                // whole loop behind it.
                match write_frame_bounded(
                    &mut send,
                    &WireMessage::Ping { nonce: sequence },
                    Duration::from_secs(2),
                )
                .await
                {
                    Ok(true) => {}
                    Ok(false) => break Err(anyhow::anyhow!("keep-alive ping stalled")),
                    Err(error) => break Err(error.into()),
                }
            }
            _ = &mut remote_closed_rx => {
                break Err(anyhow::anyhow!("peer closed the input session"));
            }
            _ = tokio::signal::ctrl_c() => {
                break Ok(());
            }
        }
    };

    // Cleanup is best-effort on a broken transport, but is always attempted
    // before the stream is closed so a normal stop cannot leave held input.
    let release_result = write_frame(&mut send, &WireMessage::ReleaseAll).await;
    let finish_result = send.finish();
    response_drain.abort();
    result?;
    release_result?;
    finish_result?;
    Ok(())
}

pub async fn run() -> Result<()> {
    let dir = data_dir();
    // Multi-monitor recognition (phase 1: detection + logging only —
    // per-monitor routing lands in a later phase). In the Windows
    // service (session 0) enumeration may see only the primary; the
    // session child publishes the full set in the geometry sidecar.
    {
        let displays = kvm_platform::display::enumerate_displays();
        if displays.is_empty() {
            tracing::info!(
                "display enumeration unavailable in this session (single-rect fallback)"
            );
        } else {
            let summary: Vec<String> = displays
                .iter()
                .map(|d| {
                    format!(
                        "{} {}x{}+{}+{}{} @{:.2}x",
                        d.key,
                        d.width,
                        d.height,
                        d.origin_x,
                        d.origin_y,
                        if d.primary { " primary" } else { "" },
                        d.scale
                    )
                })
                .collect();
            tracing::info!(
                count = displays.len(),
                monitors = %summary.join(", "),
                "displays enumerated"
            );
        }
    }
    // Deliberate-Disconnect bans survive restarts (see
    // ended_links.json): without this a restart resurrects a dead link
    // — now that recently seen inbound peers auto-dial-back.
    load_ended_links(&dir);
    load_paused_peers(&dir);
    // Station-side edge control runs as the desktop user (same machine,
    // service group): it must READ the system identity and peer book to
    // dial with the identity the peers already trust. Access is only ever
    // ADDED for the group (never removed from anyone): owner keeps full
    // control, the group gains read (+traverse on the directory). Sockets
    // and the audit trail keep their own tighter permissions (handled where
    // created).
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        if let Ok(metadata) = std::fs::metadata(&dir) {
            let mode = metadata.permissions().mode() | 0o050;
            if let Err(error) = std::fs::set_permissions(&dir, PermissionsExt::from_mode(mode)) {
                tracing::warn!(path = %dir.display(), %error, "cannot add daemon directory group access");
            }
        }
        for file in ["identity.key", "peers.json", "config.json"] {
            let path = dir.join(file);
            if let Ok(metadata) = std::fs::metadata(&path) {
                let mode = metadata.permissions().mode() | 0o040;
                if let Err(error) = std::fs::set_permissions(&path, PermissionsExt::from_mode(mode))
                {
                    tracing::warn!(path = %path.display(), %error, "cannot add daemon file group access");
                }
            }
        }
    }
    let config_path = dir.join("config.json");
    let mut config = if config_path.exists() {
        Config::load(&config_path).context("loading config")?
    } else {
        let config = Config::default();
        config
            .save(&config_path)
            .context("writing default config")?;
        config
    };
    // Machine connection policy wins over a stale per-user copy: a
    // UI-spawned fallback daemon (user data dir) must still auto-connect
    // and serve the greeter/lock screen exactly as the system service
    // was configured to — the per-user config.json predates those
    // choices (pairing-era defaults: pre-login off, auto-connect off),
    // which read as "does not auto-start / does not work at login" the
    // moment the system service was unreachable. Best-effort: an
    // unreadable system config (permissions) keeps the local flags.
    if dir != system_data_dir() {
        let machine_path = system_data_dir().join("config.json");
        match Config::load(&machine_path) {
            Ok(machine) => {
                let before = (
                    config.allow_prelogin_auto_connect,
                    config.auto_connect_enabled,
                    config.auto_connect_address.clone(),
                );
                config.overlay_machine_connection_flags(&machine);
                let after = (
                    config.allow_prelogin_auto_connect,
                    config.auto_connect_enabled,
                    config.auto_connect_address.clone(),
                );
                if before != after {
                    tracing::info!(
                        prelogin = after.0,
                        auto_connect = after.1,
                        address = ?after.2,
                        "adopted machine connection policy over the per-user config"
                    );
                }
            }
            Err(error) => {
                tracing::debug!(%error, path = %machine_path.display(), "machine config unavailable for connection-policy overlay; keeping local flags");
            }
        }
    }
    // A station that calls itself "unknown" poisons every pairing screen
    // ("Does unknown show the code…?"). Fresh installs that never received
    // an explicit name inherit the OS host name once, persisted, so later
    // role presses (read-modify-write) keep it instead of echoing "unknown".
    if config.device_name.trim().is_empty()
        || config.device_name.trim().eq_ignore_ascii_case("unknown")
    {
        if let Some(host) = os_host_name() {
            tracing::info!(from = %config.device_name, to = %host, "adopting host name as device name");
            config.device_name = host;
            if let Err(error) = config.save(&config_path) {
                tracing::warn!(%error, "cannot persist adopted device name");
            }
        }
    }
    // Real local geometry at startup (Deskflow getShape parity): every
    // Accepted/Hello advertisement and entry remap derives from this
    // layout. Sessionful daemons measure directly; headless ones keep
    // fallback until a child publishes the sidecar (see
    // truthful_local_geometry).
    if let Ok(Some((width, height))) = kvm_platform::capture::screen_size() {
        let local = config
            .layout
            .self_screen
            .or_else(|| config.layout.screens.first().map(|screen| screen.id));
        if let Some(id) = local {
            if config.layout.set_screen_size(id, width, height) {
                tracing::info!(width, height, "daemon measured local geometry");
            }
        }
    }

    let identity = Identity::load_or_create(&dir).context("creating identity")?;
    let listen_port = config.listen_port;
    let fingerprint = identity.fingerprint_hex();
    tracing::info!(fingerprint = %fingerprint, port = listen_port, "starting daemon");
    tracing::info!(mode = ?config.mode, device = %config.device_name, "loaded daemon config");
    let peers = PeerBook::load_or_create(&dir).context("loading peer book")?;
    // Default-on auto-connect: if `auto_connect_address` is not yet populated
    // in `config.json` but a paired peer already exists in `peers.json`, adopt
    // its address and ensure a valid two-screen layout exists so startup and
    // lockscreen auto-connect work out of the box.
    if config.auto_connect_enabled && config.mode != Mode::ClientOnly {
        let mut config_dirty = false;
        if config.auto_connect_address.is_none() {
            if let Some(addr) = peers
                .peers
                .iter()
                .find_map(|p| p.address.as_deref())
                .map(str::trim)
                .filter(|a| !a.is_empty())
            {
                config.auto_connect_address = Some(addr.to_owned());
                config_dirty = true;
            }
        }
        if config.layout.screens.len() < 2 {
            if let Some(peer) = peers.peers.first() {
                config.layout = kvm_core::Layout::pair_default(
                    &config.device_name,
                    &peer.name,
                    &peer.fingerprint_hex,
                );
                config_dirty = true;
            }
        }
        if config_dirty {
            let _ = config.save(&config_path);
        }
    }
    let allow_lock_screen = config.allow_lock_screen_control;
    let peers = Arc::new(tokio::sync::RwLock::new(peers));
    let configured_node_name = config.device_name.clone();
    let config = Arc::new(tokio::sync::RwLock::new(config));
    let (revoked_peers, _) = tokio::sync::broadcast::channel::<String>(16);
    let pairing_approvals = crate::control::PairingApprovals::default();
    let endpoint = transport::make_server_endpoint(&identity, listen_port)?;
    tracing::info!(port = listen_port, "listening for QUIC connections");
    let udp_motion_port = kvm_protocol::udp::udp_port(listen_port);
    tracing::info!(port = udp_motion_port, "listening for UDP motion");
    spawn_discovery_responder(
        identity.clone(),
        listen_port,
        configured_node_name,
        dir.clone(),
    );
    spawn_udp_motion_listener(udp_motion_port);
    spawn_presence_janitor(dir.clone());

    // Pre-warm receiver input devices/helpers in the background at service
    // startup so the very first incoming `Hello` pays zero setup latency.
    tokio::task::spawn_blocking(move || {
        #[cfg(target_os = "windows")]
        if std::env::args().any(|argument| argument == "--service") {
            crate::windows_helper::prewarm_input_helpers(allow_lock_screen);
        }
        #[cfg(target_os = "linux")]
        {
            let _ = allow_lock_screen;
            let _ = kvm_platform::inject::Injector::create();
        }
    });

    #[cfg(target_os = "windows")]
    if std::env::args().any(|argument| argument == "--service") {
        let controller_identity = identity.clone();
        let controller_peers = peers.clone();
        let controller_config_lock = config.clone();
        let controller_revoked_peers = revoked_peers.clone();
        tokio::spawn(async move {
            // Wait 8s at service start so an already-logged-in desktop UI
            // registers its `PresenceLease` before we spawn capture helpers.
            tokio::time::sleep(Duration::from_secs(8)).await;
            loop {
                // Only drive while the machine is unattended: nobody logged
                // in AND no desktop app. A closed app next to a logged-in
                // user means the user quit or killed it, and reconnecting
                // there is exactly the link that refuses to die. The whole
                // path is also opt-in now (allow_prelogin_auto_connect,
                // default OFF): at a fresh greeter/lock screen the local
                // user must always be able to drive THIS machine — the app
                // launch re-opens the link at login instead.
                // At a lock screen there is nobody to approve anything: the
                // service controller must drive in BOTH directions there,
                // exactly as it does at a fresh greeter. Only an actively
                // used desktop (or a live UI) suppresses it.
                if prelogin_must_yield() {
                    tokio::select! {
                        _ = shutdown_notifier().notified() => return,
                        _ = tokio::time::sleep(Duration::from_secs(2)) => continue,
                    }
                }
                let cfg = controller_config_lock.read().await.clone();
                let book = controller_peers.read().await.clone();
                // A controller pause is an app-run latch: it records a
                // deliberate Disconnect while a user was at the keyboard.
                // It is persisted, so a pause left over from a previous
                // logged-in session used to strand a station at the
                // greeter: nobody is there to press Connect, while the
                // pre-login opt-in below IS the user's standing instruction
                // to drive this machine at boot. This loop already only
                // runs while the machine is unattended or locked, so the
                // pause never gates the boot-time dial.
                let target_addr = if cfg.auto_connect_enabled
                    && cfg.allow_prelogin_auto_connect
                    && mode_allows_outgoing(cfg.mode)
                {
                    cfg.auto_connect_address
                        .clone()
                        .filter(|a| !a.trim().is_empty())
                        .or_else(|| {
                            book.peers
                                .iter()
                                .find_map(|p| p.address.clone())
                                .filter(|a| !a.trim().is_empty())
                        })
                        .or_else(|| {
                            (!book.peers.is_empty()).then(|| format!("0.0.0.0:{DEFAULT_PORT}"))
                        })
                } else {
                    None
                };
                if let Some(address) = target_addr {
                    if let Err(error) = run_windows_service_controller(
                        controller_identity.clone(),
                        controller_peers.clone(),
                        controller_revoked_peers.clone(),
                        address,
                        cfg.device_name.clone(),
                        cfg.allow_lock_screen_control,
                        cfg.mode,
                        local_screen_geometry(&cfg.layout),
                        cfg.reverse_scroll,
                        cfg.layout.clone(),
                        cfg.double_edge_style,
                    )
                    .await
                    {
                        tracing::warn!(%error, "Windows service controller stopped");
                    }
                }
                tokio::select! {
                    _ = shutdown_notifier().notified() => return,
                    _ = tokio::time::sleep(Duration::from_secs(2)) => {}
                }
            }
        });
    }

    #[cfg(target_os = "linux")]
    {
        let prelogin_peers = peers.clone();
        let prelogin_config = config.clone();
        let prelogin_dir = dir.clone();
        tokio::spawn(async move {
            let mut child_proc: Option<std::process::Child> = None;
            // The epoch this child minted/owns, and the daemon lease ids
            // that were live for it when the desktop app appeared. A
            // same-epoch dial-back replaces that lease, so a changed id is
            // proof the app now owns the link (killing the child is safe).
            let mut prelogin_epoch: Option<u64> = None;
            let mut handoff_leases: Option<Vec<u64>> = None;
            // Login handoff deadlines (see PreloginChildAction). The child
            // holds the live link, so it must outlive the instant the user
            // logs in and the desktop app is still starting.
            let mut app_handoff: Option<Instant> = None;
            let mut login_bridge: Option<Instant> = None;
            // Wait 3s at boot before starting pre-login capture so an
            // already-logging-in desktop UI can claim presence first.
            tokio::time::sleep(Duration::from_secs(3)).await;
            loop {
                tokio::select! {
                    _ = shutdown_notifier().notified() => {
                        if let Some(mut c) = child_proc.take() {
                            let _ = c.kill();
                            let _ = c.wait();
                        }
                        set_prelogin_link_id(None);
                        return;
                    }
                    _ = tokio::time::sleep(Duration::from_secs(2)) => {}
                }
                let present = ui_present();
                let cfg = prelogin_config.read().await.clone();
                let book = prelogin_peers.read().await.clone();
                // Pre-login means NOBODY is logged in. A logged-in user with
                // the app closed quit or killed it — that link stays dead
                // until they open the app again (which clears the pause).
                // Off by default: taking control of a machine nobody is
                // sitting at — at its greeter/lock screen — is a trap for
                // the local user, not a convenience. Only a deliberate
                // allow_prelogin_auto_connect opts a station in.
                // Locked console counts as unattended on both OSes: the
                // lock-screen opt-in is exactly the permission to drive a
                // machine nobody is sitting at.
                let interactive = interactive_session_active();
                let locked = screen_locked();
                let unattended = !present && (!interactive || locked);
                let target_address = cfg
                    .auto_connect_address
                    .clone()
                    .filter(|a| !a.trim().is_empty())
                    .or_else(|| {
                        book.peers
                            .iter()
                            .find_map(|p| p.address.clone())
                            .filter(|a| !a.trim().is_empty())
                    });
                // A persisted controller pause never gates this dial. It is an app-run
                // latch for a deliberate Disconnect while a user was at the
                // keyboard; at the greeter nobody is there to press Connect
                // again, and the pre-login opt-in below is the standing
                // instruction to drive this machine at boot. Honouring it
                // here is what stranded the machine one-way.
                let configured = cfg.auto_connect_enabled
                    && cfg.allow_prelogin_auto_connect
                    && cfg.allow_lock_screen_control
                    && mode_allows_outgoing(cfg.mode)
                    && target_address.is_some();
                let action =
                    prelogin_child_action(configured, unattended, present, interactive, locked);
                if action != PreloginChildAction::Run {
                    if let Some(mut c) = child_proc.take() {
                        let now = Instant::now();
                        let keep = match action {
                            // The app is here: its poll loop dials back on
                            // the live epoch, and that child's LinkLease
                            // replaces ours. Wait for that replacement
                            // instead of a fixed 8s: the desktop app can
                            // take tens of seconds to start (autologin,
                            // slow session, first-run window), and killing
                            // the child before its replacement lands is
                            // exactly the login-edge drop this handoff is
                            // meant to remove. The deadline is only a
                            // fallback for an app that never dials.
                            PreloginChildAction::Handoff => {
                                let first = app_handoff.is_none();
                                let deadline = *app_handoff
                                    .get_or_insert_with(|| now + Duration::from_secs(60));
                                if first {
                                    tracing::info!(
                                        "pre-login child kept briefly: handing the live link to the desktop app"
                                    );
                                }
                                let current =
                                    prelogin_epoch.map(outbound_lease_ids).unwrap_or_default();
                                if handoff_leases.is_none() && !current.is_empty() {
                                    // First sighting of the child's own
                                    // lease: remember it and wait for the
                                    // app's replacement.
                                    handoff_leases = Some(current);
                                    now < deadline
                                } else if handoff_leases
                                    .as_ref()
                                    .is_some_and(|held| held != &current)
                                {
                                    tracing::info!(
                                        "desktop app adopted the pre-login link; stopping the child"
                                    );
                                    false
                                } else {
                                    now < deadline
                                }
                            }
                            // The user just logged in and the desktop app
                            // has not registered presence yet. The pre-login
                            // child IS the live link right now; killing it
                            // immediately drops the peer mid-use and the
                            // daemon refuses the peer's redial until the app
                            // starts. Bridge that window (bounded, so a
                            // never-started app cannot leave a pre-login
                            // link up forever).
                            PreloginChildAction::Bridge => {
                                let first = login_bridge.is_none();
                                let deadline = *login_bridge
                                    .get_or_insert_with(|| now + Duration::from_secs(300));
                                if first {
                                    tracing::info!(
                                        "pre-login child kept across login: bridging until the desktop app starts"
                                    );
                                }
                                now < deadline
                            }
                            PreloginChildAction::Stop => false,
                            PreloginChildAction::Run => true,
                        };
                        if keep {
                            child_proc = Some(c);
                            continue;
                        }
                        tracing::info!(
                            "stopping pre-login auto-connect child (handoff complete or pre-login control disabled)"
                        );
                        let _ = c.kill();
                        let _ = c.wait();
                        prelogin_epoch = None;
                        set_prelogin_link_id(None);
                    }
                    app_handoff = None;
                    login_bridge = None;
                    handoff_leases = None;
                    continue;
                }
                app_handoff = None;
                login_bridge = None;
                handoff_leases = None;
                if let Some(c) = child_proc.as_mut() {
                    if let Ok(Some(_)) = c.try_wait() {
                        child_proc = None;
                        prelogin_epoch = None;
                        set_prelogin_link_id(None);
                    }
                }
                if child_proc.is_none() {
                    if let Ok(exe) = std::env::current_exe() {
                        // Mint the epoch here so the daemon can recognise
                        // the app's same-epoch dial-back by its lease id.
                        let epoch = mint_epoch_id();
                        let mut cmd = std::process::Command::new(exe);
                        cmd.arg("connect")
                            .arg("--link-id")
                            .arg(epoch.to_string())
                            .env("THEKVM_DATA_DIR", &prelogin_dir)
                            .env("THEKVM_DAEMON_DIR", &prelogin_dir)
                            .env("THEKVM_KEEP_EPOCH", "1")
                            .stdin(std::process::Stdio::null())
                            .stdout(std::process::Stdio::null())
                            .stderr(std::process::Stdio::null());
                        if let Some(addr) =
                            target_address.as_deref().filter(|a| !a.trim().is_empty())
                        {
                            cmd.arg(addr);
                        }
                        if let Ok(spawned) = cmd.spawn() {
                            tracing::info!("started pre-login lockscreen auto-connect child");
                            child_proc = Some(spawned);
                            prelogin_epoch = Some(epoch);
                            set_prelogin_link_id(Some(epoch));
                        }
                    }
                }
            }
        });
    }

    let control_config = config.clone();
    let control_peers = peers.clone();
    let control_dir = dir.clone();
    let control_fingerprint = fingerprint.clone();
    let started = Arc::new(Instant::now());
    let active_sessions = Arc::new(AtomicUsize::new(0));
    let control_active_sessions = active_sessions.clone();
    let control_started = started.clone();
    let audit_dir = dir.clone();
    // A receiver has one deterministic input owner at a time. Pairing and
    // discovery are still allowed concurrently, but two live controllers must
    // not race key/button state through the same virtual devices.
    let input_session_slot = Arc::new(tokio::sync::Semaphore::new(1));
    let control_revoked_peers = revoked_peers.clone();
    let control_pairing_approvals = pairing_approvals.clone();
    let control_log_dir = dir.clone();
    tokio::spawn(async move {
        control_lifecycle_log(&control_log_dir, "control server starting");
        match crate::control::run_server(
            control_dir,
            control_config,
            control_peers,
            control_active_sessions,
            control_fingerprint,
            control_started,
            control_revoked_peers,
            control_pairing_approvals,
        )
        .await
        {
            Ok(()) => control_lifecycle_log(&control_log_dir, "control server stopped cleanly"),
            Err(error) => {
                tracing::warn!(%error, "local daemon control server stopped");
                control_lifecycle_log(
                    &control_log_dir,
                    &format!("control server FAILED: {error:#}"),
                );
            }
        }
    });

    let process_signal = process_shutdown_signal();
    tokio::pin!(process_signal);
    loop {
        tokio::select! {
            _ = shutdown_notifier().notified() => {
                endpoint.close(0u32.into(), b"daemon shutdown");
                return Ok(());
            }
            _ = &mut process_signal => {
                shutdown_notifier().notify_waiters();
                endpoint.close(0u32.into(), b"daemon shutdown");
                return Ok(());
            }
            incoming = endpoint.accept() => {
                let Some(incoming) = incoming else { return Ok(()) };
                let peers = peers.clone();
                let config = config.clone();
                let audit_dir = audit_dir.clone();
                let input_session_slot = input_session_slot.clone();
                let revoked_peers = revoked_peers.clone();
                let pairing_approvals = pairing_approvals.clone();
                let active_sessions = active_sessions.clone();
                let local_fingerprint = fingerprint.clone();
                tokio::spawn(async move {
                    active_sessions.fetch_add(1, Ordering::Relaxed);
                    match incoming.await {
                        Ok(conn) => {
                            let remote = conn.remote_address();
                            if let Err(error) = handle_connection(
                                conn,
                                peers,
                                config,
                                &audit_dir,
                                input_session_slot,
                                revoked_peers,
                                pairing_approvals,
                                local_fingerprint,
                            )
                            .await
                            {
                                tracing::warn!(%remote, %error, "connection closed with error");
                            }
                        }
                        Err(error) => tracing::warn!(%error, "QUIC handshake failed"),
                    }
                    active_sessions.fetch_sub(1, Ordering::Relaxed);
                });
            }
        }
    }
}

fn spawn_discovery_responder(
    identity: Identity,
    listen_port: u16,
    node_name: String,
    dir: std::path::PathBuf,
) {
    tokio::spawn(async move {
        let socket = match tokio::net::UdpSocket::bind((
            std::net::Ipv4Addr::UNSPECIFIED,
            kvm_protocol::discovery::DISCOVERY_PORT,
        ))
        .await
        {
            Ok(socket) => socket,
            Err(error) => {
                tracing::warn!(%error, "LAN discovery responder unavailable");
                return;
            }
        };
        // Rebuilt per request from the live config file: a role change
        // (Both ways / Control other only / Be controlled only) shows up
        // in other machines' discovery lists without a daemon restart.
        // Encode failures fall back to the startup values, never silence.
        let fallback = kvm_protocol::discovery::encode_advertisement(
            &kvm_protocol::discovery::Advertisement {
                node_name: node_name.clone(),
                listen_port,
                fingerprint_hex: identity.fingerprint_hex(),
                mode: kvm_core::Mode::Bidirectional,
                kind: kvm_core::ClientKind::Desktop,
            },
        )
        .unwrap_or_default();
        let mut buffer = [0u8; 128];
        loop {
            let (length, source) = tokio::select! {
                _ = shutdown_notifier().notified() => return,
                received = socket.recv_from(&mut buffer) => match received {
                    Ok(result) => result,
                    Err(error) => {
                        tracing::warn!(%error, "LAN discovery responder stopped");
                        return;
                    }
                },
            };
            if kvm_protocol::discovery::is_request(&buffer[..length]) {
                let live = kvm_core::Config::load(&dir.join("config.json"))
                    .map(|config| {
                        kvm_protocol::discovery::encode_advertisement(
                            &kvm_protocol::discovery::Advertisement {
                                node_name: config.device_name.clone(),
                                listen_port: config.listen_port,
                                fingerprint_hex: identity.fingerprint_hex(),
                                mode: config.mode,
                                kind: kvm_core::ClientKind::Desktop,
                            },
                        )
                        .unwrap_or_default()
                    })
                    .unwrap_or_else(|_| fallback.clone());
                if live.is_empty() {
                    continue;
                }
                let _ = socket.send_to(&live, source).await;
            }
        }
    });
}

/// UDP fast-path motion listener: decrypts pointer motion sent by peers that
/// negotiated `udp_motion` over the QUIC verify and forwards each fresh delta
/// to the receiving episode's motion sink. It never injects: the episode
/// applies the delta through its single injector, so remote-cursor tracking,
/// edge-hop accumulation, the single-driver permit, and the input lease all
/// see UDP motion exactly like motion on the QUIC lanes. A bad packet is
/// dropped, never fatal; a peer without a registered key (no verify, banned
/// epoch, old version) or without a live episode simply has its motion
/// ignored while its QUIC stream still works.
fn spawn_udp_motion_listener(port: u16) {
    tokio::spawn(async move {
        let socket = match tokio::net::UdpSocket::bind((std::net::Ipv4Addr::UNSPECIFIED, port))
            .await
        {
            Ok(socket) => std::sync::Arc::new(socket),
            Err(error) => {
                tracing::warn!(%error, port, "UDP motion listener unavailable; motion stays on QUIC");
                return;
            }
        };
        tracing::info!(port, "UDP motion listener ready");
        let mut last_seq: std::collections::HashMap<[u8; 32], u64> =
            std::collections::HashMap::new();
        // Key -> fingerprint index (so a sink-generation change can
        // clear exactly that peer's sequence state) and the last sink
        // generation applied per fingerprint (see
        // bump_udp_sink_generation).
        let mut key_fingerprint: std::collections::HashMap<[u8; 32], String> =
            std::collections::HashMap::new();
        let mut sink_generations: std::collections::HashMap<String, u64> =
            std::collections::HashMap::new();
        let mut buffer = [0u8; 2048];
        let mut census = UdpMotionCensus::default();
        loop {
            let (length, _source) = tokio::select! {
                _ = shutdown_notifier().notified() => return,
                received = socket.recv_from(&mut buffer) => match received {
                    Ok(result) => result,
                    Err(error) => {
                        tracing::warn!(%error, "UDP motion listener stopped");
                        return;
                    }
                },
            };
            let datagram = &buffer[..length];
            census.received += 1;
            let Some((key, fingerprint_hex, frame)) = decode_udp_motion_from_keyring(datagram)
            else {
                census.decode_failed += 1;
                census.report();
                continue;
            };
            census.last_key_prefix = udp_key_prefix(&key);
            // New episode for this peer (sink re-registered): reset its
            // sequence space so a restarted sender's near-zero sequences
            // are accepted instead of reading stale against the old
            // incarnation's high-water mark forever.
            let generation = udp_sink_generation(&fingerprint_hex);
            if sink_generations.get(&fingerprint_hex).copied() != Some(generation) {
                sink_generations.insert(fingerprint_hex.clone(), generation);
                last_seq.retain(|key, _| {
                    key_fingerprint
                        .get(key)
                        .is_none_or(|fp| fp != &fingerprint_hex)
                });
                key_fingerprint.retain(|_, fp| fp != &fingerprint_hex);
            }
            key_fingerprint.insert(key, fingerprint_hex.clone());
            let seq = frame.sequence;
            // Sequence dedup: UDP is unordered; old or replayed motion is
            // dropped while the next fresh delta still glides the cursor.
            // Strictly newer, or a counter wrap (fresh epoch restarts).
            let accept = match last_seq.get(&key) {
                None => true,
                Some(last) => seq > *last || (*last > u64::MAX - 4096 && seq < 4096),
            };
            if !accept {
                census.stale += 1;
                census.report();
                continue;
            }
            last_seq.insert(key, seq);
            if last_seq.len() > 128 {
                // Bounded: drop an arbitrary stale entry.
                if let Some(old) = last_seq.keys().next().copied() {
                    last_seq.remove(&old);
                    key_fingerprint.remove(&old);
                }
            }
            // The owning episode injects this delta through its single
            // injector and tracks it in remote_cursor/hop state. When no
            // episode is registered (parked, ended, never drove) the
            // delta is dropped: no sink means no authorized drive here.
            if forward_udp_motion(&fingerprint_hex, frame) {
                census.forwarded += 1;
            } else {
                census.no_sink += 1;
            }
            census.report();
        }
    });
}

#[allow(clippy::too_many_arguments)]
async fn handle_connection(
    conn: quinn::Connection,
    peers: Arc<tokio::sync::RwLock<PeerBook>>,
    config: Arc<tokio::sync::RwLock<Config>>,
    audit_dir: &std::path::Path,
    input_session_slot: Arc<tokio::sync::Semaphore>,
    revoked_peers: tokio::sync::broadcast::Sender<String>,
    pairing_approvals: crate::control::PairingApprovals,
    local_fingerprint: String,
) -> Result<()> {
    let peer_fingerprint = peer_fingerprint(&conn)?;
    // Live fast-path registry: a local Disconnect sends LinkEnded over this
    // authenticated association instead of cold-dialling the peer.
    remember_peer_connection(&peer_fingerprint, &conn);
    let _live_guard = LiveConnectionGuard {
        fingerprint_hex: peer_fingerprint.clone(),
        stable_id: conn.stable_id(),
    };
    // One association, many episodes (Deskflow persistent-socket parity):
    // every bidirectional stream on this connection is dispatched on its
    // own — pairing once, then one input episode per stream — so a link
    // costs one handshake and each crossing costs one stream open
    // (milliseconds on LAN), never a cold dial. A bad stream ends that
    // stream, never the association.
    loop {
        let (mut send, mut recv) = match conn.accept_bi().await {
            Ok(streams) => streams,
            // The peer went away (child exited, network dropped): nothing
            // left to serve on this association.
            Err(_) => return Ok(()),
        };
        let mut revoked_rx = revoked_peers.subscribe();
        let first = match read_frame(&mut recv).await {
            Ok(Some(frame)) => frame,
            // A stream that dies before saying hello is just gone; the
            // next stream on the live association still gets served.
            Ok(None) => continue,
            Err(error) => {
                tracing::debug!(%error, "episode stream died before hello");
                continue;
            }
        };
        let local_config = config.read().await.clone();

        match first {
            WireMessage::PairRequest {
                node_name,
                fingerprint_hex,
                pairing_code,
                client_kind,
            } => {
                handle_pairing(
                    &conn,
                    &mut send,
                    &mut recv,
                    peers.clone(),
                    &peer_fingerprint,
                    pairing_approvals.clone(),
                    PairingRequest {
                        local_node_name: local_config.device_name.clone(),
                        node_name,
                        claimed_fingerprint: fingerprint_hex,
                        pairing_code,
                        client_kind,
                    },
                )
                .await?;
            }
            WireMessage::Hello(hello) => {
                // A fresh-epoch Hello is an explicit Connect from this peer:
                // lift any controller pause a previous Disconnect recorded,
                // so reconnecting after hanging up just works.
                if hello.link_id.is_some() {
                    resume_peer_controller(&peer_fingerprint);
                }
                // Per-stream containment: this async block is a return
                // boundary, so `bail!`, `return` and `?` end THIS episode
                // with a logged reason while the association loop above keeps
                // serving later streams.
                // The desktop app is the gate for ANY control channel:
                // with nobody listening for presence, NO link from the peer
                // is admitted — any pairing state, the greeter/lock screen,
                // or a freshly paired trusted peer. The machine is wholly
                // local until TheKVM is opened. Same rule on every OS.
                // One deliberate exception: a station that opted into
                // pre-login control (BOTH flags) is already driven at the
                // boot greeter by ITS OWN outbound pre-login dial; a pinned
                // peer's inbound Hello there is admitted too, so the peer
                // need not wait for a local login password. Untrusted
                // peers and attended machines (logged-in user or open app)
                // still refuse with the same message.
                if !ui_present() {
                    let prelogin_ok = prelogin_inbound_allowed(
                        &local_config,
                        peers.read().await.is_pinned(&peer_fingerprint),
                        !interactive_session_active() || screen_locked(),
                    );
                    if !prelogin_ok {
                        reject(
                        &mut send,
                        "the TheKVM app is not running on this computer; open it there and connect again",
                    )
                    .await?;
                        audit_event(
                        audit_dir,
                        &format!(
                            "session-rejected peer={peer_fingerprint} remote={} reason=local_app_not_running",
                            conn.remote_address(),
                        ),
                    );
                        bail!("incoming link refused: the local TheKVM app is not running");
                    }
                    tracing::info!(
                        peer = %peer_fingerprint,
                        "pre-login inbound admitted for deliberate opt-in station at greeter"
                    );
                    audit_event(
                        audit_dir,
                        &format!(
                            "session-admitted peer={peer_fingerprint} remote={} reason=prelogin_opt_in",
                            conn.remote_address(),
                        ),
                    );
                }
                let stream_result: Result<()> = async {
            let config_shared = config.clone();
            let config = local_config;
            // Live settings bridge (see refresh_live_edge_config): the
            // session follows edge discipline and placement edits made in
            // the app while it runs; identity stays as verified.
            let mut config_revision_seen =
                CONFIG_REVISION.load(std::sync::atomic::Ordering::Acquire);
            if !peers.read().await.is_pinned(&peer_fingerprint) {
                reject(&mut send, "peer is not paired").await?;
                bail!("untrusted peer fingerprint {peer_fingerprint}");
            }
            // Android clients never listen on a daemon port: every
            // address-healing / layout / auto-connect side effect below
            // is desktop-only. Fabricating a dialable 42110 address for
            // a phone made the UI dial-back into the void and wrote the
            // phone into the screen layout as a 1920x1080 peer.
            let peer_is_android = hello.client_kind == kvm_core::ClientKind::Android;
            // Heal the allowed-connections address from this verified
            // inbound connection: the peer's TLS fingerprint is pinned
            // (checked above), so its source IP is truth — record it at
            // the listen port (the wire source port is ephemeral) in
            // the LIVE book, so the UI's Allowed connections row shows
            // the current IP within one poll cycle, not after a restart.
            if !peer_is_android {
                let healed = std::net::SocketAddr::new(conn.remote_address().ip(), DEFAULT_PORT)
                    .to_string();
                let mut book = peers.write().await;
                let stale = book
                    .peers
                    .iter()
                    .find(|peer| peer.fingerprint_hex.eq_ignore_ascii_case(&peer_fingerprint))
                    .map(|peer| peer.address.as_deref() != Some(healed.as_str()))
                    .unwrap_or(false);
                if stale {
                    if let Some(peer) = book
                        .peers
                        .iter()
                        .find(|peer| {
                            peer.fingerprint_hex.eq_ignore_ascii_case(&peer_fingerprint)
                        })
                        .cloned()
                    {
                        if book
                            .pin_with_address(
                                peer.name.clone(),
                                peer_fingerprint.clone(),
                                Some(healed.clone()),
                            )
                            .is_ok()
                        {
                            tracing::info!(
                                peer = %peer_fingerprint,
                                address = %healed,
                                "allowed-connection address healed from verified inbound connection"
                            );
                        }
                    }
                }
            }
            // A local Disconnect latches "no reconnect" for this app run.
            // Without this gate the peer keeps auto-dialing us, so we end up
            // in the one-way state: they enter our desktop while our own
            // controller is stood down and cannot cross back.
            if peer_disconnected(&peer_fingerprint) {
                reject(
                    &mut send,
                    "this computer disconnected from you; restart TheKVM there or press Connect again",
                )
                .await?;
                audit_event(
                    audit_dir,
                    &format!(
                        "session-rejected peer={peer_fingerprint} remote={} reason=locally_disconnected",
                        conn.remote_address(),
                    ),
                );
                bail!("inbound link refused: locally disconnected until app restart");
            }
            // A banned epoch is a deliberate local Disconnect: reject the
            // stale redial so the dead link stays dead instead of
            // resurrecting as a zombie. The dialer's child exits on this
            // (it never retries a ban).
            if hello.link_id.is_some_and(link_ended) {
                reject(
                    &mut send,
                    "link ended by this computer; press Connect for a fresh link",
                )
                .await?;
                audit_event(
                    audit_dir,
                    &format!(
                        "session-rejected peer={peer_fingerprint} remote={} reason=link_ended",
                        conn.remote_address(),
                    ),
                );
                bail!("peer dialed banned link epoch {:?}", hello.link_id);
            }
            if !mode_allows_incoming(config.mode) {
                reject(&mut send, "this node is configured as controller-only").await?;
                bail!("incoming control is disabled by controller-only mode");
            }
            if !mode_allows_outgoing(hello.mode) {
                reject(&mut send, "peer is configured as receiver-only").await?;
                bail!("peer cannot initiate control from receiver-only mode");
            }
            // Pinned peers are cryptographically verified by their pinned TLS
            // certificate (`peer_fingerprint` checked above). When `auto_connect_enabled`
            // is true (the default), paired peers connect automatically across
            // restarts, shutdowns, and pre-login lockscreens without needing the
            // desktop app open or a second manual prompt.
            match hello.link_id {
                None => {
                    audit_event(
                        audit_dir,
                        &format!(
                            "link auto-passed peer={peer_fingerprint} remote={} reason=no_epoch_fixed_admin_path",
                            conn.remote_address(),
                        ),
                    );
                }
                Some(epoch) => {
                    let links = crate::control::link_approvals();
                    // A pinned peer on a deliberate pre-login station is
                    // already trusted: at the greeter there is nobody to
                    // approve a queued link, so it must never queue.
                    let prelogin_trusted = prelogin_inbound_allowed(
                        &config,
                        peers.read().await.is_pinned(&peer_fingerprint),
                        !interactive_session_active() || screen_locked(),
                    );
                    let known = config.auto_connect_enabled
                        || prelogin_trusted
                        || links.is_approved(&peer_fingerprint, epoch).await
                        || links.recently_paired(&peer_fingerprint).await;
                    let locally_initiated =
                        !known && outbound_epoch_live(&peer_fingerprint, epoch);
                    if !known && !locally_initiated && !ui_present() {
                        reject(
                            &mut send,
                            "the TheKVM app is not running on this computer; open it there and connect again",
                        )
                        .await?;
                        audit_event(
                            audit_dir,
                            &format!(
                                "session-rejected peer={peer_fingerprint} remote={} reason=local_app_not_running",
                                conn.remote_address(),
                            ),
                        );
                        bail!("incoming link refused: the local TheKVM app is not running");
                    }
                    if !known && !locally_initiated {
                        // The queued address MUST be dialable: the socket's
                        // remote is an ephemeral source port, and the
                        // approving side dials this address back for its
                        // reverse half. Queuing the ephemeral port dials
                        // death (timed-out forever) and wedges the session
                        // slot so the correct dial-back never fires — the
                        // one-way link where the approver can be driven but
                        // can never drive back. Same dialable rule as the
                        // live inbound registry below.
                        let dialable = {
                            let peer_book = peers.read().await;
                            dialable_peer_address(
                                &peer_book,
                                &peer_fingerprint,
                                &hello.node_name,
                                conn.remote_address(),
                            )
                        };
                        let request = kvm_protocol::control::PendingLink {
                            node_name: hello.node_name.clone(),
                            fingerprint_hex: peer_fingerprint.clone(),
                            address: dialable,
                            link_id: Some(epoch),
                        };
                        match links.register(request).await {
                            Ok(waiter) => {
                                tracing::info!(
                                    peer = %peer_fingerprint,
                                    epoch,
                                    "link awaiting local approval; no input flows until allowed"
                                );
                                // A vanished initiator must not park a row
                                // for the whole timeout (see pairing).
                                let approved = tokio::select! {
                                    _ = conn.closed() => {
                                        links.cancel(&peer_fingerprint, epoch).await;
                                        bail!("peer disconnected while its link awaited approval");
                                    }
                                    decision = waiter.wait() => decision?,
                                };
                                if !approved {
                                    reject(&mut send, "declined the link on this computer").await?;
                                    audit_event(
                                        audit_dir,
                                        &format!(
                                            "session-rejected peer={peer_fingerprint} remote={} reason=link_not_approved",
                                            conn.remote_address(),
                                        ),
                                    );
                                    bail!("link epoch {epoch} not approved by local user");
                                }
                            }
                            Err(error) => {
                                reject(&mut send, &format!("{error:#}")).await?;
                                audit_event(
                                    audit_dir,
                                    &format!(
                                        "session-rejected peer={peer_fingerprint} remote={} reason=link_approval_refused",
                                        conn.remote_address(),
                                    ),
                                );
                                bail!("link not approved: {error:#}");
                            }
                        }
                    } else if locally_initiated {
                        audit_event(
                            audit_dir,
                            &format!(
                                "link auto-passed peer={peer_fingerprint} remote={} link_id={epoch} reason=local_initiated_epoch",
                                conn.remote_address(),
                            ),
                        );
                    }
                }
            }
            // Effective grant: requested AND allowed. A downgrade (peer
            // asked, we did not opt in) stays an ordinary desktop session
            // instead of a rejection, so reverse control survives a
            // one-sided checkbox — with an audit line saying exactly that.
            let lock_screen_enabled =
                match validate_input_capability(&config, hello.lock_screen_requested) {
                    Ok(enabled) => enabled,
                    Err(error) => {
                        reject(&mut send, &error.to_string()).await?;
                        audit_event(
                            audit_dir,
                            &format!(
                                "session-rejected peer={peer_fingerprint} remote={} lock_screen_requested={} reason={error}",
                                conn.remote_address(),
                                hello.lock_screen_requested
                            ),
                        );
                        return Err(error);
                    }
                };
            if hello.lock_screen_requested && !lock_screen_enabled {
                audit_event(
                    audit_dir,
                    &format!(
                        "session-downgraded peer={peer_fingerprint} remote={} reason=lock_screen_not_allowed_locally",
                        conn.remote_address(),
                    ),
                );
                tracing::info!(
                    peer = %peer_fingerprint,
                    "peer requested lock-screen input; not allowed here, continuing as ordinary desktop session",
                );
            }

            // The input slot is taken lazily at the first PointerHandoff
            // on this stream (see below), not here: a verify handshake
            // that never drives must not hold the single-driver slot and
            // starve the episode that follows it on this same association.
            let mut input_permit: Option<tokio::sync::OwnedSemaphorePermit> = None;

            let peer_screen_geometry = hello.screen_geometry;
            // Receiver truth for THIS stream: the dialer's Hello carries
            // its measured dims — adopt them instead of the configured
            // fallback, or every tracking bound, hop bound, and warp map
            // below runs in a fantasy screen (entries clamped to wrong
            // heights, phantom mid-screen exits). Per-stream clone, so no
            // cross-stream races: each Hello re-teaches current truth.
            let mut config = config;
            // Hop, clamp, and handoff_for_motion all read THIS layout.
            // Entry remap already uses truthful dims; leaving the layout
            // at session-0 or stale size hops the cursor while it is
            // still mid-screen.
            apply_truthful_self_geometry(&mut config.layout);
            if let Some(geometry) = peer_screen_geometry
                .filter(|geometry| geometry.width >= 2 && geometry.height >= 2)
            {
                let adopted = config
                    .layout
                    .screens
                    .iter_mut()
                    .find(|screen| {
                        screen.peer_fingerprint.as_deref() == Some(peer_fingerprint.as_str())
                    })
                    .map(|screen| {
                        screen.width = geometry.width;
                        screen.height = geometry.height;
                        (geometry.width, geometry.height)
                    });
                match adopted {
                    Some((width, height)) => tracing::info!(
                        peer = %peer_fingerprint,
                        width,
                        height,
                        "receiver peer geometry adopted"
                    ),
                    None => tracing::info!(
                        peer = %peer_fingerprint,
                        "hello geometry matches no linked screen; keeping configured peer dims"
                    ),
                }
            }
            // Bound below at injector creation (after helper priming on
            // Windows): the Accepted advertisement must already carry
            // interactive-desktop truth, never session-0 fantasy.
            // Clipboard capability, the two halves of it kept apart on
            // purpose:
            //  * `clipboard_agent` = THIS process can watch/apply the OS
            //    clipboard (true in every user session, false for the
            //    headless system service);
            //  * `clipboard_enabled` = THIS MACHINE can land a peer paste,
            //    which the logged-in UI relay does for the service (see
            //    spawn_clipboard_relay / stash_inbound_clipboard).
            //
            // Advertising the AGENT as the capability was the reason
            // clipboard sync only ever worked one way: the headless
            // service answered Accepted{clipboard_enabled:false}, the
            // driver on the other machine negotiated clipboard=false and
            // therefore never sent a single paste — live or initial — so
            // the relay had nothing to take and the copy simply vanished.
            // The relay is part of the product on every desktop, so the
            // advertisement follows the MACHINE's capability and the
            // agent stays a local apply optimization.
            let clipboard_max_bytes = config.clipboard_max_bytes() as u64;
            let mut clipboard_agent = if config.clipboard_enabled && hello.clipboard_enabled {
                start_clipboard_agent(true, clipboard_max_bytes)
            } else {
                None
            };
            let clipboard_enabled = config.clipboard_enabled && hello.clipboard_enabled;
            // Read once, outside the select: the arm below borrows the
            // agent mutably, so asking the same Option inside the arm
            // would be a double borrow. Re-read by the arm's own `None`
            // case (the watch simply stops there).
            let mut clipboard_agent_present = clipboard_agent.is_some();
            // Open chunked-paste assembly for this association (see
            // ClipboardAssembly): bounded by the cap above.
            let mut clipboard_assembly = ClipboardAssembly::default();
            // Last paste applied from the peer (mirrors the connect
            // loop's copy; feeds the shared apply helper).
            let mut latest_clipboard: Option<String> = None;
            // Last image paste applied from the peer (mirrors text).
            let mut latest_image: Option<ImagePaste> = None;
            // Last file paste applied from the peer (mirrors text).
            let mut latest_files_association: Option<Vec<(String, Vec<u8>)>> = None;
            // Open chunked-IMAGE assembly alongside the text one.
            let mut image_assembly = ImageAssembly::default();
            // Open file-list assembly for this association.
            let mut files_assembly_association = FilesAssembly::new();
            // Provision the native receiver before advertising an accepted
            // session. Otherwise a missing /dev/uinput device or unavailable
            // Windows interactive helper can make the sender believe input is
            // live until the connection fails asynchronously.
            let mut injector = match ReceiverInjector::create(lock_screen_enabled)
                .context("create input injector")
            {
                Ok(injector) => injector,
                Err(error) => {
                    let reason = format!("receiver input unavailable: {error}");
                    let _ = reject(&mut send, &reason).await;
                    audit_event(
                        audit_dir,
                        &format!(
                            "session-rejected peer={peer_fingerprint} remote={} reason=receiver_input_unavailable",
                            conn.remote_address()
                        ),
                    );
                    return Err(error);
                }
            };
            // Prime interactive-desktop truth BEFORE advertising it: the
            // first session's Accepted geometry must already be truthful.
            // (Session children never prime — their own measure rules.)
            #[cfg(target_os = "windows")]
            {
                injector.prime_helper_dims();
            }
            // Bound here, after the Windows helper priming above: the
            // Accepted advertisement must already carry interactive-desktop
            // truth, never session-0 fantasy.
            let local_geometry = truthful_local_geometry(&config.layout);
            write_frame(
                &mut send,
            &WireMessage::Accepted {
                lock_screen_enabled,
                clipboard_enabled,
                screen_geometry: local_geometry,
                // This daemon injects high-resolution touchpad scroll.
                smooth_scroll: true,
                // Raw pinch gestures are handled on receipt: natively via
                // OS-level gesture injection on Windows, via a local
                // Ctrl+wheel fallback elsewhere.
                pinch_zoom: true,
                // Pointer motion rides its own lane when the sender opens
                // one (see open_episode_stream); keys, buttons, wheel and
                // gestures stay ordered on this episode stream.
                motion_lane: true,
                // UDP fast-path motion when the sender asked for it on a
                // link with an epoch to derive the key from. The key is
                // registered below so the UDP listener can decrypt motion.
                udp_motion: hello.udp_motion && hello.link_id.is_some(),
                // Overshoot wirepoints accepted exactly as offered.
                overshoot_entry: hello.overshoot_entry,
            },
            )
            .await?;
            audit_event(
                audit_dir,
                &format!(
                    "session-accepted peer={peer_fingerprint} remote={} lock_screen_requested={} lock_screen_enabled={lock_screen_enabled}",
                    conn.remote_address(),
                    hello.lock_screen_requested
                ),
            );
            // Correlates with the sender's handoff line: an accept with no
            // motion after it means the peer died before driving (or never
            // drove), not that the handshake failed.
            tracing::info!(
                peer = %peer_fingerprint,
                remote = %conn.remote_address(),
                clipboard_offer = hello.clipboard_enabled,
                clipboard_agent = clipboard_agent.is_some(),
                clipboard_relay = clipboard_agent.is_none(),
                "input session accepted",
            );
            // Publish the live inbound link FIRST, before the motion-lane
            // wait below: the station-side UI arms its half of the link
            // from this registry (it never dialed), and hangs the link up
            // from here too. A lane that never arrives must NEVER make an
            // accepted handshake invisible — an unregistered session is a
            // station that stays dark and a dial-back that never fires
            // (one side Connects, the other never syncs, crossings die
            // with it). The address MUST be dialable: the socket's remote
            // address is an ephemeral source port that accepts no
            // connections (dialling it back was why Both-ways return
            // control never worked), so prefer the peer book's saved
            // daemon address and otherwise the inbound IP on the standard
            // daemon port.
            let dialable = if peer_is_android {
                // Display-only (ephemeral source): never dialed back.
                conn.remote_address().to_string()
            } else {
                let peer_book = peers.read().await;
                dialable_peer_address(
                    &peer_book,
                    &peer_fingerprint,
                    &hello.node_name,
                    conn.remote_address(),
                )
            };
            if !peer_is_android {
                let mut peer_book = peers.write().await;
                let need_update = peer_book
                    .peers
                    .iter()
                    .find(|p| p.fingerprint_hex == peer_fingerprint)
                    .is_none_or(|p| {
                        p.address.as_deref() != Some(dialable.as_str())
                            || (!hello.node_name.trim().is_empty() && p.name != hello.node_name)
                    });
                if need_update {
                    let name = if hello.node_name.trim().is_empty() {
                        format!("peer-{}", &peer_fingerprint[..8])
                    } else {
                        hello.node_name.clone()
                    };
                    let _ = peer_book.pin_with_address(
                        name,
                        peer_fingerprint.clone(),
                        Some(dialable.clone()),
                    );
                }
            }
            {
                let mut shared_cfg = config_shared.write().await;
                let mut cfg_changed = false;
                if !peer_is_android
                    && shared_cfg.auto_connect_enabled
                    && shared_cfg.mode != Mode::ClientOnly
                    && shared_cfg.auto_connect_address.as_deref() != Some(dialable.as_str())
                {
                    shared_cfg.auto_connect_address = Some(dialable.clone());
                    cfg_changed = true;
                }
                if !peer_is_android && shared_cfg.layout.screens.len() < 2 {
                    let peer_label = if hello.node_name.trim().is_empty() {
                        format!("peer-{}", &peer_fingerprint[..8])
                    } else {
                        hello.node_name.clone()
                    };
                    shared_cfg.layout = kvm_core::Layout::pair_default(
                        &shared_cfg.device_name,
                        &peer_label,
                        &peer_fingerprint,
                    );
                    config.layout = shared_cfg.layout.clone();
                    apply_truthful_self_geometry(&mut config.layout);
                    cfg_changed = true;
                }
                if cfg_changed {
                    let _ = shared_cfg.save(&audit_dir.join("config.json"));
                    bump_config_revision();
                }
            }
            let (
                link_id,
                mut link_drop,
                link_input_events,
                link_driving,
                link_last_input,
            ) = register_inbound_link(
                &peer_fingerprint,
                &hello.node_name,
                &dialable,
                hello.client_kind,
                hello.link_id,
            );
            // UDP fast-path motion: when both sides negotiated it on a link
            // with an epoch, derive the session key from the authenticated
            // verify (both fingerprints + epoch) so the UDP listener can
            // decrypt motion without a second ceremony.
            let udp_motion_active = hello.udp_motion && hello.link_id.is_some();
            if let (true, Some(epoch)) = (hello.udp_motion, hello.link_id) {
                let key = register_udp_motion_key(
                    &local_fingerprint,
                    &peer_fingerprint,
                    epoch,
                    lock_screen_enabled,
                );
                tracing::info!(
                    peer = %peer_fingerprint,
                    link = epoch,
                    key = %udp_key_prefix(&key),
                    "udp motion key registered"
                );
            }
            // Every UDP delta for this peer is delivered into THIS
            // episode's loop (see the select arm below), never injected
            // from the listener: only here does motion share the single
            // injector, the remote-cursor/hop tracking that decides edge
            // handoffs, the single-driver permit, and the lease stamp.
            // The guard unregisters on drop (park, end, panic).
            let _udp_motion_guard;
            let mut udp_motion_rx;
            if udp_motion_active {
                let (guard, receiver) = register_udp_motion_sink(&peer_fingerprint);
                _udp_motion_guard = Some(guard);
                udp_motion_rx = Some(receiver);
            } else {
                _udp_motion_guard = None;
                udp_motion_rx = None;
            }
            // One face per machine: the verified live fingerprint retires
            // same-named ghosts (the service-cert vs user-cert split), so
            // the book converges instead of flapping.
            retire_ghost_identities(
                &peers,
                &data_dir(),
                &hello.node_name,
                &peer_fingerprint,
                audit_dir,
            )
            .await;
            // Panic-safe: the guard unregisters even when the session below
            // dies abnormally, so no ghost entry can fool the station UI.
            let _link_guard = InboundLinkGuard {
                fingerprint_hex: peer_fingerprint.clone(),
                id: link_id,
            };
            // Reverse-path pointer: our half is live, but WE can never dial
            // theirs — their UI must dial back (MWB arming). If the peer
            // never drives, this line plus their ui.log names the gate:
            // peer UI not running, peer in Be-controlled-only mode, or our
            // mode blocking incoming (controller-only).
            tracing::info!(
                peer = %peer_fingerprint,
                node = %hello.node_name,
                "inbound link live; waiting for the peer's dial-back for two-way edge",
            );
            // Motion-lane accept (see open_episode_stream): the sender
            // opens its lane right after reading our Accepted and primes
            // it with a Ping frame so QUIC transmits the unidirectional
            // STREAM header immediately. We accept the lane LAZILY inside
            // the session select loop below instead of blocking here:
            // in Quinn, `open_uni()` sends no wire frame until bytes are
            // written, so blocking here before the loop stalled
            // PointerHandoff (the entry cursor warp!) for 10 full seconds
            // and then timed out `motion_recv` to `None`, sending every
            // subsequent trackpad scroll event on `motion_send` into a
            // black hole. Accepting inside `select!` processes
            // PointerHandoff in 0ms and accepts the lane whenever its
            // first byte arrives.
            let mut motion_recv: Option<quinn::RecvStream> = None;
            let mut motion_lane_closed = !hello.motion_lane;
            let mut seen_sequences = BTreeSet::new();
            let mut motion_sequence = MotionSequence::default();
            // Cross-lane ordering barrier: highest sequence of any
            // non-motion packet processed on the episode stream. Motion
            // arriving later on UDP/lane/datagram lanes with seq <= this
            // predates that click/key and must not move the cursor after
            // it (see process_remote_input).
            let mut stream_barrier_seq: u64 = 0;
            let mut last_activity = Instant::now();
            // Edge return parks the episode: the driver sends ReleaseAll
            // and keeps pinging, so this session must become explicitly
            // IDLE (no injected state, no single-driver slot, late motion
            // datagrams fenced) instead of reading as a live drive held
            // open by heartbeats. The next PointerHandoff revives it.
            let mut remote_idle = false;
            // Why this session ended, for the census line below: a bare
            // motion/wheel/smooth count cannot tell "peer went away" from
            // "we killed it", and that distinction is the whole reverse-
            // direction diagnosis (Mint driving Windows dies in ms).
            let mut end_reason = "unknown";
            // Per-session input census for the end-of-session journal line:
            // proves what actually arrived (motion vs detent vs smooth).
            let mut motion_count = 0u64;
            let mut wheel_count = 0u64;
            let mut smooth_count = 0u64;
            // Click/key flow proof: motion arriving while buttons never
            // do is the whole "moves but won't click" freeze class, and
            // until now no counter separated "never sent" from "dropped
            // on receipt" for either.
            let mut button_count = 0u64;
            let mut key_count = 0u64;
            let mut applied_motion = AppliedMotion::default();
            // Receiver-side drop census: motion datagrams that arrived but
            // were discarded (duplicate sequence vs stale ordering). Logged
            // at session end next to motion_count, so "warp lands, cursor
            // never tracks" names its dropping line instead of guessing.
            let mut dropped_duplicate = 0u64;
            let mut dropped_stale = 0u64;
            // Datagrams dropped because another input session already holds
            // the single-driver slot: without this, motion datagrams inject
            // while stream clicks die on input_session_busy — the exact
            // "cursor moves but clicks dead" split. Gated below so both die
            // together (loudly) instead of misleadingly half-working.
            let mut dropped_busy = 0u64;
            // Datagrams that decoded cleanly off the association socket:
            // received>0 with motion=0 names the drop logic; received=0
            // with sender datagrams_sent>0 names the wire/task; the warn
            // below counts undecodable payloads separately.
            let mut datagrams_received = 0u64;
            // Fresh deltas delivered by the UDP motion listener into this
            // episode's sink: udp_frames=0 with sender udp_packets_sent>0
            // names the key/sink gate instead of guessing.
            let mut udp_frames = 0u64;
            let mut remote_screen = None;
            let mut remote_cursor = None;
            // Push-through run for the stateless receiver hop (same
            // EDGE_PUSH_PX the stateful router demands): one stray motion
            // datagram must never end the episode — sustained outward
            // overflow on one edge earns the HandoffRequest. Reset below
            // whenever motion comes back inside.
            let mut hop_edge: Option<kvm_core::Edge> = None;
            let mut hop_accum: i64 = 0;
            // Hop-accumulator floor for the CURRENT entry: 0 for
            // overshoot-negotiated peers (virtual == tracked), -96 for
            // legacy peers whose sender-virtual sits 96px inside the
            // snapped entry (the debit restores the deleted buffer so
            // the hop cannot fire ~96px early). Set at every
            // PointerHandoff; inside-motion resets restore it.
            let mut hop_floor: i64 = 0;
            // OUR synthetic pinch-zoom Ctrl hold for THIS session's
            // opt-in page-zoom fallback (see handle_inbound_pinch):
            // pressed on gesture start, released on gesture end. Never
            // touches a physically held Ctrl, and never survives the
            // session (the teardown release_all frees it anyway).
            let mut recv_pinch_held = false;
            // Session X display for the touch anchor (see
            // handle_inbound_pinch): resolved once per session, because
            // the headless service carries no $DISPLAY of its own and
            // the sidecar is per-boot truth, not per-event work.
            let recv_display = receiver_display();
            // Lock-screen native reclaim (see NativeReclaim): when this
            // session may drive a locked console and nobody logged-in owns
            // capture (no UI child, no service-controller stream), arm a
            // PASSIVE capture proxy so native input at the lock screen can
            // reclaim the machine from this inbound drive. Passive means
            // exclusive stays false: native events still land locally,
            // the proxy only observes. One capture owner at a time — the
            // arm stands down the moment the controller or a UI child
            // takes over (see the arm below).
            let mut native_proxy: Option<NativeCaptureProxy> = None;
            let mut native_reclaim = NativeReclaim::default();
            #[cfg(target_os = "windows")]
            if lock_screen_enabled && !ui_present() && !service_controller_active() {
                match tokio::task::spawn_blocking(|| {
                    crate::windows_helper::ServiceCaptureProxy::create(true)
                })
                .await
                {
                    Ok(Ok(proxy)) => {
                        tracing::info!(
                            peer = %peer_fingerprint,
                            "lock-screen native reclaim armed"
                        );
                        native_proxy = Some(proxy);
                    }
                    Ok(Err(error)) => {
                        tracing::warn!(%error, "lock-screen native reclaim proxy unavailable; session proceeds without it");
                    }
                    Err(error) => {
                        tracing::warn!(%error, "lock-screen native reclaim proxy task failed; session proceeds without it");
                    }
                }
            }
            let mut clipboard_revision = 0u64;
            let mut remote_clipboard_revision = 0u64;
            let mut local_offers = subscribe_local_clipboard_offers();
            let mut last_sent_offer = 0u64;
            if clipboard_enabled {
                let pending = local_offers.borrow().clone();
                if let Some(offer) = pending.filter(|offer| offer.generation > 0) {
                    if forward_local_clipboard_offer(
                        &mut send,
                        &offer,
                        &mut clipboard_revision,
                        clipboard_max_bytes,
                    )
                    .await?
                    {
                        last_sent_offer = offer.generation;
                    }
                }
            }
            let mut lease_check = tokio::time::interval(Duration::from_secs(5));
            lease_check.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
            // Hot-path stall detector for the receiver: a blocking injector
            // write or a wedged clipboard apply shows up as a gap between
            // loop iterations, logged with its size instead of being felt
            // as an unexplained periodic glitch.
            let mut hot_stamp = Instant::now();
            let session_result: Result<()> = loop {
                if !remote_idle {
                    let now = Instant::now();
                    let stalled = now.saturating_duration_since(hot_stamp);
                    if stalled >= Duration::from_millis(100) {
                        tracing::warn!(
                            stalled_ms = stalled.as_millis().min(u128::from(u64::MAX)) as u64,
                            "receiver input loop stalled; injected input was delayed"
                        );
                    }
                    hot_stamp = now;
                } else {
                    hot_stamp = Instant::now();
                }
                tokio::select! {
                    // Biased toward the authenticated episode stream:
                    // without it, tokio picks arms randomly and a UDP /
                    // motion-lane flood can starve queued clicks/keys
                    // for many iterations (double-click windows blown).
                    biased;
                    message = read_frame(&mut recv) => {
                        let Some(message) = message.inspect_err(|error| {
                            end_reason = "stream read failed";
                            let _ = error;
                        })?
                        else {
                            end_reason = "peer finished the stream";
                            break Ok(());
                        };
                        last_activity = Instant::now();
                        injector.ensure_session()?;
                        match message {
                            WireMessage::MeshConfig(mesh) => {
                                // Distributed by the controller: rebuild this
                                // machine's layout from the shared 5x3 grid.
                                // Admission above already proved the sender is
                                // a pinned peer, so this is trusted config.
                                if let Err(error) = apply_mesh_config(&mesh, &config_shared).await {
                                    tracing::warn!(%error, "mesh configuration from controller rejected");
                                }
                            }
                            WireMessage::StateSync(state) => {
                                // Single-driver gate: a sync releases and
                                // re-presses held controls, so it must never
                                // run for a second controller while another
                                // holds the slot. First sync claims lazily
                                // (the fixed-peer adoption point).
                                if input_permit.is_none() {
                                    match input_session_slot.clone().try_acquire_owned() {
                                        Ok(permit) => {
                                            input_permit = Some(permit);
                                            link_driving.store(
                                                true,
                                                std::sync::atomic::Ordering::Relaxed,
                                            );
                                        }
                                        Err(_) => {
                                            dropped_busy += 1;
                                            tracing::warn!(
                                                dropped_busy,
                                                "dropping state sync: another input session already controls this node"
                                            );
                                            continue;
                                        }
                                    }
                                }
                                sync_state(&state)?;
                                injector.sync_state(&state)?;
                            }
                            WireMessage::TextInput { text, paste, seq } => {
                                // Controller-only client (Android typing bar).
                                // Typing is drive activity like any other
                                // input: it claims the permit and revives a
                                // parked association (the old remote_idle
                                // drop made type-first-after-park text vanish
                                // silently — the phone cleared its field and
                                // the desktop never saw a character). Every
                                // outcome is acked when the sender sequenced
                                // the frame, so the phone keeps the text on
                                // failure instead of losing it.
                                let mut text_ok = false;
                                if input_permit.is_none() {
                                    match input_session_slot.clone().try_acquire_owned() {
                                        Ok(permit) => {
                                            input_permit = Some(permit);
                                            link_driving.store(
                                                true,
                                                std::sync::atomic::Ordering::Relaxed,
                                            );
                                        }
                                        Err(_) => {
                                            dropped_busy += 1;
                                            tracing::warn!(
                                                dropped_busy,
                                                chars = text.chars().count(),
                                                "text input not delivered: another input session already controls this node"
                                            );
                                        }
                                    }
                                }
                                if input_permit.is_some() {
                                    // The system-service text path used to
                                    // run with no display and no seeded
                                    // cookie for the whole episode (the
                                    // sidecar is per-boot truth — recompute
                                    // per text) and never seeded XAUTHORITY
                                    // at all: Android sends no handoff, so
                                    // seeding never ran and XTest typing
                                    // deterministically failed as a service.
                                    seed_android_anchor(
                                        &mut injector,
                                        &mut remote_screen,
                                        &mut remote_cursor,
                                        &mut hop_edge,
                                        &mut hop_accum,
                                        &mut hop_floor,
                                        &config.layout,
                                        peer_is_android,
                                        recv_display.as_deref(),
                                    );
                                    #[cfg(target_os = "linux")]
                                    seed_session_xauthority();
                                    let mut text_display =
                                        receiver_display().or_else(|| recv_display.clone());
                                    #[cfg(target_os = "linux")]
                                    if text_display.is_none() {
                                        text_display = Some(":0".to_string());
                                    }
                                    // A failed injection must NOT end the session:
                                    // the phone would drop back to its device list
                                    // and every later gesture would look dead.
                                    match injector.send_text(
                                        &text,
                                        paste,
                                        text_display.as_deref(),
                                    ) {
                                        Ok(()) => {
                                            key_count += text.chars().count() as u64;
                                            text_ok = true;
                                        }
                                        Err(error) => {
                                            tracing::warn!(%error, chars = text.chars().count(), "text injection failed; session stays up");
                                        }
                                    }
                                    remote_idle = false;
                                    note_inbound_activity(&link_input_events, &link_last_input);
                                }
                                if seq > 0 {
                                    if let Err(error) = write_frame(
                                        &mut send,
                                        &WireMessage::TextResult { seq, ok: text_ok },
                                    )
                                    .await
                                    {
                                        tracing::warn!(%error, "text result ack failed; session stays up");
                                    }
                                }
                            }
                            WireMessage::Input(packet) => {
                                // Single-driver gate (same lazy claim as the
                                // datagram/UDP arms): stream input from a
                                // second controller must never inject
                                // alongside the permit holder. The first
                                // frame claims — the deliberate adoption
                                // point for fixed-peer drivers and Android
                                // clients, which send no PointerHandoff;
                                // claiming also raises the live-drive
                                // signal (link_driving) for them.
                                if input_permit.is_none() {
                                    match input_session_slot.clone().try_acquire_owned() {
                                        Ok(permit) => {
                                            input_permit = Some(permit);
                                            link_driving.store(
                                                true,
                                                std::sync::atomic::Ordering::Relaxed,
                                            );
                                            // Android absolute anchoring:
                                            // seed tracked placement at the
                                            // visible cursor so phone motion
                                            // bypasses receiver ballistics
                                            // (see android_anchor_seed).
                                            seed_android_anchor(
                                                &mut injector,
                                                &mut remote_screen,
                                                &mut remote_cursor,
                                                &mut hop_edge,
                                                &mut hop_accum,
                                                &mut hop_floor,
                                                &config.layout,
                                                peer_is_android,
                                                recv_display.as_deref(),
                                            );
                                        }
                                        Err(_) => {
                                            dropped_busy += 1;
                                            if dropped_busy == 1
                                                || dropped_busy.is_multiple_of(100)
                                            {
                                                tracing::warn!(
                                                    dropped_busy,
                                                    "dropping stream input: another input session already controls this node"
                                                );
                                            }
                                            continue;
                                        }
                                    }
                                }
                                match packet.event {
                                    InputEvent::MouseMove { .. } => motion_count += 1,
                                    InputEvent::Wheel(_) => wheel_count += 1,
                                    InputEvent::SmoothWheel { .. } => smooth_count += 1,
                                    InputEvent::MouseButton { .. } => button_count += 1,
                                    InputEvent::Key(_) => key_count += 1,
                                    // Wire-native pinch (see above): gestures
                                    // render per-OS, never through the
                                    // pointer/key path.
                                    InputEvent::Pinch { .. } | InputEvent::PinchEnd => {
                                        smooth_count += 1;
                                    }
                                }
                                // Input after a park means the peer is
                                // driving again even if its Handoff frame
                                // has not landed yet (compat with drivers
                                // that resume without one).
                                remote_idle = false;
                                // Live inbound-drive signal for the drive
                                // loop's yield probe (see
                                // snapshot_inbound_inputs): every stream
                                // input message is peer-injected input by
                                // construction (handshakes, pings, clipboard
                                // and state sync never take this branch).
                                note_inbound_activity(&link_input_events, &link_last_input);
                                // Wire-native pinch (0.9.34+ peers): never
                                // reaches process_remote_input — it is a
                                // gesture, not pointer/key state, and the
                                // rendering differs per OS (see
                                // handle_inbound_pinch).
                                if matches!(
                                    packet.event,
                                    InputEvent::Pinch { .. } | InputEvent::PinchEnd
                                ) {
                                    handle_inbound_pinch(
                                        packet.event,
                                        &mut injector,
                                        &mut recv_pinch_held,
                                        recv_display.as_deref(),
                                    )?;
                                    continue;
                                }
                                refresh_live_edge_config(
                                    &mut config,
                                    &config_shared,
                                    &mut config_revision_seen,
                                )
                                .await;
                                if !matches!(
                                    packet.event,
                                    InputEvent::MouseMove { .. }
                                        | InputEvent::Wheel(_)
                                        | InputEvent::SmoothWheel { .. }
                                ) {
                                    stream_barrier_seq =
                                        stream_barrier_seq.max(packet.sequence);
                                }
                                if process_remote_input(
                                    DatagramInput {
                                        sequence: packet.sequence,
                                        event: packet.event,
                                    },
                                    &config,
                                    &mut injector,
                                    &mut send,
                                    &mut remote_screen,
                                    &mut remote_cursor,
                                    &mut seen_sequences,
                                    &mut motion_sequence,
                            &mut stream_barrier_seq,
                                    peer_screen_geometry,
                                    &mut hop_edge,
                                    &mut hop_accum,
                                    hop_floor,
                                    peer_is_android,
                                    &mut dropped_duplicate,
                                    &mut dropped_stale,
                                    &mut applied_motion,
                                    lock_screen_enabled,
                                )
                                .await?
                                {
                                    end_reason = "peer requested the session end";
                                    break Ok(());
                                }
                            }
                            WireMessage::PointerHandoff {
                                screen_id,
                                target_name,
                                x,
                                y,
                                screen_geometry,
                            } => {
                                // A handoff IS inbound drive intent (the peer
                                // takes the cursor), so it feeds the same
                                // live-drive signal as input frames (see
                                // snapshot_inbound_inputs): a peer that opens
                                // a drive and then sits still must still
                                // pre-empt our outbound drive within one
                                // probe — otherwise both sides sit
                                // suppressed with no input flowing anywhere
                                // (the dual-drive freeze). Baselines absorb
                                // older handoffs, so only a handoff DURING
                                // our drive fires.
                                note_inbound_activity(&link_input_events, &link_last_input);
                                // A handoff is the resume edge of a parked
                                // episode: leave idle and re-claim the slot.
                                remote_idle = false;
                                // Lazy single-driver slot: the first handoff
                                // on this stream claims it; a second live
                                // driver is rejected on THIS stream (the
                                // association stays up for the next one).
                                // The permit lives until the stream ends.
                                if input_permit.is_none() {
                                    match input_session_slot.clone().try_acquire_owned() {
                                        Ok(permit) => input_permit = Some(permit),
                                        Err(_) => {
                                            reject(
                                                &mut send,
                                                "another input session already controls this node",
                                            )
                                            .await?;
                                            audit_event(
                                                audit_dir,
                                                &format!(
                                                    "session-rejected peer={peer_fingerprint} remote={} reason=input_session_busy",
                                                    conn.remote_address()
                                                ),
                                            );
                                            bail!("another input session already controls this node");
                                        }
                                    }
                                }
                                // Named acceptance: the sender names THIS
                                // machine, and names agree across machines.
                                // Local screen numbers never cross the wire
                                // as identity (one mirrored config broke
                                // every handoff in both directions).
                                let target = if !target_name.is_empty() {
                                    if target_name != config.device_name {
                                        bail!("peer handed off to '{target_name}', but this node is '{}'", config.device_name);
                                    }
                                    config.layout.self_screen.context(
                                        "handoff accepted by name but no local screen is arranged",
                                    )?
                                } else {
                                    let expected = config.layout.self_screen;
                                    if expected != Some(ScreenId(screen_id)) {
                                        bail!("peer handed off to screen {screen_id}, but this node is {:?}", expected);
                                    }
                                    ScreenId(screen_id)
                                };
                                // Receiver truth, never headless fantasy: the
                                // sender already mapped this point into OUR
                                // advertised geometry (see
                                // handoff_wire_target), so map the wire
                                // point into truthful LOCAL dims.
                                // Remapping truth through the configured
                                // fallback is the whole wrong-height-entry
                                // class (a bottom-edge exit landing at
                                // y=767 on a 960-tall screen). Without wire
                                // geometry there is no honest source
                                // space: remap_position clamps into truth
                                // (entries pin to the edge, never
                                // teleport).
                                let truthful = truthful_local_geometry(&config.layout)
                                    .or_else(|| screen_geometry_for(&config.layout, target))
                                    .context("local screen geometry is unavailable")?;
                                let (x, y) = remap_position(x, y, screen_geometry, truthful);
                                // Entry composition by negotiation:
                                // - Overshoot-negotiated: the wirepoint IS
                                //   the edge pixel and the remainder delta
                                //   carries the tracker to the landing —
                                //   sender-virtual == receiver-tracked, no
                                //   snap (snapping could even pick the
                                //   wrong axis near corners: wirepoint
                                //   distance 0 scores worse than a near
                                //   along-edge distance), hop floor 0.
                                // - Legacy: snap the crossing axis onto the
                                //   border pixel (strict edge entry), and
                                //   set the hop floor to -ENTRY_INSET_PX:
                                //   the sender's virtual sits 96px inside
                                //   the snapped point, so without the debit
                                //   the hop fires ~96px of hand-travel
                                //   early ("exit before touching the edge").
                                //   Hop state resets at EVERY handoff (no
                                //   banked credit survives a park/re-entry).
                                let (x, y) = if hello.overshoot_entry {
                                    hop_floor = 0;
                                    (x, y)
                                } else {
                                    hop_floor = -(kvm_core::ENTRY_INSET_PX as i64);
                                    snap_entry_to_edge(x, y, truthful.width, truthful.height)
                                };
                                hop_edge = None;
                                hop_accum = hop_floor;
                                remote_screen = Some(target);
                                remote_cursor = Some((x, y));
                                // The peer has taken the cursor: mark this
                                // inbound session as DRIVING (not merely
                                // linked) for the Status snapshot — the
                                // outbound loop's idle-dual arbitration
                                // reads it. Removal at session end clears
                                // it implicitly with the entry.
                                link_driving.store(true, std::sync::atomic::Ordering::Relaxed);
                                // The takeover is also FRESHNESS evidence
                                // (see InboundLink::last_input): the stamp
                                // above was set by the handoff itself, so a
                                // peer that takes the cursor and stops
                                // reading as "driving us" within
                                // PEER_DRIVE_FRESH_MS instead of for the
                                // rest of the (persistently open)
                                // session.
                                // Arm proportional absolute motion BEFORE
                                // the warp (Windows-service bridge only):
                                // the helper tracks the REMOTE cursor in
                                // the sender's dims and injects the same
                                // fraction locally, so tracked and visible
                                // agree by construction and phantom
                                // hop-ends vanish. Best-effort: unheard
                                // helpers stay relative (today).
                                //
                                // The announce names the SENDER's space,
                                // never ours: a local-fantasy announce
                                // (the old session-0 1024x768 "measured")
                                // silently disarms — or mis-maps — every
                                // drive. (0,0) disables instead of lying.
                                #[cfg(target_os = "windows")]
                                {
                                    // The fallback integration runs in THIS
                                    // machine's logical space, exactly like
                                    // the daemon's tracked cursor: the old
                                    // peer-dims announce mapped a fraction
                                    // and let the helper's accumulator
                                    // diverge from the daemon's 1:1 one.
                                    tracing::info!(
                                        width = truthful.width,
                                        height = truthful.height,
                                        "announcing local drive space to the injector",
                                    );
                                    injector
                                        .set_target_size(truthful.width, truthful.height);
                                }
                                #[cfg(target_os = "linux")]
                                kvm_platform::capture::note_screen_size(
                                    truthful.width,
                                    truthful.height,
                                );
                                // Proves entry exactness per crossing: the OS
                                // cursor was just placed here, so a later
                                // "exited mid-screen" report can be checked
                                // against this line, not guessed about. A
                                // failed warp warns but never kills the
                                // episode — driving unplaced beats not
                                // driving at all.
                                match injector.warp_cursor(x, y) {
                                    // Truthful dims ride both lines: a later
                                    // "exited mid-screen" (notably on lock
                                    // screens, where geometry evidence
                                    // shifts) is checkable here — entry
                                    // mapped wire→truthful, warp placed or
                                    // unplaced — instead of guessed about.
                                    Ok(()) => tracing::info!(x, y, wire = ?screen_geometry, truthful_width = truthful.width, truthful_height = truthful.height, negotiated_overshoot = hello.overshoot_entry, hop_floor, "receiver placed cursor at entry"),
                                    Err(error) => tracing::warn!(%error, x, y, wire = ?screen_geometry, truthful_width = truthful.width, truthful_height = truthful.height, "receiver entry warp failed; cursor starts unplaced"),
                                }
                            }
                            WireMessage::ReleaseAll => {
                                injector.release_all()?;
                                // Park (edge return) or teardown: drop every
                                // held key/button, then stop reading as a
                                // live drive. Releasing the permit is the
                                // reconnect fix — a parked session used to
                                // hold the single-driver slot forever (the
                                // parked pings kept refreshing the lease), so
                                // a fresh link was rejected as input_busy
                                // while the local machine still swallowed
                                // input. A resume re-claims it in Handoff.
                                remote_idle = true;
                                input_permit = None;
                                link_driving.store(false, std::sync::atomic::Ordering::Relaxed);
                                tracing::debug!("peer parked the drive; receiver is idle");
                            }
                            WireMessage::Ping { nonce } => {
                                // A Ping proves the peer app is alive on
                                // THIS episode: refresh the input lease, or
                                // parked (idle-but-resumable) episodes die
                                // at 15s and every return-then-repush pays
                                // a cold redial.
                                last_activity = Instant::now();
                                write_frame(&mut send, &WireMessage::Pong { nonce }).await?;
                            }
                            WireMessage::ClipboardText { revision, text }
                                if clipboard_enabled
                                    && clipboard_frame_current(clipboard_enabled, revision, remote_clipboard_revision) =>
                            {
                                if text.len() as u64 > clipboard_max_bytes {
                                    tracing::warn!(bytes = text.len(), "peer sent oversized clipboard text; dropped");
                                    continue;
                                }
                                apply_inbound_clipboard(
                                    &clipboard_agent,
                                    &mut latest_clipboard,
                                    &mut remote_clipboard_revision,
                                    revision,
                                    text,
                                )?;
                            }
                            WireMessage::ClipboardStart {
                                revision,
                                total_bytes,
                                chunks,
                            } if clipboard_enabled
                                && clipboard_frame_current(clipboard_enabled, revision, remote_clipboard_revision) =>
                            {
                                if matches!(
                                    clipboard_assembly.feed_start(
                                        revision,
                                        total_bytes,
                                        chunks,
                                        clipboard_max_bytes
                                    ),
                                    ClipboardFeed::Dropped
                                ) {
                                    tracing::warn!(revision, total_bytes, "peer clipboard transfer refused (over cap or malformed header)");
                                }
                            }
                            WireMessage::ClipboardChunk {
                                revision,
                                index,
                                data,
                            } if clipboard_enabled
                                && clipboard_frame_current(clipboard_enabled, revision, remote_clipboard_revision) =>
                            {
                                if matches!(
                                    clipboard_assembly.feed_chunk(revision, index, &data),
                                    ClipboardFeed::Dropped
                                ) {
                                    tracing::warn!(revision, index, "peer clipboard transfer aborted (chunk mismatch)");
                                }
                            }
                            WireMessage::ClipboardEnd { revision }
                                if clipboard_enabled
                                    && clipboard_frame_current(clipboard_enabled, revision, remote_clipboard_revision) =>
                            {
                                match clipboard_assembly.feed_end(revision) {
                                    ClipboardFeed::Ready(text) => {
                                        tracing::info!(bytes = text.len(), "peer clipboard transfer complete");
                                        apply_inbound_clipboard(
                                            &clipboard_agent,
                                            &mut latest_clipboard,
                                            &mut remote_clipboard_revision,
                                            revision,
                                            text,
                                        )?;
                                    }
                                    ClipboardFeed::Dropped => {
                                        tracing::warn!(revision, "peer clipboard transfer failed validation; dropped");
                                    }
                                    ClipboardFeed::Pending => {}
                                }
                            }
                            WireMessage::ClipboardImage {
                                revision,
                                png_base64,
                                width,
                                height,
                            } if clipboard_enabled
                                && clipboard_frame_current(clipboard_enabled, revision, remote_clipboard_revision) =>
                            {
                                if png_base64.len() as u64 > clipboard_max_bytes {
                                    tracing::warn!(bytes = png_base64.len(), "peer sent oversized clipboard image; dropped");
                                    continue;
                                }
                                tracing::info!(bytes = png_base64.len(), "peer clipboard image received");
                                apply_inbound_clipboard_image(
                                    &clipboard_agent,
                                    &mut latest_image,
                                    &mut remote_clipboard_revision,
                                    revision,
                                    ImagePaste {
                                        png_base64,
                                        width,
                                        height,
                                    },
                                )?;
                            }
                            WireMessage::ClipboardImageStart {
                                revision,
                                total_bytes,
                                chunks,
                                width,
                                height,
                            } if clipboard_enabled
                                && clipboard_frame_current(clipboard_enabled, revision, remote_clipboard_revision) =>
                            {
                                if matches!(
                                    image_assembly.feed_start(
                                        revision,
                                        total_bytes,
                                        chunks,
                                        width,
                                        height,
                                        clipboard_max_bytes
                                    ),
                                    ImageFeed::Dropped
                                ) {
                                    tracing::warn!(revision, total_bytes, "peer clipboard image transfer refused (over cap or malformed header)");
                                }
                            }
                            WireMessage::ClipboardImageChunk {
                                revision,
                                index,
                                data,
                            } if clipboard_enabled
                                && clipboard_frame_current(clipboard_enabled, revision, remote_clipboard_revision) =>
                            {
                                if matches!(
                                    image_assembly.feed_chunk(revision, index, &data),
                                    ImageFeed::Dropped
                                ) {
                                    tracing::warn!(revision, index, "peer clipboard image transfer aborted (chunk mismatch)");
                                }
                            }
                            WireMessage::ClipboardImageEnd { revision }
                                if clipboard_enabled
                                    && clipboard_frame_current(clipboard_enabled, revision, remote_clipboard_revision) =>
                            {
                                match image_assembly.feed_end(revision) {
                                    ImageFeed::Ready(paste) => {
                                        tracing::info!(bytes = paste.png_base64.len(), "peer clipboard image transfer complete");
                                        apply_inbound_clipboard_image(
                                    &clipboard_agent,
                                            &mut latest_image,
                                            &mut remote_clipboard_revision,
                                            revision,
                                            paste,
                                        )?;
                                    }
                                    ImageFeed::Dropped => {
                                        tracing::warn!(revision, "peer clipboard image transfer failed validation; dropped");
                                    }
                                    ImageFeed::Pending => {}
                                }
                            }
                            WireMessage::ClipboardFilesStart {
                                revision,
                                total_bytes,
                                files,
                            } if clipboard_enabled
                                && clipboard_frame_current(clipboard_enabled, revision, remote_clipboard_revision) =>
                            {
                                if matches!(
                                    files_assembly_association.feed_start(revision, total_bytes, files, clipboard_max_bytes),
                                    FilesFeed::Dropped
                                ) {
                                    tracing::warn!(revision, total_bytes, "peer file clipboard refused (over cap or malformed header)");
                                }
                            }
                            WireMessage::ClipboardFileStart {
                                revision,
                                name,
                                total_bytes,
                                chunks,
                            } if clipboard_enabled
                                && clipboard_frame_current(clipboard_enabled, revision, remote_clipboard_revision) =>
                            {
                                if matches!(
                                    files_assembly_association.feed_file_start(revision, &name, total_bytes, chunks, clipboard_max_bytes),
                                    FilesFeed::Dropped
                                ) {
                                    tracing::warn!(revision, %name, "peer file header refused");
                                }
                            }
                            WireMessage::ClipboardFileChunk {
                                revision,
                                index,
                                data,
                            } if clipboard_enabled
                                && clipboard_frame_current(clipboard_enabled, revision, remote_clipboard_revision) =>
                            {
                                if matches!(
                                    files_assembly_association.feed_file_chunk(revision, index, &data),
                                    FilesFeed::Dropped
                                ) {
                                    tracing::warn!(revision, index, "peer file chunk aborted (mismatch)");
                                }
                            }
                            WireMessage::ClipboardFileEnd { revision }
                                if clipboard_enabled
                                    && clipboard_frame_current(clipboard_enabled, revision, remote_clipboard_revision) =>
                            {
                                match files_assembly_association.feed_file_end(revision, audit_dir) {
                                    FilesFeed::FileReady(path) => {
                                        tracing::info!(path = %path.display(), "peer file staged");
                                    }
                                    FilesFeed::Dropped => {
                                        tracing::warn!(revision, "peer file failed validation; dropped");
                                    }
                                    _ => {}
                                }
                            }
                            WireMessage::ClipboardFilesEnd { revision, files }
                                if clipboard_enabled
                                    && clipboard_frame_current(clipboard_enabled, revision, remote_clipboard_revision) =>
                            {
                                match files_assembly_association.feed_files_end(revision, files) {
                                    FilesFeed::Ready(staged) => {
                                        remote_clipboard_revision = revision;
                                        tracing::info!(files = staged.len(), "peer file clipboard ready");
                                        // Stage paths under audit_dir (the
                                        // association's data dir); the agent
                                        // applies them, the relay stashes the
                                        // bytes for the UI when no agent can.
                                        let applied = apply_inbound_clipboard_files(
                                            &clipboard_agent,
                                            &mut latest_files_association,
                                            revision,
                                            &staged,
                                        )?;
                                        // Stale revisions keep the previous
                                        // list in the slot — never stash it
                                        // under the new revision.
                                        if applied {
                                            let json = relay_files_json(&latest_files_association.clone().unwrap_or_default());
                                            stash_inbound_clipboard(
                                                revision,
                                                kvm_protocol::control::ClipboardKind::Files,
                                                &json,
                                                0,
                                                0,
                                            );
                                        }
                                    }
                                    FilesFeed::Dropped => {
                                        tracing::warn!(revision, "peer file list failed validation; dropped");
                                    }
                                    _ => {}
                                }
                            }
                            WireMessage::Pong { .. } => {}
                            _ => {}
                        }
                    }
                    datagram = conn.read_datagram() => {
                        let payload = datagram.inspect_err(|error| {
                            end_reason = "datagram read failed";
                            let _ = error;
                        })?;
                        // QUIC datagrams are unordered and lossy by design: a
                        // corrupt or future-version datagram is dropped, never
                        // fatal. Killing the whole input session over one bad
                        // packet turned wire noise into visible control snaps.
                        // Warn (not debug): an undecodable datagram with
                        // motion=0 at session end is the whole diagnosis.
                        let packet = match decode_input_datagram(&payload) {
                            Ok(packet) => packet,
                            Err(error) => {
                                tracing::warn!(%error, bytes = payload.len(), "dropping undecodable input datagram");
                                continue;
                            }
                        };
                        datagrams_received += 1;
                        // Parked: the driver is home. A datagram already in
                        // flight when the return happened must not move the
                        // peer's cursor, refresh the lease, or re-claim the
                        // slot. The next PointerHandoff revives the drive.
                        if remote_idle {
                            continue;
                        }
                        last_activity = Instant::now();
                        injector.ensure_session()?;
                        // Single-driver gate for the datagram path: the stream
                        // Handoff arm claims the slot lazily; a datagram from
                        // a second live driver must not inject motion while
                        // its clicks die busy. First datagram claims like a
                        // handoff (association stays up for the next one).
                        if input_permit.is_none() {
                            match input_session_slot.clone().try_acquire_owned() {
                                Ok(permit) => input_permit = Some(permit),
                                Err(_) => {
                                    dropped_busy += 1;
                                    if dropped_busy == 1 || dropped_busy.is_multiple_of(100) {
                                        tracing::warn!(
                                            dropped_busy,
                                            "dropping input datagram: another input session already controls this node"
                                        );
                                    }
                                    continue;
                                }
                            }
                        }
                        // Same live-drive signal for the datagram path
                        // (motion usually arrives here, not on the stream).
                        note_inbound_activity(&link_input_events, &link_last_input);
                        match packet.event {
                            InputEvent::MouseMove { .. } => motion_count += 1,
                            InputEvent::Wheel(_) => wheel_count += 1,
                            InputEvent::SmoothWheel { .. } => smooth_count += 1,
                            InputEvent::MouseButton { .. } => button_count += 1,
                            InputEvent::Key(_) => key_count += 1,
                            // Pinch cannot arrive on datagrams (the codec
                            // rejects it); count defensively as smooth.
                            InputEvent::Pinch { .. } | InputEvent::PinchEnd => {
                                smooth_count += 1;
                            }
                        }
                        refresh_live_edge_config(
                            &mut config,
                            &config_shared,
                            &mut config_revision_seen,
                        )
                        .await;
                        if process_remote_input(
                            packet,
                            &config,
                            &mut injector,
                            &mut send,
                            &mut remote_screen,
                            &mut remote_cursor,
                            &mut seen_sequences,
                            &mut motion_sequence,
                            &mut stream_barrier_seq,
                            peer_screen_geometry,
                            &mut hop_edge,
                            &mut hop_accum,
                                    hop_floor,
                                    peer_is_android,
                            &mut dropped_duplicate,
                            &mut dropped_stale,
                            &mut applied_motion,
                            lock_screen_enabled,
                        )
                        .await?
                        {
                            break Ok(());
                        }
                    }
                    udp_frame = async {
                        // UDP fast-path motion delivered by the process-wide
                        // listener (see register_udp_motion_sink). Absent
                        // negotiation parks the arm forever; a closed
                        // channel (listener task gone) also parks it and
                        // motion simply stays on the QUIC lanes.
                        match udp_motion_rx.as_mut() {
                            Some(rx) => rx.recv().await,
                            None => std::future::pending().await,
                        }
                    } => {
                        let Some(frame) = udp_frame else {
                            udp_motion_rx = None;
                            continue;
                        };
                        udp_frames += 1;
                        // Parked: a packet already in flight when the
                        // return happened must not move the local cursor,
                        // refresh the lease, or re-claim the slot. The
                        // next PointerHandoff revives the sink.
                        if remote_idle {
                            continue;
                        }
                        last_activity = Instant::now();
                        injector.ensure_session()?;
                        // Same single-driver gate as the datagram path:
                        // motion must never inject while this session's
                        // clicks would die busy.
                        if input_permit.is_none() {
                            match input_session_slot.clone().try_acquire_owned() {
                                Ok(permit) => input_permit = Some(permit),
                                Err(_) => {
                                    dropped_busy += 1;
                                    if dropped_busy == 1 || dropped_busy.is_multiple_of(100) {
                                        tracing::warn!(
                                            dropped_busy,
                                            "dropping udp motion: another input session already controls this node"
                                        );
                                    }
                                    continue;
                                }
                            }
                        }
                        note_inbound_activity(&link_input_events, &link_last_input);
                        motion_count += 1;
                        // Identical to a QUIC MouseMove delta: remote
                        // cursor tracking and hop accumulation run here,
                        // so an edge HandoffRequest fires only when the
                        // tracked cursor truly overflowed the screen.
                        refresh_live_edge_config(
                            &mut config,
                            &config_shared,
                            &mut config_revision_seen,
                        )
                        .await;
                        if process_remote_input(
                            DatagramInput {
                                sequence: frame.sequence,
                                event: InputEvent::MouseMove {
                                    dx: frame.dx,
                                    dy: frame.dy,
                                },
                            },
                            &config,
                            &mut injector,
                            &mut send,
                            &mut remote_screen,
                            &mut remote_cursor,
                            &mut seen_sequences,
                            &mut motion_sequence,
                            &mut stream_barrier_seq,
                            peer_screen_geometry,
                            &mut hop_edge,
                            &mut hop_accum,
                                    hop_floor,
                                    peer_is_android,
                            &mut dropped_duplicate,
                            &mut dropped_stale,
                            &mut applied_motion,
                            lock_screen_enabled,
                        )
                        .await?
                        {
                            end_reason = "peer requested the session end";
                            break Ok(());
                        }
                    }
                    // Lock-screen native reclaim (see NativeReclaim): a
                    // passive capture proxy observes the native human at
                    // this (locked) machine. Fresh peer-echo growth plus
                    // sustained native motion/press ends THIS inbound
                    // session softly — the peer's router restores local
                    // there, the link and trust survive, and the peer may
                    // re-drive on its next push. Absent negotiation the
                    // arm parks forever, like the UDP arm above.
                    native_event = async {
                        #[cfg(target_os = "windows")]
                        {
                            match native_proxy.as_mut() {
                                Some(proxy) => proxy.recv().await,
                                None => std::future::pending().await,
                            }
                        }
                        #[cfg(not(target_os = "windows"))]
                        {
                            let _ = &native_proxy;
                            std::future::pending::<Option<NativeCaptureEvent>>().await
                        }
                    } => {
                        #[cfg(target_os = "windows")]
                        {
                            match native_event {
                                Some(crate::windows_helper::ServiceCaptureEvent::EchoCount(
                                    count,
                                )) => {
                                    kvm_platform::capture::note_inbound_echo(count);
                                }
                                Some(crate::windows_helper::ServiceCaptureEvent::CursorPos(
                                    _,
                                    _,
                                )) => {
                                    // Cursor truth for the controller's
                                    // greeter router; this passive reclaim
                                    // observer needs no position.
                                }
                                Some(crate::windows_helper::ServiceCaptureEvent::Input(event)) => {
                                    if (service_controller_active() || ui_present())
                                        && !screen_locked()
                                    {
                                        // Another capture owner took over
                                        // (controller stream or logged-in UI
                                        // child): stand down quietly; their
                                        // arbitration owns reclaim now. A
                                        // LOCKED screen (lock page, UAC, or
                                        // the shutdown "anyway" page) is the
                                        // exception: no capture owner can be
                                        // driving from there, and sustained
                                        // native motion at a secure desktop
                                        // is the local human reclaiming this
                                        // machine — the peer drive must yield
                                        // even with the app open, or the
                                        // cursor stays trapped on the peer
                                        // while Windows waits for a click.
                                        native_proxy = None;
                                    } else if remote_idle {
                                        native_reclaim.reset(
                                            kvm_platform::capture::inbound_while_driving_count(),
                                        );
                                    } else if native_reclaim.on_native_event(
                                        &event,
                                        kvm_platform::capture::inbound_while_driving_count(),
                                        Instant::now(),
                                    ) {
                                        end_reason = "native input reclaim at lock screen";
                                        break Ok(());
                                    }
                                }
                                Some(crate::windows_helper::ServiceCaptureEvent::HelpersClosed)
                                | None => {
                                    native_proxy = None;
                                }
                            }
                        }
                        #[cfg(not(target_os = "windows"))]
                        {
                            let _ = &mut native_reclaim;
                            let _ = native_event;
                        }
                    }
                    change = receive_clipboard(
                        &mut clipboard_agent,
                        clipboard_enabled && clipboard_agent_present,
                    ) => match change {
                        Some(change) => {
                            if let Some((revision, _)) = send_clipboard_change(
                                &mut send,
                                clipboard_revision,
                                change,
                                clipboard_max_bytes,
                            )
                            .await?
                            {
                                clipboard_revision = revision;
                            }
                        }
                        // The agent is gone (headless service, or a dead
                        // session clipboard): stop watching for LOCAL
                        // copies only. The advertised capability above is
                        // untouched — inbound pastes still land through
                        // the logged-in UI relay, which is exactly the
                        // machine that has no agent.
                        None => clipboard_agent_present = false,
                    },
                    offer_ready = local_offers.changed() => {
                        if offer_ready.is_err() {
                            continue;
                        }
                        let offer = local_offers.borrow().clone();
                        if let Some(offer) = offer
                            .filter(|offer| clipboard_enabled && offer.generation > last_sent_offer)
                        {
                            if forward_local_clipboard_offer(
                                &mut send,
                                &offer,
                                &mut clipboard_revision,
                                clipboard_max_bytes,
                            )
                            .await?
                            {
                                last_sent_offer = offer.generation;
                            }
                        }
                    }
                    motion_message = async {
                        // Single arm for both accepting and reading the
                        // motion lane: accepts lazily once the sender writes
                        // its first byte, then reads frames for the rest of
                        // the episode.
                        match motion_recv.as_mut() {
                            Some(lane) => Ok(read_frame(lane).await),
                            None if !motion_lane_closed => Err(conn.accept_uni().await),
                            None => std::future::pending().await,
                        }
                    } => {
                        let message = match motion_message {
                            Err(Ok(lane)) => {
                                tracing::info!(
                                    peer = %peer_fingerprint,
                                    stream = ?lane.id(),
                                    "episode motion lane accepted",
                                );
                                motion_recv = Some(lane);
                                continue;
                            }
                            Err(Err(error)) => {
                                tracing::warn!(
                                    %error,
                                    "motion lane accept failed; episode proceeds laneless"
                                );
                                motion_lane_closed = true;
                                continue;
                            }
                            Ok(Ok(Some(message))) => message,
                            Ok(Ok(None)) => {
                                // The sender finishes the lane at episode
                                // teardown: park the arm and let the episode
                                // stream close (ReleaseAll/FIN) end the
                                // session normally.
                                end_reason = "peer finished the motion lane";
                                motion_recv = None;
                                motion_lane_closed = true;
                                continue;
                            }
                            Ok(Err(error)) => {
                                tracing::warn!(
                                    %error,
                                    "motion lane read failed; continuing on the episode stream"
                                );
                                motion_recv = None;
                                motion_lane_closed = true;
                                continue;
                            }
                        };
                        last_activity = Instant::now();
                        injector.ensure_session()?;
                        match message {
                            WireMessage::Ping { .. } => {
                                // Priming frame sent by open_episode_stream
                                // so Quinn transmits the STREAM header
                                // immediately on open: absorbed quietly.
                            }
                            WireMessage::TextInput { text, paste, seq } => {
                                // Same contract as the episode-stream arm:
                                // typing claims/revives, never silently
                                // drops, and acks by sequence.
                                let mut text_ok = false;
                                if input_permit.is_none() {
                                    match input_session_slot.clone().try_acquire_owned() {
                                        Ok(permit) => {
                                            input_permit = Some(permit);
                                            link_driving.store(
                                                true,
                                                std::sync::atomic::Ordering::Relaxed,
                                            );
                                        }
                                        Err(_) => {
                                            dropped_busy += 1;
                                            tracing::warn!(
                                                dropped_busy,
                                                chars = text.chars().count(),
                                                "lane text input not delivered: another input session already controls this node"
                                            );
                                        }
                                    }
                                }
                                if input_permit.is_some() {
                                    seed_android_anchor(
                                        &mut injector,
                                        &mut remote_screen,
                                        &mut remote_cursor,
                                        &mut hop_edge,
                                        &mut hop_accum,
                                        &mut hop_floor,
                                        &config.layout,
                                        peer_is_android,
                                        recv_display.as_deref(),
                                    );
                                    #[cfg(target_os = "linux")]
                                    seed_session_xauthority();
                                    let mut text_display =
                                        receiver_display().or_else(|| recv_display.clone());
                                    #[cfg(target_os = "linux")]
                                    if text_display.is_none() {
                                        text_display = Some(":0".to_string());
                                    }
                                    match injector.send_text(
                                        &text,
                                        paste,
                                        text_display.as_deref(),
                                    ) {
                                        Ok(()) => {
                                            key_count += text.chars().count() as u64;
                                            text_ok = true;
                                        }
                                        Err(error) => {
                                            tracing::warn!(%error, chars = text.chars().count(), "text injection failed; session stays up");
                                        }
                                    }
                                    remote_idle = false;
                                    note_inbound_activity(&link_input_events, &link_last_input);
                                }
                                if seq > 0 {
                                    if let Err(error) = write_frame(
                                        &mut send,
                                        &WireMessage::TextResult { seq, ok: text_ok },
                                    )
                                    .await
                                    {
                                        tracing::warn!(%error, "text result ack failed; session stays up");
                                    }
                                }
                            }
                            WireMessage::Input(packet) => {
                                // Byte-identical handling to the episode
                                // stream arm above: the sender guarantees
                                // MouseMove/Wheel/SmoothWheel-only on this
                                // lane, sequence and dedup state are shared
                                // across lanes, and responses still go out
                                // on `send`.
                                // Parked: a lane frame already in flight
                                // when the return happened must not inject
                                // motion after control came home. The next
                                // Handoff revives the lane.
                                if remote_idle {
                                    continue;
                                }
                                // Single-driver gate (see the stream Input
                                // arm): lane motion from a second controller
                                // must never inject alongside the holder.
                                if input_permit.is_none() {
                                    match input_session_slot.clone().try_acquire_owned() {
                                        Ok(permit) => {
                                            input_permit = Some(permit);
                                            link_driving.store(
                                                true,
                                                std::sync::atomic::Ordering::Relaxed,
                                            );
                                            // Android absolute anchoring:
                                            // seed tracked placement at the
                                            // visible cursor so phone motion
                                            // bypasses receiver ballistics
                                            // (see android_anchor_seed).
                                            seed_android_anchor(
                                                &mut injector,
                                                &mut remote_screen,
                                                &mut remote_cursor,
                                                &mut hop_edge,
                                                &mut hop_accum,
                                                &mut hop_floor,
                                                &config.layout,
                                                peer_is_android,
                                                recv_display.as_deref(),
                                            );
                                        }
                                        Err(_) => {
                                            dropped_busy += 1;
                                            if dropped_busy == 1
                                                || dropped_busy.is_multiple_of(100)
                                            {
                                                tracing::warn!(
                                                    dropped_busy,
                                                    "dropping motion-lane input: another input session already controls this node"
                                                );
                                            }
                                            continue;
                                        }
                                    }
                                }
                                // Lane contract enforcement: keys, buttons
                                // and pinch belong on the episode stream
                                // (ordered with everything else); a lane
                                // frame carrying them is a peer bug — drop
                                // it loudly instead of injecting unordered.
                                if !matches!(
                                    packet.event,
                                    InputEvent::MouseMove { .. }
                                        | InputEvent::Wheel(_)
                                        | InputEvent::SmoothWheel { .. }
                                ) {
                                    tracing::warn!(
                                        "dropping non-motion/wheel input on the motion lane"
                                    );
                                    continue;
                                }
                                match packet.event {
                                    InputEvent::MouseMove { .. } => motion_count += 1,
                                    InputEvent::Wheel(_) => wheel_count += 1,
                                    InputEvent::SmoothWheel { .. } => smooth_count += 1,
                                    InputEvent::MouseButton { .. } => button_count += 1,
                                    InputEvent::Key(_) => key_count += 1,
                                    InputEvent::Pinch { .. } | InputEvent::PinchEnd => {
                                        smooth_count += 1;
                                    }
                                }
                                note_inbound_activity(&link_input_events, &link_last_input);
                                if matches!(
                                    packet.event,
                                    InputEvent::Pinch { .. } | InputEvent::PinchEnd
                                ) {
                                    handle_inbound_pinch(
                                        packet.event,
                                        &mut injector,
                                        &mut recv_pinch_held,
                                        recv_display.as_deref(),
                                    )?;
                                    continue;
                                }
                                refresh_live_edge_config(
                                    &mut config,
                                    &config_shared,
                                    &mut config_revision_seen,
                                )
                                .await;
                                if process_remote_input(
                                    DatagramInput {
                                        sequence: packet.sequence,
                                        event: packet.event,
                                    },
                                    &config,
                                    &mut injector,
                                    &mut send,
                                    &mut remote_screen,
                                    &mut remote_cursor,
                                    &mut seen_sequences,
                                    &mut motion_sequence,
                            &mut stream_barrier_seq,
                                    peer_screen_geometry,
                                    &mut hop_edge,
                                    &mut hop_accum,
                                    hop_floor,
                                    peer_is_android,
                                    &mut dropped_duplicate,
                                    &mut dropped_stale,
                                    &mut applied_motion,
                                    lock_screen_enabled,
                                )
                                .await?
                                {
                                    end_reason = "peer requested the session end";
                                    break Ok(());
                                }
                            }
                            _ => {
                                tracing::warn!(
                                    "non-input frame on the motion lane; ignoring"
                                );
                            }
                        }
                    }
                    _ = lease_check.tick() => {
                        injector.ensure_session()?;
                        // Generous lease (45s = nine missed 5s keep-alives):
                        // a short Wi-Fi stall must never drop a live remote
                        // session out from under the driver. Truly dead peers
                        // are still reaped by the QUIC idle timeout and the
                        // keep-alive watchdogs; the lease is only the last
                        // backstop for a silent-but-connected peer. UDP
                        // motion now stamps this loop directly (the sink
                        // arm); the registry's UDP-fed stamp stays as a
                        // cover for a delta racing the arm.
                        let udp_fresh = registry_input_recent(&peer_fingerprint);
                        if last_activity.elapsed() > Duration::from_secs(45) && !udp_fresh {
                            end_reason = "input lease expired without activity";
                            break Err(anyhow::anyhow!(
                                "input session lease expired; released remote input"
                            ));
                        }
                    }
                    revoked = revoked_rx.recv() => {
                        if revoked
                            .as_ref()
                            .is_ok_and(|fingerprint| fingerprint == &peer_fingerprint)
                        {
                            end_reason = "trusted peer revoked mid-session";
                            break Err(anyhow::anyhow!(
                                "trusted peer was revoked during the input session"
                            ));
                        }
                    }
                    _ = async {
                        // Station hang-up: set by DropSession, read here.
                        // (`changed`, not `wait_for`: the watch Ref guard is
                        // not Send and this task is spawned.)
                        loop {
                            if *link_drop.borrow_and_update() {
                                break;
                            }
                            if link_drop.changed().await.is_err() {
                                break;
                            }
                        }
                    } => {
                        end_reason = "station user dropped the session";
                        tracing::info!(peer = %peer_fingerprint, "station user dropped the input session");
                        break Ok(());
                    }
                }
            };
            // The guard below unregisters (panic-safe); the census names
            // what actually arrived over the wire this session, WHY it
            // ended, and the error when it ended badly. The helper
            // receipts (Windows service only) ride a second line right
            // beside it: injected-ok vs failed vs gate-skipped, which no
            // upstream counter can distinguish.
            #[cfg(target_os = "windows")]
            {
                let receipts = injector.take_receipts();
                tracing::info!(
                    peer = %peer_fingerprint,
                    helper_ok = receipts.ok,
                    helper_failed = receipts.failed,
                    helper_skipped = receipts.skipped,
                    helper_answered = receipts.answered,
                    helper_last_error = %receipts.last_error,
                    helper_absolute = receipts.absolute,
                    helper_relative = receipts.relative,
                    helper_versions = ?receipts.versions,
                    helper_absolute_detail = %receipts.absolute_detail,
                    "helper injection receipts",
                );
            }
            tracing::info!(
                peer = %peer_fingerprint,
                motion = motion_count,
                applied_first = ?applied_motion.first,
                applied_total = applied_motion.total,
                applied_zero = applied_motion.zero,
                applied_sum_dx = applied_motion.sum_dx,
                applied_sum_dy = applied_motion.sum_dy,
                wheel = wheel_count,
                smooth = smooth_count,
                buttons = button_count,
                keys = key_count,
                dropped_duplicate,
                dropped_stale,
                dropped_busy,
                datagrams_received,
                udp_frames,
                reason = end_reason,
                error = session_result
                    .as_ref()
                    .err()
                    .map(|error| error.to_string())
                    .unwrap_or_default(),
                "input session ended",
            );
            drop(_link_guard);
            if let Err(error) = session_result {
                let _ = injector.release_all();
                return Err(error);
            }
            injector.release_all()?;
            Ok(())
            }
            .await;
                if let Err(error) = stream_result {
                    tracing::debug!(%error, "episode stream ended");
                }
            }
            WireMessage::MeshConfig(mesh) => {
                // Bare config push from a pinned peer (daemon PushMesh or
                // the Android controller): accepted WITHOUT opening an
                // input session, exactly like a bare LinkEnded — no Hello,
                // no session lease, no drive side effects. Pinned peers
                // only; the arrangement is validated before it lands.
                if !peers.read().await.is_pinned(&peer_fingerprint) {
                    bail!("untrusted peer fingerprint {peer_fingerprint}");
                }
                let _ = send.finish();
                match apply_mesh_config(&mesh, &config).await {
                    Ok(()) => {
                        audit_event(
                            audit_dir,
                            &format!(
                                "mesh-config-received peer={peer_fingerprint} remote={} nodes={}",
                                conn.remote_address(),
                                mesh.screens.len(),
                            ),
                        );
                        tracing::info!(peer = %peer_fingerprint, nodes = mesh.screens.len(), "mesh arrangement applied from peer push");
                    }
                    Err(error) => {
                        tracing::warn!(%error, peer = %peer_fingerprint, "mesh arrangement from peer rejected");
                    }
                }
            }
            WireMessage::LinkEnded { link_id } => {
                // The peer's user pressed Disconnect: end the link on THIS
                // side too, so one Disconnect lands on both computers even
                // when no episode stream is live to close. Only a paired
                // peer's association can deliver this (checked like Hello).
                // The epoch bans unconditionally: paired-peer trust is
                // binary, and every Connect mints a fresh epoch, so a
                // stray value can neither kill a live link nor plant a
                // useful ban — while a real one keeps redials dead.
                if !peers.read().await.is_pinned(&peer_fingerprint) {
                    bail!("untrusted peer fingerprint {peer_fingerprint}");
                }
                let _ = send.finish();
                if let Some(id) = link_id {
                    peer_end_link(id);
                    persist_ended_links(audit_dir);
                    audit_event(
                        audit_dir,
                        &format!(
                            "link-ended-by-peer peer={peer_fingerprint} remote={} link_id={id}",
                            conn.remote_address(),
                        ),
                    );
                } else {
                    audit_event(
                        audit_dir,
                        &format!(
                            "link-ended-by-peer peer={peer_fingerprint} remote={} link_id=none",
                            conn.remote_address(),
                        ),
                    );
                }
                // Drop their live inbound sessions: our outbound child (if
                // any) sees its episodes fail and tears down; a still-idle
                // child learns via the peer_ended_links Status watch.
                drop_inbound_link(&peer_fingerprint);
                // The peer ended the link on purpose: this must never arm
                // our station UI's automatic dial-back from `recent_inbound`
                // (that resurrected a link the user just hung up, one poll
                // later). A fresh manual Connect re-registers as usual.
                forget_recent_inbound(&peer_fingerprint);
                // Stand our own controller down for them too: our daemon
                // must not auto-dial a peer that just disconnected from us.
                pause_peer_controller(&peer_fingerprint);
                tracing::info!(
                    peer = %peer_fingerprint,
                    link_id = ?link_id,
                    "peer ended the link; our side bans and drops with it",
                );
            }
            other => {
                reject(&mut send, &format!("expected hello, received {other:?}")).await?;
                bail!("invalid first message")
            }
        } // match first: one pairing or one episode per stream
    } // association loop: streams share one handshake
}

/// Render a wire-native pinch gesture on the receiver. The gesture is
/// zoom-to-cursor by construction (no focus coordinates cross the wire).
/// On Windows the raw gesture is handed to the injector, which renders a
/// real two-finger touch gesture at the cursor: the viewport pinch-zoom a
/// local trackpad pinch produces in Chrome/Edge (optical zoom anchored at
/// the cursor, no layout reflow, no zoom badge in the address bar, nothing
/// persisted per site). `THEKVM_WHEEL_PINCH=1` on the receiver forces the
/// old Ctrl+wheel page-zoom rendering for comparison. On Linux the gesture
/// renders as Ctrl+wheel page zoom by default (browser-native layout zoom
/// at the cursor, normal sensitivity, no widget). On Linux the receiver
/// tries the native uinput touch frame first and falls through to page
/// zoom when the touch channel is unavailable (see the fn body) — the
/// legacy `THEKVM_LINUX_PINCH_VIEWPORT=1` opt-in is accepted but no
/// longer required. When the touch frame fails, the
/// gesture falls through to page zoom rather than swallowing, so a pinch
/// never dies silently.
/// `display` is the receiver's session X display (see receiver_display):
/// a headless service has none of its own, and without it the anchor
/// query fails closed into the swallow. True HID-level trackpad
/// emulation (usage page 0x0D contact reports) is impossible from user
/// mode — it needs a kernel virtual-HID driver, not SendInput/uinput.
fn handle_inbound_pinch(
    event: InputEvent,
    injector: &mut ReceiverInjector,
    pinch_held: &mut bool,
    display: Option<&str>,
) -> Result<()> {
    #[cfg(target_os = "windows")]
    {
        if std::env::var("THEKVM_WHEEL_PINCH").as_deref() != Ok("1") {
            let _ = pinch_held;
            let _ = display;
            return injector.send(event);
        }
    }
    // Native touch first on every OS that has a touch channel (Windows
    // InjectTouchInput, Linux uinput touch): that is what renders the
    // trackpad-native viewpane zoom (smooth Direct-Manipulation-style
    // zoom-to-cursor) instead of the Ctrl+/- page zoom. A failed touch
    // frame falls through to the Ctrl+wheel expansion below (never a
    // silent swallow), so machines without a touch channel keep the
    // compatible page zoom. The two renderings never mix inside one
    // working gesture: a consumed touch frame returns early. FreeBSD
    // keeps page zoom (no touch channel).
    #[cfg(not(target_os = "windows"))]
    match event {
        InputEvent::Pinch { delta } =>
        {
            #[cfg(target_os = "linux")]
            if injector.inject_pinch(delta, display) {
                return Ok(());
            }
        }
        InputEvent::PinchEnd => {
            injector.end_pinch();
            // A touch gesture holds no synthetic Ctrl, so the expansion
            // below only releases one if the page-zoom path held it —
            // exactly like the sender-side legacy gesture.
        }
        _ => {}
    }
    let physical_ctrl = injector.key_pressed(HID_LEFT_CTRL);
    for out in pinch_expansion(event, physical_ctrl, pinch_held) {
        injector.send(out)?;
    }
    Ok(())
}

/// Receiver-side edge truth gate: before a HandoffRequest commits, the
/// OS-visible pointer must actually sit at the edge the tracked cursor
/// overflowed. `remote_cursor` integrates raw deltas, so with a relative
/// injector it can run ahead of the accelerated visible pointer; committing
/// there is exactly "control leaves while the cursor is still mid-screen".
/// The push run is NOT punished: the tracker re-pins to visible truth and
/// the next reports retry at report rate, so a genuine edge push crosses
/// within a frame or two instead of demanding another slide.
///
/// Fails OPEN on every doubt — unavailable truth (Wayland, headless
/// service, Session-0 desktop), geometry disagreement between the
/// configured space and session truth (edge arithmetic is meaningless
/// then), or a pointer outside the single screen (multi-monitor, warp in
/// flight). Returns the truth to re-pin to only when the crossing must
/// NOT commit (None = proceed).
fn receiver_edge_truth_veto(
    config: &Config,
    screen_id: ScreenId,
    edge: kvm_core::Edge,
) -> Option<(u32, u32)> {
    // Mid-screen exits read hundreds of pixels off; 4px leaves room for
    // one frame of visible-pointer lag while still convicting a tracker
    // that ran away from the real cursor. (Was 32: with absolute
    // placement visible==tracked, 32px of slack simply licensed exits
    // that fired visibly before the edge — the user's complaint.)
    const TRUTH_SLACK_PX: i64 = 4;
    let screen = config.layout.screen(screen_id)?;
    let truthful = truthful_local_geometry(&config.layout)?;
    if truthful.screen_id != screen_id.0
        || (i64::from(screen.width) - i64::from(truthful.width)).abs() > 8
        || (i64::from(screen.height) - i64::from(truthful.height)).abs() > 8
    {
        return None;
    }
    // GetCursorPos only means something when OUR thread desktop receives
    // input: a Session-0 service would read its own headless desktop.
    #[cfg(target_os = "windows")]
    if !crate::windows_helper::desktop_receives_input() {
        return None;
    }
    // Query OS truth on the SESSION display (sidecar), not this
    // process's empty $DISPLAY: the headless Mint daemon has none, so
    // the plain query failed open on effectively every hop — exits
    // fired from wherever the tracker believed the cursor was. The
    // entry warp already uses the sidecar display; the veto now does
    // too (seed the X cookie first, same contract).
    #[cfg(target_os = "linux")]
    let truth_read = {
        seed_session_xauthority();
        match receiver_display() {
            Some(display) => kvm_platform::capture::current_cursor_position_on(Some(&display)),
            None => kvm_platform::capture::current_cursor_position(),
        }
    };
    #[cfg(not(target_os = "linux"))]
    let truth_read = kvm_platform::capture::current_cursor_position();
    let Ok(Some((truth_x, truth_y))) = truth_read else {
        return None;
    };
    if truth_x >= screen.width || truth_y >= screen.height {
        return None;
    }
    let gap = match edge {
        kvm_core::Edge::Left => i64::from(truth_x),
        kvm_core::Edge::Right => {
            i64::from(screen.width.saturating_sub(1)).saturating_sub(i64::from(truth_x))
        }
        kvm_core::Edge::Top => i64::from(truth_y),
        kvm_core::Edge::Bottom => {
            i64::from(screen.height.saturating_sub(1)).saturating_sub(i64::from(truth_y))
        }
    };
    // Hop-rate scaffolding (debug under default filters): the truth gap
    // at every hop decision, pass or veto.
    tracing::debug!(
        ?edge,
        truth_gap_px = gap,
        truth_x,
        truth_y,
        vetoed = gap > TRUTH_SLACK_PX,
        "receiver hop truth check"
    );
    if gap <= TRUTH_SLACK_PX {
        return None;
    }
    tracing::info!(
        ?edge,
        truth_gap_px = gap,
        truth_x,
        truth_y,
        "remote handoff vetoed: OS cursor is not at the edge; staying local in this drive"
    );
    Some((truth_x, truth_y))
}

/// Copy the live edge-relevant fields from the shared daemon config into a
/// running episode. Gated by CONFIG_REVISION so the shared lock is touched
/// only after a local settings change, never per input event. Placement
/// edits never overwrite measured geometry: dimensions this session has
/// already learned for a screen id win over the config file's fallback.
/// Apply a controller-distributed multi-node grid to this machine's live
/// config. The grid carries every peer's fingerprint and cell; the machine
/// whose fingerprint matches our own becomes the local screen, and every
/// other placed machine becomes a peer screen. The existing edge router
/// then derives adjacency (including right-edge wrap) from grid positions.
/// Structural validation for a pushed mesh arrangement, BEFORE it can
/// touch the live layout: 2..=15 screens, this machine present exactly
/// once, unique fingerprints/names/cells, names non-empty, cells in the
/// 5x3 grid. A self-less or duplicate-name mesh previously applied
/// cleanly and wiped a working layout (self_screen=None persisted;
/// name-based handoff routing became ambiguous). Pure for tests.
fn validate_mesh_arrangement(screens: &[MeshScreen], me: &str) -> std::result::Result<(), String> {
    if screens.len() < 2 {
        return Err("mesh arrangement needs at least two machines".into());
    }
    if screens.len() > 15 {
        return Err("mesh arrangement exceeds 15 machines".into());
    }
    let mut fingerprints = BTreeSet::new();
    let mut names = BTreeSet::new();
    let mut cells = BTreeSet::new();
    let mut self_count = 0usize;
    for screen in screens {
        let fingerprint = screen.fingerprint_hex.to_ascii_lowercase();
        if fingerprint == me {
            self_count += 1;
        }
        if !fingerprints.insert(fingerprint) {
            return Err("duplicate machine in mesh arrangement".into());
        }
        let name = screen.node_name.trim().to_ascii_lowercase();
        if name.is_empty() {
            return Err("mesh entry without a device name".into());
        }
        if !names.insert(name) {
            return Err("duplicate device name in mesh arrangement".into());
        }
        if !(0..5).contains(&screen.col) || !(0..3).contains(&screen.row) {
            return Err("mesh cell outside the 5x3 grid".into());
        }
        if !cells.insert((screen.col, screen.row)) {
            return Err("duplicate cell in mesh arrangement".into());
        }
    }
    if self_count != 1 {
        return Err("mesh arrangement does not contain this machine exactly once".into());
    }
    Ok(())
}

pub(crate) async fn apply_mesh_config(
    mesh: &MeshConfig,
    shared: &tokio::sync::RwLock<Config>,
) -> Result<()> {
    let me = Identity::load_or_create(&data_dir())?
        .fingerprint_hex()
        .to_ascii_lowercase();
    validate_mesh_arrangement(&mesh.screens, &me).map_err(|error| anyhow::anyhow!(error))?;
    let mut layout = Layout::default();
    let mut self_screen = None;
    for (index, entry) in mesh.screens.iter().enumerate() {
        let fingerprint = entry.fingerprint_hex.to_ascii_lowercase();
        let is_me = fingerprint == me;
        layout.screens.push(Screen {
            id: ScreenId(index as u32 + 1),
            name: entry.node_name.clone(),
            x: entry.col,
            y: entry.row,
            width: 1920,
            height: 1080,
            peer_fingerprint: if is_me { None } else { Some(fingerprint) },
        });
        if is_me {
            self_screen = Some(ScreenId(index as u32 + 1));
        }
    }
    layout.self_screen = self_screen;
    layout.horizontal_edges = mesh.horizontal_edges;
    layout.vertical_edges = mesh.vertical_edges;
    layout.wrap_edges = mesh.wrap_edges;
    layout.validate().map_err(anyhow::Error::msg)?;

    let mode = match mesh.mode.as_str() {
        "bidirectional" => Mode::Bidirectional,
        "server_client" => Mode::ServerClient,
        "client_only" => Mode::ClientOnly,
        other => bail!("unknown mesh mode {other}"),
    };
    {
        let mut config = shared.write().await;
        // The self screen carries THIS machine's real device name, never
        // the pusher's label for it (a fingerprint-prefix name here made
        // receivers reject handoffs and misidentify the self screen).
        if !config.device_name.trim().is_empty() {
            if let Some(self_id) = self_screen {
                if let Some(screen) = layout.screens.iter_mut().find(|s| s.id == self_id) {
                    screen.name = config.device_name.clone();
                }
            }
        }
        config.layout = layout;
        // In one-way modes every node derives its role from the first
        // placed machine, which is the designated server.
        config.mode = match mode {
            Mode::Bidirectional => Mode::Bidirectional,
            _ if self_screen == Some(ScreenId(1)) => Mode::ServerClient,
            _ => Mode::ClientOnly,
        };
        config.save(&data_dir().join("config.json"))?;
    }
    // Pin any neighbour whose dialable address rode along, so direct
    // and chained spatial crossings to it can resolve an address
    // instead of failing at resolve time. Best effort: a book hiccup
    // must never refuse the arrangement itself.
    {
        let addressed: Vec<(String, String, String)> = mesh
            .screens
            .iter()
            .filter(|entry| !entry.fingerprint_hex.eq_ignore_ascii_case(&me))
            .filter_map(|entry| {
                entry
                    .address
                    .as_ref()
                    .filter(|a| !a.trim().is_empty())
                    .map(|a| {
                        (
                            entry.fingerprint_hex.to_ascii_lowercase(),
                            entry.node_name.clone(),
                            a.clone(),
                        )
                    })
            })
            .collect();
        if !addressed.is_empty() {
            match PeerBook::load_or_create(&data_dir()) {
                Ok(mut book) => {
                    for (fingerprint, name, address) in &addressed {
                        let label = if name.trim().is_empty() {
                            format!("peer-{}", &fingerprint[..8.min(fingerprint.len())])
                        } else {
                            name.clone()
                        };
                        if let Err(error) =
                            book.pin_with_address(label, fingerprint.clone(), Some(address.clone()))
                        {
                            tracing::warn!(%error, peer = %fingerprint, "mesh address pin failed");
                        }
                    }
                }
                Err(error) => {
                    tracing::warn!(%error, "mesh address pin: peer book unavailable");
                }
            }
        }
    }
    bump_config_revision();
    tracing::info!(mode = ?mode, nodes = mesh.screens.len(), "mesh arrangement applied");
    Ok(())
}

async fn refresh_live_edge_config(
    config: &mut Config,
    config_shared: &tokio::sync::RwLock<Config>,
    revision_seen: &mut u64,
) {
    let revision = CONFIG_REVISION.load(std::sync::atomic::Ordering::Acquire);
    if *revision_seen == revision {
        return;
    }
    *revision_seen = revision;
    let live = config_shared.read().await;
    if config.edge_mode != live.edge_mode {
        tracing::info!(
            edge_mode = ?live.edge_mode,
            "live edge mode applied from local settings"
        );
        config.edge_mode = live.edge_mode;
    }
    if config.double_edge_style != live.double_edge_style {
        tracing::info!(
            double_style = ?live.double_edge_style,
            "live double-edge style applied from local settings"
        );
        config.double_edge_style = live.double_edge_style;
    }
    if config.layout != live.layout {
        let mut next = live.layout.clone();
        for screen in &mut next.screens {
            if let Some(known) = config.layout.screen(screen.id) {
                screen.width = known.width;
                screen.height = known.height;
            }
        }
        config.layout = next;
        tracing::info!("live screen arrangement applied from local settings");
    }
}

#[allow(clippy::too_many_arguments)]
async fn process_remote_input(
    packet: DatagramInput,
    config: &Config,
    injector: &mut ReceiverInjector,
    send: &mut quinn::SendStream,
    remote_screen: &mut Option<ScreenId>,
    remote_cursor: &mut Option<(u32, u32)>,
    seen_sequences: &mut BTreeSet<u64>,
    motion_sequence: &mut MotionSequence,
    barrier_seq: &mut u64,
    peer_screen_geometry: Option<ScreenGeometry>,
    hop_edge: &mut Option<kvm_core::Edge>,
    hop_accum: &mut i64,
    hop_floor: i64,
    // Android episodes: tracked-absolute placement stays ON (seeded at
    // claim) but hop-back is suppressed — the phone has no screen to
    // hop to, and a HandoffRequest would end its drive at the edge.
    suppress_hop: bool,
    dropped_duplicate: &mut u64,
    dropped_stale: &mut u64,
    applied: &mut AppliedMotion,
    lock_screen_requested: bool,
) -> Result<bool> {
    if !seen_sequences.insert(packet.sequence) {
        *dropped_duplicate += 1;
        return Ok(false);
    }
    // Ordering barrier: motion/wheel at or below the stream barrier
    // sequence physically preceded a click/key the receiver already
    // injected — applying it now would move the cursor after the fact
    // (wrong-element clicks, broken double-click position). Drop as
    // stale; the sender now barriers before priority sends, so this
    // only catches network reordering across lanes.
    if packet.sequence <= *barrier_seq
        && matches!(
            packet.event,
            InputEvent::MouseMove { .. } | InputEvent::Wheel(_) | InputEvent::SmoothWheel { .. }
        )
    {
        *dropped_stale += 1;
        return Ok(false);
    }
    if matches!(packet.event, InputEvent::MouseMove { .. })
        && !motion_sequence.accept(packet.sequence)
    {
        // QUIC DATAGRAM is intentionally unordered and lossy. Applying an
        // older motion after a newer one can visibly move the cursor backward,
        // especially during a topology handoff, so stale motion is discarded.
        // Wheel / SmoothWheel ride ordered QUIC streams (the motion lane or
        // the episode stream when a key is held) and must NEVER be dropped
        // here: cross-stream sequence interleaving between the bidi stream
        // and the motion lane would otherwise eat scroll events.
        *dropped_stale += 1;
        return Ok(false);
    }
    while seen_sequences.len() > 4096 {
        let Some(oldest) = seen_sequences.first().copied() else {
            break;
        };
        seen_sequences.remove(&oldest);
    }
    if let (Some(screen_id), Some((x, y)), InputEvent::MouseMove { dx, dy }) =
        (*remote_screen, *remote_cursor, packet.event)
    {
        // Push-through parity with the stateful router: the old code asked
        // handoff_for_motion on EVERY motion step, so a single 1px virtual
        // overflow ended the episode — the "Mint exits while visibly far
        // from the edge" flap (virtual edge from wrong dims, echo, or one
        // stray datagram). Now the run must reach EDGE_PUSH_PX on one
        // edge before a HandoffRequest goes out; anything less clamps the
        // tracked cursor and keeps driving.
        let mut hop_ready = false;
        if let Some(screen) = config.layout.screen(screen_id) {
            match kvm_core::edge_overflow(screen.width, screen.height, x, y, dx, dy) {
                Some((edge, overflow)) => {
                    // Phantom-start credit cap (mirrors the sender router):
                    // a run starting far inside credits at most
                    // EDGE_PUSH_PX-1 per event, so one giant pull-back
                    // packet can never hop from mid-screen while the
                    // visible cursor is still travelling (the veto is the
                    // second line; this one needs no OS query at all).
                    let dist_from_edge = match edge {
                        kvm_core::Edge::Left => i64::from(x),
                        kvm_core::Edge::Right => {
                            i64::from(screen.width.saturating_sub(1)) - i64::from(x)
                        }
                        kvm_core::Edge::Top => i64::from(y),
                        kvm_core::Edge::Bottom => {
                            i64::from(screen.height.saturating_sub(1)) - i64::from(y)
                        }
                    };
                    let credit = if dist_from_edge > i64::from(kvm_core::PHANTOM_START_GUARD_PX) {
                        overflow.min(kvm_core::EDGE_PUSH_PX - 1)
                    } else {
                        overflow
                    };
                    if *hop_edge == Some(edge) {
                        *hop_accum += credit;
                    } else {
                        *hop_edge = Some(edge);
                        *hop_accum = hop_floor + credit;
                    }
                    hop_ready = *hop_accum >= kvm_core::EDGE_PUSH_PX;
                }
                None => {
                    *hop_edge = None;
                    // Restore the entry floor (legacy debit), not zero:
                    // wiping it here made the first inward packet after a
                    // legacy entry re-arm the hair-trigger hop.
                    *hop_accum = hop_floor;
                }
            }
        }
        if hop_ready && !suppress_hop {
            *hop_edge = None;
            *hop_accum = hop_floor;
            if let Some(handoff) = config.layout.handoff_for_motion(
                screen_id,
                x,
                y,
                dx,
                dy,
                config.edge_mode,
                config.double_edge_style,
            ) {
                let screen = config
                    .layout
                    .screen(screen_id)
                    .context("remote pointer screen disappeared during handoff")?;
                // Truth gate: never hand control back while the visible
                // pointer is still mid-screen (see
                // receiver_edge_truth_veto). Non-punitive on refusal:
                // re-pin the tracker to visible truth and keep driving —
                // the next reports retry at report rate.
                if let Some((truth_x, truth_y)) =
                    receiver_edge_truth_veto(config, screen_id, handoff.edge)
                {
                    *remote_cursor = Some((truth_x, truth_y));
                    return Ok(false);
                }
                let next_x = i64::from(x) + i64::from(dx);
                let next_y = i64::from(y) + i64::from(dy);
                let (remainder_dx, remainder_dy) = match handoff.edge {
                    kvm_core::Edge::Left => (
                        next_x.clamp(i64::from(i32::MIN), i64::from(i32::MAX)) as i32,
                        0,
                    ),
                    kvm_core::Edge::Right => (
                        (next_x - i64::from(screen.width - 1))
                            .clamp(i64::from(i32::MIN), i64::from(i32::MAX))
                            as i32,
                        0,
                    ),
                    kvm_core::Edge::Top => (
                        0,
                        next_y.clamp(i64::from(i32::MIN), i64::from(i32::MAX)) as i32,
                    ),
                    kvm_core::Edge::Bottom => (
                        0,
                        (next_y - i64::from(screen.height - 1))
                            .clamp(i64::from(i32::MIN), i64::from(i32::MAX))
                            as i32,
                    ),
                };
                let configured_target_geometry =
                    screen_geometry_for(&config.layout, handoff.target)
                        .context("handoff target screen disappeared")?;
                let target_name = config
                    .layout
                    .screen(handoff.target)
                    .map(|screen| screen.name.clone())
                    .unwrap_or_default();
                // The tracked point lives in the sender's space (see the
                // terminal branch: remote_cursor integrates sender deltas),
                // and this hop request carries it onward in that same space:
                // attach the sender's advertisement as-is. The old
                // screen-number filter compared the sender's self number
                // against our local target number (never equal across
                // machines) and dropped every advertisement (wire=None).
                let (target_x, target_y, screen_geometry) = match peer_screen_geometry {
                    Some(peer_geometry) => {
                        let (x, y) = remap_position(
                            handoff.target_x,
                            handoff.target_y,
                            Some(configured_target_geometry),
                            peer_geometry,
                        );
                        (x, y, Some(peer_geometry))
                    }
                    None => (handoff.target_x, handoff.target_y, None),
                };
                // Rest on exit (every receiver): this hop ends the
                // drive, and a fast fling can reach hop threshold from
                // inside the screen without any placed motion ever
                // putting the visible cursor on the border. Place it on
                // the exit edge now — absolute placement first, the
                // entry warp as the fallback — so the local visible
                // cursor rests at the exact edge it exited through
                // instead of wherever the last placed motion left it.
                {
                    let clamped = kvm_core::clamp_step(screen.width, screen.height, x, y, dx, dy);
                    let (border_x, border_y) =
                        exit_border_point(handoff.edge, clamped, screen.width, screen.height);
                    *remote_cursor = Some((border_x, border_y));
                    if !injector.place_motion(border_x, border_y, screen.width, screen.height) {
                        let _ = injector.warp_cursor(border_x, border_y);
                    }
                }
                write_frame(
                    send,
                    &WireMessage::HandoffRequest {
                        screen_id: handoff.target.0,
                        target_name,
                        x: target_x,
                        y: target_y,
                        dx: remainder_dx,
                        dy: remainder_dy,
                        screen_geometry,
                    },
                )
                .await?;
                return Ok(true);
            }
        }
        // Sub-threshold overflow lands here too: the tracked cursor pins
        // at the border (never past it) and the episode keeps driving.
        if let Some(screen) = config.layout.screen(screen_id) {
            *remote_cursor = Some(kvm_core::clamp_step(
                screen.width,
                screen.height,
                x,
                y,
                dx,
                dy,
            ));
        }
    }
    // The value probe records what actually reaches the OS injector
    // (not what arrived: duplicates/stale returned above never get here).
    // Send failures carry the event values: a failing injector with real
    // values is a different bug than a passing injector fed zeros.
    if let InputEvent::MouseMove { dx, dy } = packet.event {
        applied.record(dx, dy);
    }
    // Absolute placement first: the tracked cursor IS the visible cursor
    // then, so pointer acceleration can never make the two disagree (the
    // mid-screen stop and early-switch class). Relative send remains the
    // fallback for receivers without an honest absolute mapping.
    let mut placed = false;
    if matches!(packet.event, InputEvent::MouseMove { .. }) {
        if let (Some(screen_id), Some((x, y))) = (*remote_screen, *remote_cursor) {
            if let Some(screen) = config.layout.screen(screen_id) {
                placed = injector.place_motion(x, y, screen.width, screen.height);
            }
        }
    }
    if placed {
        return Ok(false);
    }
    if let Err(error) = injector
        .send(packet.event)
        .with_context(|| format!("inject {:?} failed", packet.event))
    {
        // A dead platform injector (torn-down uinput, revoked seat)
        // must not wedge every later episode on this association into
        // silent no-op drives: rebuild once and retry this event
        // before failing the stream. Held-key state replays safely —
        // the sender's release (or its repeats) still arrive and clear
        // the fresh device. The Windows service bridge keeps today's
        // fail-stream (its rebuild reconnects helpers and can stall),
        // so only native injectors rebuild here.
        tracing::warn!(%error, "receiver injector failed; rebuilding once");
        match injector {
            ReceiverInjector::Native(_) => {
                *injector = ReceiverInjector::create(lock_screen_requested)?;
                injector
                    .send(packet.event)
                    .with_context(|| format!("inject {:?} failed after rebuild", packet.event))?;
            }
            #[cfg(target_os = "windows")]
            ReceiverInjector::Service(_) => return Err(error),
        }
    }
    Ok(false)
}

/// Per-session 120ths remainder for peers that predate smooth scroll.
/// Touchpad motion below one detent is debt, not waste: it accumulates here
/// until a whole detent exists, so slow two-finger scrolling still arrives
/// (late and steppy) instead of vanishing entirely.
#[derive(Debug, Default)]
struct WheelDowngrade {
    x: i32,
    y: i32,
}

/// Apply the sender's reverse-scroll setting to one outbound event. Pure
/// for tests. When `reverse` is false this is the identity. When true,
/// wheel deltas are negated on both axes BEFORE pinch expansion and the
/// smooth downgrade debt, so legacy peers, debt math, and census sums all
/// see the reversed direction consistently. Motion, keys, buttons, and
/// pinch gestures pass through untouched: reverse scroll inverts the
/// scroll wheel only, never zoom or pointer motion. The setting lives on
/// the SENDER (the machine whose fingers scroll), so turning it on here
/// reverses scrolling on the driven peer while local scrolling stays
/// normal.
fn apply_reverse_scroll(event: InputEvent, reverse: bool) -> InputEvent {
    if !reverse {
        return event;
    }
    match event {
        InputEvent::SmoothWheel { x, y } => InputEvent::SmoothWheel {
            x: x.saturating_neg(),
            y: y.saturating_neg(),
        },
        InputEvent::Wheel(delta) => InputEvent::Wheel(WheelDelta {
            x: delta.x.saturating_neg(),
            y: delta.y.saturating_neg(),
        }),
        other => other,
    }
}

/// Map one captured event onto what this peer can receive. Smooth-capable
/// peers take everything as captured; older peers get `SmoothWheel`
/// downgraded to whole detents, and `None` while nothing whole exists yet
/// (the caller sends nothing and keeps the remainder). Pure so the
/// determinism is unit-tested.
fn outgoing_wheel_event(
    event: InputEvent,
    peer_smooth: bool,
    debt: &mut WheelDowngrade,
) -> Option<InputEvent> {
    if peer_smooth {
        return Some(event);
    }
    let InputEvent::SmoothWheel { x, y } = event else {
        return Some(event);
    };
    // Like the receiver's bank: NET accumulation, never dropped on
    // reversal. Trackpad sensors jitter sign under a slow finger, and
    // dropping the bank on every micro-flip starves legacy peers forever
    // (nothing whole ever exists). A deliberate turn spends the bank back
    // down — the honest physics. (Live peers are smooth and skip this
    // entirely; this is the legacy-detent path.) A zero axis carries no
    // information and must not touch the other axis's bank.
    debt.x = debt.x.saturating_add(x);
    debt.y = debt.y.saturating_add(y);
    // Truncation toward zero: a sub-detent remainder in either direction
    // waits, instead of firing early on one side (as Euclidean division
    // would for negative motion).
    let detents = WheelDelta {
        x: (debt.x / 120).clamp(i32::from(i16::MIN), i32::from(i16::MAX)) as i16,
        y: (debt.y / 120).clamp(i32::from(i16::MIN), i32::from(i16::MAX)) as i16,
    };
    debt.x -= i32::from(detents.x) * 120;
    debt.y -= i32::from(detents.y) * 120;
    (detents.x != 0 || detents.y != 0).then_some(InputEvent::Wheel(detents))
}

/// Highest accepted sequence for unreliable pointer/wheel traffic. Reliable
/// key/button frames still use `seen_sequences` for duplicate suppression, but
/// motion needs an ordering check because QUIC DATAGRAM has no ordering
/// guarantee. Serial-number arithmetic keeps the check correct across the
/// eventual u64 sequence wrap.
#[derive(Debug, Default)]
struct MotionSequence {
    latest: Option<u64>,
}

impl MotionSequence {
    fn accept(&mut self, sequence: u64) -> bool {
        let accepted = self.latest.is_none_or(|latest| {
            let distance = sequence.wrapping_sub(latest);
            distance != 0 && distance < (1u64 << 63)
        });
        if accepted {
            self.latest = Some(sequence);
        }
        accepted
    }
}

/// Receiver-side motion VALUE probe: the first applied delta, how many
/// applied deltas were exactly zero, and the signed sums. Sits beside the
/// arrival census (`motion`), so one session teardown line separates the
/// three failure shapes: wire zeros (sender probe all-zero), gate drops
/// (applied far below motion), and dead injection (applied real, cursor
/// still pinned — the OS ate it past our last call).
#[derive(Debug, Default)]
struct AppliedMotion {
    first: Option<(i32, i32)>,
    total: u64,
    zero: u64,
    sum_dx: i64,
    sum_dy: i64,
}

impl AppliedMotion {
    fn record(&mut self, dx: i32, dy: i32) {
        if self.first.is_none() {
            self.first = Some((dx, dy));
        }
        self.total += 1;
        if dx == 0 && dy == 0 {
            self.zero += 1;
        }
        self.sum_dx += i64::from(dx);
        self.sum_dy += i64::from(dy);
    }
}

const MAX_SYNC_KEYS: usize = 256;
const MAX_SYNC_BUTTONS: usize = 5;

fn sync_state(state: &InputState) -> Result<()> {
    if state.pressed_keys.len() > MAX_SYNC_KEYS {
        bail!(
            "state synchronization contains {} keys; maximum is {MAX_SYNC_KEYS}",
            state.pressed_keys.len()
        );
    }
    if state.pressed_buttons.len() > MAX_SYNC_BUTTONS {
        bail!(
            "state synchronization contains {} buttons; maximum is {MAX_SYNC_BUTTONS}",
            state.pressed_buttons.len()
        );
    }
    let keys = state.pressed_keys.iter().collect::<BTreeSet<_>>();
    if keys.len() != state.pressed_keys.len() {
        bail!("state synchronization contains duplicate keys");
    }
    let buttons = state.pressed_buttons.iter().collect::<BTreeSet<_>>();
    if buttons.len() != state.pressed_buttons.len() {
        bail!("state synchronization contains duplicate buttons");
    }
    Ok(())
}

enum ReceiverInjector {
    Native(Injector),
    #[cfg(target_os = "windows")]
    Service(ServiceInputProxy),
}

impl ReceiverInjector {
    fn create(lock_screen_requested: bool) -> Result<Self> {
        #[cfg(target_os = "windows")]
        if std::env::args().any(|argument| argument == "--service") {
            return Ok(Self::Service(ServiceInputProxy::create(
                lock_screen_requested,
            )?));
        }
        #[cfg(not(target_os = "windows"))]
        let _ = lock_screen_requested;
        Ok(Self::Native(Injector::create()?))
    }

    fn send(&mut self, event: InputEvent) -> Result<()> {
        match self {
            Self::Native(injector) => injector.send(event).map_err(Into::into),
            #[cfg(target_os = "windows")]
            Self::Service(proxy) => proxy.send(event),
        }
    }

    /// Place one motion step at the tracked local point with an absolute
    /// device, bypassing pointer acceleration. False means this receiver
    /// cannot map the point honestly; the caller sends the event relative
    /// exactly as before.
    fn place_motion(&mut self, x: u32, y: u32, width: u32, height: u32) -> bool {
        match self {
            Self::Native(injector) => injector.place_absolute(x, y, width, height),
            #[cfg(target_os = "windows")]
            Self::Service(proxy) => proxy.place_absolute(x, y, width, height),
        }
    }

    fn send_text(&mut self, text: &str, paste: bool, display: Option<&str>) -> Result<()> {
        match self {
            Self::Native(injector) => injector.send_text(text, paste, display).map_err(Into::into),
            #[cfg(target_os = "windows")]
            Self::Service(proxy) => proxy.send_text(text, paste),
        }
    }

    /// Render one inbound pinch delta as a native two-finger touch
    /// gesture (Linux UinputTouch; Windows renders through `send`
    /// instead and never calls this). Returns true when consumed.
    /// `display` names the session X server for the touch anchor.
    #[cfg(not(target_os = "windows"))]
    fn inject_pinch(&mut self, delta: i32, display: Option<&str>) -> bool {
        match self {
            Self::Native(injector) => injector.inject_pinch(delta, display),
        }
    }

    /// Lift pinch contacts (PinchEnd / teardown). Idempotent.
    #[cfg(not(target_os = "windows"))]
    fn end_pinch(&mut self) {
        match self {
            Self::Native(injector) => injector.end_pinch(),
        }
    }

    /// Whether a key is currently held in the native injector. Feeds the
    /// receiver-side pinch fallback (see `handle_inbound_pinch`) so the
    /// synthetic zoom Ctrl never fights a physically held one. The service
    /// bridge tracks holds helper-side and cannot answer here — it reports
    /// false, and that path never needs the answer (Windows renders pinch
    /// natively, with no synthetic Ctrl at all).
    fn key_pressed(&self, usage: HidUsage) -> bool {
        match self {
            Self::Native(injector) => injector.key_pressed(usage),
            #[cfg(target_os = "windows")]
            Self::Service(_) => false,
        }
    }

    fn ensure_session(&self) -> Result<()> {
        match self {
            Self::Native(_) => Ok(()),
            #[cfg(target_os = "windows")]
            Self::Service(proxy) => proxy.ensure_session(),
        }
    }

    /// Collect per-helper injection receipts at session teardown. Native
    /// injectors report inline (send errors already carry values), so
    /// only the service bridge — whose helper verdicts otherwise never
    /// reach the journal — answers here. Windows-service builds only;
    /// other platforms have no helper bridge to ask.
    #[cfg(target_os = "windows")]
    fn take_receipts(&mut self) -> crate::windows_helper::InjectionReceipts {
        match self {
            Self::Service(proxy) => proxy.take_receipts(),
            Self::Native(_) => crate::windows_helper::InjectionReceipts::default(),
        }
    }

    /// Announce the drive-target dims for ballistics-proof absolute
    /// motion. Both the helper bridge and the native Windows injector
    /// integrate in this space as a fallback when live placement is not
    /// available; the dims are LOCAL logical pixels so the integration
    /// matches the daemon's tracked cursor exactly.
    #[cfg(target_os = "windows")]
    fn set_target_size(&mut self, width: u32, height: u32) {
        match self {
            Self::Service(proxy) => proxy.set_target_size(width, height),
            Self::Native(injector) => injector.set_absolute_target(width, height),
        }
    }

    /// Prime the interactive-desktop truth cache from the helpers (see
    /// HELPER_DISPLAY_DIMS): logical dims + DPI the Session-0 service
    /// can never measure itself. Cached process-wide after the first
    /// answer (dims are boot-stable); a silent fleet keeps None and
    /// every consumer falls back exactly as before.
    #[cfg(target_os = "windows")]
    fn prime_helper_dims(&mut self) -> Option<(u32, u32)> {
        if let Some((width, height, _)) = helper_display_dims() {
            return Some((width, height));
        }
        if let Self::Service(proxy) = self {
            if let Some((_, _, logical_width, logical_height, dpi)) = proxy.primary_dims() {
                note_helper_display_dims(logical_width, logical_height, dpi);
                return Some((logical_width, logical_height));
            }
        }
        None
    }

    fn warp_cursor(&mut self, x: u32, y: u32) -> Result<()> {
        match self {
            Self::Native(_) => {
                // Linux receivers MUST place the OS cursor at the entry
                // point (Deskflow Client::enter parity): without this warp
                // the peer drives a virtual edge cursor while the visible
                // one sits wherever it was — entries land mid-screen and
                // every later exit looks like it fires mid-screen. The
                // headless daemon has no DISPLAY of its own, so it warps
                // through the session-published display (the UI grants
                // access at startup); without one it warns and drives
                // unplaced rather than failing the episode.
                #[cfg(target_os = "linux")]
                {
                    // Cookie first: without it a dead xhost grant fails the
                    // connect below, which used to surface as entries at
                    // the stored position (notably on the lockscreen).
                    seed_session_xauthority();
                    let display = receiver_display().or_else(|| {
                        // Never silently drive unplaced when the ordinary
                        // local display is worth one attempt: a failed
                        // :0 warp warns at the call site and drives
                        // unplaced exactly like before, while a missing
                        // sidecar on a live desktop still gets its warp.
                        tracing::warn!(x, y, "no session display for entry warp; trying :0");
                        Some(":0".to_owned())
                    });
                    // The let-else above always yields Some; keep the shape
                    // total so a future None stays drive-unplaced, not a
                    // panic in the input path.
                    let Some(display) = display else {
                        tracing::debug!(
                            x,
                            y,
                            "no session display for entry warp; driving unplaced"
                        );
                        return Ok(());
                    };
                    kvm_platform::capture::warp_cursor_on(Some(&display), x, y)
                        .map_err(anyhow::Error::from)
                }
                #[cfg(not(any(target_os = "linux", target_os = "windows")))]
                {
                    let _ = (x, y);
                    Ok(())
                }
                // Windows receivers in the interactive session warp exactly
                // like Linux ones (entry edge at the sender's exit height):
                // without this the peer drives relative motion from the
                // stale OS position, so Mint->Windows entries land where
                // the Windows cursor was last parked instead of matching
                // the Mint exit height. The service path above already
                // warped; only the interactive-session Native path no-oped.
                #[cfg(target_os = "windows")]
                {
                    // Verified entry warp (native path): retry-with-readback
                    // so a failed/refused placement can't start the drive
                    // unplaced from a stale position while the tracker
                    // believes the snapped edge.
                    kvm_platform::capture::warp_cursor_verified(x, y).map_err(anyhow::Error::from)
                }
            }
            #[cfg(target_os = "windows")]
            Self::Service(proxy) => proxy.warp_cursor(x, y),
        }
    }

    fn release_all(&mut self) -> Result<()> {
        match self {
            Self::Native(injector) => injector.release_all().map_err(Into::into),
            #[cfg(target_os = "windows")]
            Self::Service(proxy) => proxy.release_all(),
        }
    }

    fn sync_state(&mut self, state: &InputState) -> Result<()> {
        self.release_all()?;
        for usage in &state.pressed_keys {
            self.send(InputEvent::Key(kvm_core::KeyEvent {
                usage: *usage,
                pressed: true,
                // State restore, not typematic: a fresh press the
                // receiver must hold (repeats follow on the wire).
                repeat: false,
            }))?;
        }
        for button in &state.pressed_buttons {
            self.send(InputEvent::MouseButton {
                button: *button,
                pressed: true,
            })?;
        }
        Ok(())
    }
}

struct PairingRequest {
    local_node_name: String,
    node_name: String,
    claimed_fingerprint: String,
    /// Typed station code from the initiator, if it entered one. Verified
    /// against the rotating station code; a match pre-approves the pairing
    /// with no local click needed.
    pairing_code: Option<String>,
    /// Device kind learned from the wire (desktop vs Android): stored in
    /// the peer book so every roster can mark Android yellow.
    client_kind: kvm_core::ClientKind,
}

async fn handle_pairing(
    conn: &quinn::Connection,
    send: &mut quinn::SendStream,
    recv: &mut quinn::RecvStream,
    peers: Arc<tokio::sync::RwLock<PeerBook>>,
    actual_peer_fingerprint: &str,
    pairing_approvals: crate::control::PairingApprovals,
    request: PairingRequest,
) -> Result<()> {
    let PairingRequest {
        local_node_name,
        node_name,
        claimed_fingerprint,
        pairing_code,
        client_kind,
    } = request;
    if claimed_fingerprint != actual_peer_fingerprint {
        reject(send, "pairing identity does not match the certificate").await?;
        bail!("pairing identity mismatch");
    }
    let identity = Identity::load_or_create(&data_dir())?;
    let local_fingerprint = identity.fingerprint_hex();
    let verification_code =
        kvm_protocol::pairing::verification_code(&local_fingerprint, actual_peer_fingerprint);
    // Typed-code pairing (MWB security-key model): the initiator typed the
    // digits shown on this machine's screen, proving human presence here
    // without any popup, simultaneity, or second screen-watch. Pre-approve:
    // no pending is registered, no local click is needed, and the decision
    // lands in the audit trail instead of the approval queue. A wrong code
    // simply falls through to the compare-codes flow below.
    let now_secs = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs();
    let typed_code_accepted = pairing_code.as_deref().is_some_and(|code| {
        kvm_protocol::pairing::station_code_valid(&local_fingerprint, code, now_secs)
    });
    if typed_code_accepted {
        audit_event(
            &data_dir(),
            &format!(
                "pairing-code-accepted fingerprint={actual_peer_fingerprint} remote={}",
                conn.remote_address()
            ),
        );
    }
    write_frame(
        send,
        &WireMessage::PairChallenge {
            node_name: local_node_name.clone(),
            fingerprint_hex: local_fingerprint.clone(),
            verification_code: Some(verification_code.clone()),
            // The initiator typed this machine's rotating code: it already
            // approved itself, so its UI must finish without a compare
            // screen and without asking anyone here to click.
            pre_approved: typed_code_accepted,
        },
    )
    .await?;
    // Register the request for local approval RIGHT NOW — while the
    // initiator compares codes — not only after it confirms. Otherwise the
    // station UI can never show the request during the code check, and the
    // ceremony can never complete. The initiator's PairConfirm and the local
    // Allow/Deny race in either order; both must arrive before trust is
    // granted. Whichever side approves first, its decision is held until the
    // other side arrives. (Skipped for typed-code pairings: nobody needs to
    // click anything there.)
    let waiter = if typed_code_accepted {
        None
    } else {
        let pending = kvm_protocol::control::PendingPairing {
            node_name: node_name.clone(),
            fingerprint_hex: actual_peer_fingerprint.to_owned(),
            address: conn.remote_address().to_string(),
            verification_code,
        };
        match pairing_approvals.register(pending).await {
            Ok(waiter) => Some(waiter),
            Err(error) => {
                let _ = reject(send, &format!("{error:#}")).await;
                bail!("pairing not registered: {error:#}");
            }
        }
    };
    // Bound the confirmation wait like the local approval window (30
    // minutes): an initiator that walks away mid-ceremony must not hold a
    // pairing task (and the initiator's open channel) forever. Expiry
    // closes the station side, which tells a lingering initiator to clear
    // its code screen instead of showing stale digits.
    const PAIRING_CONFIRM_TIMEOUT_SECS: u64 = 1800;
    let confirmed = async {
        let incoming = tokio::time::timeout(
            std::time::Duration::from_secs(PAIRING_CONFIRM_TIMEOUT_SECS),
            read_frame(recv),
        )
        .await
        .map_err(|_| anyhow::anyhow!("pairing confirmation timed out"))?
        .map_err(|error| anyhow::anyhow!("pairing stream failed: {error:#}"))?;
        match incoming.context("peer closed pairing stream")? {
            WireMessage::PairConfirm {
                server_fingerprint_hex,
            } if server_fingerprint_hex == identity.fingerprint_hex() => Ok(()),
            WireMessage::Reject { reason } => {
                Err(anyhow::anyhow!("initiator aborted pairing: {reason}"))
            }
            other => Err(anyhow::anyhow!("invalid pairing confirmation: {other:?}")),
        }
    };
    tokio::pin!(confirmed);
    tokio::select! {
        _ = conn.closed() => {
            if let Some(waiter) = &waiter {
                waiter.cancel().await;
            }
            bail!("peer disconnected before pairing completed");
        }
        result = &mut confirmed => {
            if let Err(error) = result {
                if let Some(waiter) = &waiter {
                    waiter.cancel().await;
                }
                let _ = reject(send, &format!("{error:#}")).await;
                return Err(error);
            }
        }
    }
    // The initiator approved the codes; now the LOCAL decision (which may
    // already have been made minutes ago — it was held in the channel).
    // Typed-code pairings skip this: the typed digits were the approval.
    let approved = match waiter {
        Some(waiter) => waiter.wait().await?,
        None => typed_code_accepted,
    };
    if !approved {
        reject(send, "pairing was rejected or timed out locally").await?;
        audit_event(
            &data_dir(),
            &format!(
                "pairing-rejected fingerprint={actual_peer_fingerprint} remote={}",
                conn.remote_address()
            ),
        );
        bail!("pairing was rejected or timed out locally");
    }
    let dialable_addr =
        std::net::SocketAddr::new(conn.remote_address().ip(), DEFAULT_PORT).to_string();
    peers.write().await.pin_with_kind(
        node_name,
        actual_peer_fingerprint.to_owned(),
        Some(dialable_addr),
        client_kind,
    )?;
    // A completed pairing IS a link approval for the link born right
    // after it: the human approved this exact device seconds ago, so its
    // first link epoch passes silently instead of popping a second
    // approval for the same decision.
    crate::control::link_approvals()
        .note_paired(actual_peer_fingerprint)
        .await;
    write_frame(
        send,
        &WireMessage::Accepted {
            lock_screen_enabled: false,
            clipboard_enabled: false,
            screen_geometry: None,
            smooth_scroll: true,
            pinch_zoom: true,
            // Pairing completion carries no input session; no lane.
            motion_lane: false,
            udp_motion: false,
            overshoot_entry: false,
        },
    )
    .await?;
    send.finish()?;
    // Keep the QUIC connection alive until the final pairing result
    // has been acknowledged by the peer. Dropping the last
    // Connection handle immediately can turn a valid final frame into
    // a connection close before the initiator's application reads it.
    let _ = tokio::time::timeout(Duration::from_secs(2), send.stopped()).await;
    audit_event(
        &data_dir(),
        &format!(
            "pairing-completed fingerprint={actual_peer_fingerprint} remote={}",
            conn.remote_address()
        ),
    );
    tracing::info!(peer = %actual_peer_fingerprint, remote = %conn.remote_address(), "paired peer");
    Ok(())
}

/// USB HID usage for Scroll Lock. Every capture backend decodes the
/// platform key to this usage (Windows scan 0x46, evdev 70, X11 keycode 78),
/// so hotkey detection below is platform independent. Deskflow parity: the
/// lock key holds the cursor on the current screen; in fixed takeover there
/// is no local screen to hold, so it restores local control by exiting.
const SCROLL_LOCK_USAGE: u16 = 0x47;

fn is_scroll_lock_press(event: &kvm_core::InputEvent) -> bool {
    matches!(
        event,
        kvm_core::InputEvent::Key(kvm_core::KeyEvent { usage, pressed: true, .. })
            if *usage == SCROLL_LOCK_USAGE
    )
}

/// USB HID usages for the Ctrl+Shift+number switch chord. The Fn layer
/// never reaches the OS reliably (Ctrl+Shift+number was the first request
/// and does not work on the user's keyboards), so the chord is the
/// literal one the user asked for: Ctrl+Shift+1..9. Digit row usages are
/// 0x1e..0x26 (1..9); the numpad digits 0x59..0x61 count too.
const HOTKEY_DIGIT1_USAGE: u16 = 0x1e;
const HOTKEY_DIGIT9_USAGE: u16 = 0x26;
const HOTKEY_NUMPAD1_USAGE: u16 = 0x59;
const HOTKEY_NUMPAD9_USAGE: u16 = 0x61;
const HID_LEFT_CTRL_USAGE: u16 = 0xe0;
const HID_RIGHT_CTRL_USAGE: u16 = 0xe4;
const HID_LEFT_SHIFT_USAGE: u16 = 0xe1;
const HID_RIGHT_SHIFT_USAGE: u16 = 0xe5;

/// Return the requested one-based computer number when this event is a
/// fresh Ctrl+Shift+1..9 press. Releases and auto-repeats are not
/// switches, and neither modifier alone ever switches.
fn hotkey_switch_number(
    event: &kvm_core::InputEvent,
    state: &kvm_core::InputState,
) -> Option<usize> {
    let kvm_core::InputEvent::Key(key) = event else {
        return None;
    };
    if !key.pressed || key.repeat {
        return None;
    }
    let number = if (HOTKEY_DIGIT1_USAGE..=HOTKEY_DIGIT9_USAGE).contains(&key.usage) {
        usize::from(key.usage - HOTKEY_DIGIT1_USAGE) + 1
    } else if (HOTKEY_NUMPAD1_USAGE..=HOTKEY_NUMPAD9_USAGE).contains(&key.usage) {
        usize::from(key.usage - HOTKEY_NUMPAD1_USAGE) + 1
    } else {
        return None;
    };
    let held = |usages: [u16; 2]| {
        state
            .pressed_keys
            .iter()
            .any(|usage| usages.contains(usage))
    };
    let ctrl_held = held([HID_LEFT_CTRL_USAGE, HID_RIGHT_CTRL_USAGE]);
    let shift_held = held([HID_LEFT_SHIFT_USAGE, HID_RIGHT_SHIFT_USAGE]);
    (ctrl_held && shift_held).then_some(number)
}

struct ConnectPolicy<'a> {
    node_name: &'a str,
    request_lock_screen: bool,
    mode: Mode,
    clipboard_enabled: bool,
    screen_geometry: Option<ScreenGeometry>,
    /// Administrative link epoch both sides share (None for the fixed-peer
    /// diagnostic commands and older callers: no banning applies to them).
    link_id: Option<u64>,
    /// Dialer wants pointer motion over the UDP fast path when the peer
    /// agrees. Requires `link_id` (the UDP key derives from it); without a
    /// link the handshake stays on the episode stream.
    udp_motion: bool,
}

impl Clone for ConnectPolicy<'_> {
    fn clone(&self) -> Self {
        *self
    }
}

impl Copy for ConnectPolicy<'_> {}

/// True when a dial failed because the peer does not know the identity we
/// presented — locally ("not paired") or remotely ("peer rejected session:
/// ... not paired"). Only this narrow case retries with the alternate local
/// identity; network and policy failures surface immediately.
fn unknown_peer_rejection(error: &anyhow::Error) -> bool {
    error
        .chain()
        .any(|cause| cause.to_string().contains("is not paired"))
}

/// Alternate dial state for the unknown-peer retry: the system identity and
/// a merged peer book (user book plus system entries), used when this
/// process runs as the desktop user but the peer only trusts the identity
/// this machine shows as a pairing station (and vice versa). Returns None
/// when there is no usable alternate (same directory, unreadable key, or
/// identical fingerprint).
fn load_fallback_dial(
    dir: &std::path::Path,
    primary_fingerprint: &str,
) -> Option<(Identity, PeerBook)> {
    let system = system_data_dir();
    if system == dir {
        return None;
    }
    let identity = Identity::load_or_create(&system).ok()?;
    if identity.fingerprint_hex() == primary_fingerprint {
        return None;
    }
    let mut merged = PeerBook::load_or_create(dir).ok()?;
    if let Ok(system_book) = PeerBook::load_or_create(&system) {
        for peer in system_book.peers {
            if !merged.is_pinned(&peer.fingerprint_hex) {
                merged.peers.push(peer);
            }
        }
    }
    tracing::info!("alternate local identity available for unknown-peer retry");
    Some((identity, merged))
}

/// Fast courtesy path: one `LinkEnded` frame on the peer's already
/// authenticated association. Returns false when there is no live
/// association or the stream cannot be opened (half-open, congested,
/// peer child gone), so the caller falls back to the cold dial.
async fn notify_peer_ended_live(
    fingerprint_hex: &str,
    link_id: Option<u64>,
    dir: &std::path::Path,
) -> bool {
    let Some(conn) = live_peer_connection(fingerprint_hex) else {
        return false;
    };
    let attempt = async {
        let (mut send, _recv) = conn.open_bi().await?;
        write_frame(&mut send, &WireMessage::LinkEnded { link_id }).await?;
        let _ = send.finish();
        Ok::<(), anyhow::Error>(())
    };
    match tokio::time::timeout(Duration::from_millis(1_500), attempt).await {
        Ok(Ok(())) => {
            audit_event(
                dir,
                &format!("link-end-notified-live peer={fingerprint_hex} link_id={link_id:?}"),
            );
            true
        }
        Ok(Err(error)) => {
            audit_event(
                dir,
                &format!(
                    "link-end-live-failed peer={fingerprint_hex} link_id={link_id:?} error={error:#}; falling back to a cold notify"
                ),
            );
            false
        }
        Err(_) => {
            audit_event(
                dir,
                &format!(
                    "link-end-live-timeout peer={fingerprint_hex} link_id={link_id:?}; falling back to a cold notify"
                ),
            );
            false
        }
    }
}

/// Deliver our Disconnect to the peer's daemon (see `LinkEnded`):
/// cold-dial the paired peer, send one bare frame, close. Best-effort
/// with an 8s cap: a peer that is already gone learns nothing and needs
/// nothing — local teardown proceeds either way. Never opens a session
/// (no Hello), so this cannot resurrect anything or disturb the ban sets.
/// The peer application-layer checks our fingerprint before acting, so a
/// stranger's association cannot trigger anything.
pub(crate) async fn notify_peer_ended(
    peers: &PeerBook,
    fingerprint_hex: &str,
    link_id: Option<u64>,
    dir: &std::path::Path,
) -> Result<()> {
    let address = peers
        .peers
        .iter()
        .find(|peer| peer.fingerprint_hex == fingerprint_hex)
        .and_then(|peer| peer.address.clone())
        .context("no dialable address for peer")?;
    notify_peer_ended_at(&address, link_id, dir).await
}

/// [`notify_peer_ended`] with the address already known: an outbound
/// child's lease carries the exact address it verified and dialed, so
/// teardown never has to trust a possibly stale peer-book entry (or fail
/// when the book holds none at all).
pub(crate) async fn notify_peer_ended_at(
    address: &str,
    link_id: Option<u64>,
    dir: &std::path::Path,
) -> Result<()> {
    let identity = Identity::load_or_create(dir)?;
    let endpoint = transport::make_client_endpoint(&identity)?;
    let addr = normalize_addr(address)?;
    let connecting = endpoint.connect(addr, "thekvm").context("notify connect")?;
    // Best-effort Disconnect courtesy: 3s bounds, never the old 8s. A
    // gone peer must not stall local teardown (the UI blocks on this
    // reply) — slow notifies compound ban/re-epoch storms while the user
    // mashes Connect waiting for the UI to come back.
    let conn = tokio::time::timeout(Duration::from_secs(3), connecting)
        .await
        .context("notify handshake timed out")?
        .context("notify handshake")?;
    let (mut send, _recv) = tokio::time::timeout(Duration::from_secs(3), conn.open_bi())
        .await
        .context("notify stream open timed out")?
        .context("notify stream open")?;
    write_frame(&mut send, &WireMessage::LinkEnded { link_id }).await?;
    let _ = send.finish();
    Ok(())
}

/// Push one multi-node arrangement to one pinned peer (see
/// [`ControlRequest::PushMesh`]): fresh pinned connection, one bare
/// MeshConfig frame, close. No Hello, so no input session is ever opened
/// and no drive state is disturbed. Best-effort with tight caps.
pub(crate) async fn push_mesh_to_peer(
    peers: &PeerBook,
    fingerprint_hex: &str,
    mesh: &MeshConfig,
    dir: &std::path::Path,
) -> Result<()> {
    let address = peers
        .peers
        .iter()
        .find(|peer| peer.fingerprint_hex == fingerprint_hex)
        .and_then(|peer| peer.address.clone())
        .context("no dialable address for peer")?;
    let identity = Identity::load_or_create(dir)?;
    let endpoint = transport::make_pinned_client_endpoint(&identity, fingerprint_hex)?;
    let addr = normalize_addr(&address)?;
    let connecting = endpoint
        .connect(addr, "thekvm")
        .context("mesh push connect")?;
    let conn = tokio::time::timeout(Duration::from_secs(5), connecting)
        .await
        .context("mesh push handshake timed out")?
        .context("mesh push handshake")?;
    let (mut send, _recv) = tokio::time::timeout(Duration::from_secs(3), conn.open_bi())
        .await
        .context("mesh push stream open timed out")?
        .context("mesh push stream open")?;
    write_frame(&mut send, &WireMessage::MeshConfig(mesh.clone())).await?;
    let _ = send.finish();
    Ok(())
}

/// Dial with automatic identity fallback: the primary identity first; when
/// the peer reports us unknown and an alternate local identity exists, one
/// retry with it. Trust never weakens — either identity must be pinned by
/// the peer; this only survives the user-vs-service identity split that
/// pairing ceremonies naturally produce on each machine.
async fn dial_session(
    primary_identity: &Identity,
    peers: &PeerBook,
    address: &str,
    policy: ConnectPolicy<'_>,
    intended_fingerprint: Option<&str>,
    dir: &std::path::Path,
) -> Result<(
    quinn::Connection,
    quinn::SendStream,
    quinn::RecvStream,
    Option<quinn::SendStream>,
    SessionCapabilities,
)> {
    match connect_input(
        primary_identity,
        peers,
        address,
        policy,
        intended_fingerprint,
    )
    .await
    {
        Ok(session) => {
            // The book heals on EVERY verified dial, not only on cold
            // episode opens: this address just completed the handshake
            // (DHCP moves, UI dial-back children with explicit addresses,
            // manual dials), so record it before a later cold dial has to
            // guess from a stale entry and knock on a dead address for
            // 60s. Fingerprint-verified truth — an address only decides
            // where to knock.
            if let Ok(presented) = peer_fingerprint(&session.0) {
                note_peer_address(dir, &presented, address);
            }
            Ok(session)
        }
        Err(first) if unknown_peer_rejection(&first) => {
            let primary_fp = primary_identity.fingerprint_hex();
            match load_fallback_dial(dir, &primary_fp) {
                Some((identity, merged)) => {
                    tracing::info!(peer = %address, "peer reports this computer unknown; retrying with the alternate local identity");
                    let session =
                        connect_input(&identity, &merged, address, policy, intended_fingerprint)
                            .await?;
                    if let Ok(presented) = peer_fingerprint(&session.0) {
                        note_peer_address(dir, &presented, address);
                    }
                    Ok(session)
                }
                None => Err(first),
            }
        }
        Err(other) => Err(other),
    }
}

/// Address the station side dials back for its half of a link: the inbound
/// IP (always fresh, even across DHCP moves) on the peer book's saved port
/// when one exists, else the inbound IP on the standard daemon port. The
/// book's saved IP is only used verbatim when it already matches the inbound
/// IP — a stale book IP after a DHCP lease change used to make every
/// dial-back (and every reconnect's reverse half) knock on a dead address
/// while the dialer showed Connected and the station showed nothing, with
/// neither direction crossing. NEVER the socket's remote address verbatim:
/// that is an ephemeral source port, and dialling it back fails forever —
/// the defect that made Both-ways return control impossible. Pure so the
/// determinism is unit-tested.
fn dialable_peer_address(
    peers: &PeerBook,
    fingerprint: &str,
    peer_name: &str,
    inbound_remote: SocketAddr,
) -> String {
    if let Ok(saved) = resolve_peer_address(peers, fingerprint, peer_name) {
        // Preserve a custom listen port from the book, but always trust the
        // live inbound IP over a possibly stale saved IP (DHCP moves).
        if let Ok(saved_addr) = saved.parse::<SocketAddr>() {
            if saved_addr.ip() == inbound_remote.ip() {
                return saved;
            }
            return std::net::SocketAddr::new(inbound_remote.ip(), saved_addr.port()).to_string();
        }
        // Unparseable saved value (hostname, etc.): keep today's behavior.
        return saved;
    }
    std::net::SocketAddr::new(inbound_remote.ip(), DEFAULT_PORT).to_string()
}

/// Resolve a dial address for a layout peer fingerprint: the exact entry's
/// address first; otherwise a same-named sibling entry's address (same
/// machine, re-paired identity — the address moved with it). Fingerprint
/// verification at handshake stays strict; an address only decides where
/// to knock.
fn resolve_peer_address(peers: &PeerBook, fingerprint: &str, peer_name: &str) -> Result<String> {
    if let Some(address) = peers
        .peers
        .iter()
        .find(|peer| peer.fingerprint_hex == fingerprint)
        .and_then(|peer| peer.address.as_deref())
        .filter(|address| !address.trim().is_empty())
    {
        return Ok(address.to_owned());
    }
    if let Some(address) = peers
        .peers
        .iter()
        .find(|peer| {
            peer.fingerprint_hex != fingerprint
                && !peer.name.trim().is_empty()
                && peer.name == peer_name
        })
        .and_then(|peer| peer.address.as_deref())
        .filter(|address| !address.trim().is_empty())
    {
        tracing::info!("dialling the intended peer via a same-named sibling entry's address");
        return Ok(address.to_owned());
    }
    anyhow::bail!("target screen peer has no saved address")
}

/// Retire ghost identities: same device name, different fingerprint than
/// the peer that just completed a verified session. Two faces for one
/// machine (service cert vs interactive-user cert) used to accumulate here
/// and flap the link — adoption churn, sibling-address redials,
/// input-permit races. The LIVE fingerprint wins; the ghosts lose trust
/// (in-memory and on file) with an audit line. A genuinely re-paired
/// machine presents its new face the same way and retires the old one.
async fn retire_ghost_identities(
    peers: &Arc<tokio::sync::RwLock<PeerBook>>,
    dir: &std::path::Path,
    node_name: &str,
    live_fingerprint: &str,
    audit_dir: &std::path::Path,
) {
    if node_name.trim().is_empty() {
        return;
    }
    let ghosts: Vec<String> = {
        let book = peers.read().await;
        book.peers
            .iter()
            .filter(|peer| peer.name == node_name && peer.fingerprint_hex != live_fingerprint)
            .map(|peer| peer.fingerprint_hex.clone())
            .collect()
    };
    if ghosts.is_empty() {
        return;
    }
    let mut retired = 0u32;
    if let Ok(mut file_book) = PeerBook::load_or_create(dir) {
        for ghost in &ghosts {
            match file_book.unpin(ghost) {
                Ok(true) => retired += 1,
                Ok(false) => {}
                Err(error) => {
                    tracing::debug!(%error, %ghost, "cannot retire ghost identity from peer book")
                }
            }
        }
    }
    {
        let mut live_book = peers.write().await;
        for ghost in &ghosts {
            let _ = live_book.unpin(ghost);
        }
    }
    tracing::warn!(
        peer = node_name,
        live = live_fingerprint,
        ghosts = ghosts.len(),
        retired,
        "retired ghost identities for a verified peer; one face per machine from here on"
    );
    audit_event(
        audit_dir,
        &format!(
            "ghost-identities-retired peer={node_name} live={live_fingerprint} ghosts={}",
            ghosts.len()
        ),
    );
}

/// Record a working address for a fingerprint in a peer book (best effort,
/// logged). Keeps dial addresses fresh across DHCP changes and heals
/// entries pinned without one.
fn note_peer_address(dir: &std::path::Path, fingerprint: &str, address: &str) {
    match PeerBook::load_or_create(dir) {
        Ok(mut book) => {
            let current = book
                .peers
                .iter()
                .find(|peer| peer.fingerprint_hex == fingerprint)
                .and_then(|peer| peer.address.clone());
            if current.as_deref() != Some(address) {
                let name = book
                    .peers
                    .iter()
                    .find(|peer| peer.fingerprint_hex == fingerprint)
                    .map(|peer| peer.name.clone())
                    .unwrap_or_else(|| fingerprint.to_owned());
                match book.pin_with_address(name, fingerprint.to_owned(), Some(address.to_owned()))
                {
                    Ok(()) => tracing::info!("recorded working address for known peer"),
                    Err(error) => tracing::debug!(%error, "cannot record peer address"),
                }
            }
        }
        Err(error) => tracing::debug!(%error, "cannot open peer book to record address"),
    }
}

async fn connect_input(
    identity: &Identity,
    peers: &PeerBook,
    address: &str,
    policy: ConnectPolicy<'_>,
    intended_fingerprint: Option<&str>,
) -> Result<(
    quinn::Connection,
    quinn::SendStream,
    quinn::RecvStream,
    Option<quinn::SendStream>,
    SessionCapabilities,
)> {
    if !mode_allows_outgoing(policy.mode) {
        bail!("receiver-only mode cannot initiate an input session");
    }
    let addr = normalize_addr(address)?;
    // Pin the TLS handshake to the intended peer when the address owner
    // agrees with it (the normal case). When dialling a sibling address for
    // the intended fingerprint — same machine, re-paired identity, address
    // carried by the newer book entry — pinning to the address owner would
    // fail the handshake even though either fingerprint is trusted, so stay
    // unpinned: the fingerprint check below runs against the SAME
    // connection object (no TOCTOU), keeping trust exactly as strict.
    let owner = saved_peer_fingerprint(peers, addr);
    let pin_to = match (intended_fingerprint, owner) {
        (Some(intended), Some(owner)) if owner == intended => Some(intended),
        (Some(intended), None) => Some(intended),
        (Some(_), Some(_)) => {
            tracing::info!(
                peer = %addr,
                "dialling a sibling address for the intended peer; TLS pinning relaxed, peer-book check still enforced"
            );
            None
        }
        (None, Some(owner)) => Some(owner),
        (None, None) => None,
    };
    let endpoint = if let Some(expected_fingerprint) = pin_to {
        transport::make_pinned_client_endpoint(identity, expected_fingerprint)?
    } else {
        // Keep first-run/manual-address compatibility; the application layer
        // still rejects an unpaired certificate before opening an input
        // session. Pairing writes the canonical address, so normal startup
        // connections take the TLS-pinned branch above.
        transport::make_client_endpoint(identity)?
    };
    let conn = tokio::time::timeout(
        Duration::from_millis(2500),
        endpoint.connect(addr, "thekvm")?,
    )
    .await
    .map_err(|_| anyhow::anyhow!("connect to {addr} timed out"))??;
    let fingerprint = peer_fingerprint(&conn)?;
    if !peers.is_pinned(&fingerprint) {
        bail!("peer {addr} is not paired (fingerprint {fingerprint})");
    }
    let (send, recv, motion_send, capabilities) = open_episode_stream(&conn, policy).await?;
    Ok((conn, send, recv, motion_send, capabilities))
}

/// Open one drive episode on a live association: a fresh bidirectional
/// stream plus the Hello/Accepted handshake, without touching TLS. This is
/// the second half of a cold dial AND the whole of every later episode on
/// the warm link association, so screen-edge crossings skip endpoint setup
/// and the QUIC handshake entirely.
///
/// Returns the episode streams plus an optional MOTION LANE: when both
/// sides negotiate it, the sender opens a second (send-only) stream that
/// carries nothing but `MouseMove` frames. Pointer floods then have their
/// own flow-control window and loss domain — a stalled motion packet
/// delays the cursor by one RTT instead of head-of-line-blocking the
/// keystroke behind it. The shared sequence counter spans both streams,
/// so the receiver's dedup/stale sets keep working unchanged. `None` for
/// older peers (everything rides the episode stream, as before).
async fn open_episode_stream(
    conn: &quinn::Connection,
    policy: ConnectPolicy<'_>,
) -> Result<(
    quinn::SendStream,
    quinn::RecvStream,
    Option<quinn::SendStream>,
    SessionCapabilities,
)> {
    let ConnectPolicy {
        node_name,
        request_lock_screen,
        mode,
        clipboard_enabled,
        screen_geometry,
        link_id,
        udp_motion,
    } = policy;
    // Warm topology crossings call this directly (bypassing dial_session's
    // connect_input gate). Without the same check here, a receiver-only
    // node sends a Hello the peer is required to reject — one-way control.
    if !mode_allows_outgoing(mode) {
        bail!("receiver-only mode cannot initiate an input session");
    }
    let (mut send, mut recv) = conn.open_bi().await?;
    // UDP fast-path motion needs a link epoch to derive its key from; without
    // one the handshake stays on the episode stream even when requested.
    // (The clipboard offer is captured before the Accept shadows it, for
    // the per-episode caps line below.)
    let offer_clipboard = clipboard_enabled;
    let want_udp_motion = udp_motion && link_id.is_some();
    write_frame(
        &mut send,
        &WireMessage::Hello(Hello {
            node_name: node_name.to_owned(),
            mode,
            client_kind: kvm_core::ClientKind::Desktop,
            lock_screen_requested: request_lock_screen,
            clipboard_enabled,
            screen_geometry,
            // This side captures and understands touchpad smooth scroll.
            smooth_scroll: true,
            // This side may emit raw pinch gestures; the receiver's
            // Accepted decides whether they cross the wire as-is or are
            // expanded into Ctrl+wheel first.
            pinch_zoom: true,
            // This side opens a motion lane when the receiver accepts one.
            motion_lane: true,
            link_id,
            udp_motion: want_udp_motion,
            // This sender computes overshoot-model wirepoints (see Hello).
            overshoot_entry: true,
        }),
    )
    .await?;
    match read_frame(&mut recv)
        .await?
        .context("peer closed before accepting session")?
    {
        WireMessage::Accepted {
            clipboard_enabled,
            screen_geometry,
            smooth_scroll,
            pinch_zoom,
            motion_lane,
            udp_motion: peer_udp_motion,
            overshoot_entry: peer_overshoot_entry,
            ..
        } => {
            let capabilities = SessionCapabilities {
                clipboard_enabled,
                screen_geometry,
                smooth_scroll,
                pinch_zoom,
                udp_motion: want_udp_motion && peer_udp_motion,
                overshoot_entry: peer_overshoot_entry,
            };
            // One line per episode naming the negotiated caps: the journal
            // proves what each crossing offered/accepted instead of
            // guessing (UDP fallback? clipboard poisoned by a headless
            // receiver?) after the fact.
            tracing::info!(
                offer_udp_motion = want_udp_motion,
                peer_udp_motion,
                udp_motion = capabilities.udp_motion,
                offer_clipboard,
                peer_clipboard = clipboard_enabled,
                clipboard = capabilities.clipboard_enabled,
                "episode caps negotiated"
            );
            // The receiver agreed to a motion lane: open it now, before
            // any input flows, so stream-accept order on their side is
            // deterministic (episode stream first, motion lane second —
            // episodes are served sequentially per association).
            // BOUNDED (800ms): open_uni waits for stream quota, and a slow
            // lane must NOT hold the whole crossing hostage — the episode
            // proceeds laneless (motion rides the bidi stream) and the
            // next episode retries the lane. A 5s wait here was the
            // slow-first-entry shape on a fresh association.
            let motion_send = if motion_lane {
                match tokio::time::timeout(Duration::from_millis(800), conn.open_uni()).await {
                    Ok(Ok(mut lane)) => {
                        // In Quinn, `open_uni()` allocates the stream ID
                        // locally without transmitting a STREAM frame on the
                        // wire until data is written. Prime the lane with a
                        // Ping frame so the receiver's `accept_uni()` wakes
                        // immediately instead of timing out before the user
                        // scrolls.
                        match tokio::time::timeout(
                            Duration::from_millis(200),
                            write_frame(&mut lane, &WireMessage::Ping { nonce: 0 }),
                        )
                        .await
                        {
                            Ok(Ok(())) => {
                                tracing::debug!(stream = ?lane.id(), "episode motion lane opened");
                                Some(lane)
                            }
                            _ => {
                                tracing::info!(
                                    "motion lane prime failed; episode proceeds laneless"
                                );
                                None
                            }
                        }
                    }
                    Ok(Err(error)) => {
                        tracing::info!(%error, "motion lane open failed; episode proceeds laneless");
                        None
                    }
                    Err(_) => {
                        tracing::info!(
                            "motion lane open timed out after 800ms; episode proceeds laneless"
                        );
                        None
                    }
                }
            } else {
                None
            };
            Ok((send, recv, motion_send, capabilities))
        }
        WireMessage::Reject { reason } => bail!("peer rejected session: {reason}"),
        other => bail!("unexpected session response: {other:?}"),
    }
}

#[derive(Debug, Clone, Copy, Default)]
struct SessionCapabilities {
    clipboard_enabled: bool,
    screen_geometry: Option<ScreenGeometry>,
    smooth_scroll: bool,
    pinch_zoom: bool,
    /// Peer accepted UDP fast-path pointer motion for this link.
    udp_motion: bool,
    /// Peer accepted overshoot-model handoff wirepoints (see Hello).
    overshoot_entry: bool,
}

fn local_screen_geometry(layout: &kvm_core::Layout) -> Option<ScreenGeometry> {
    let screen_id = layout.self_screen?;
    screen_geometry_for(layout, screen_id)
}

fn screen_geometry_for(layout: &kvm_core::Layout, screen_id: ScreenId) -> Option<ScreenGeometry> {
    let screen = layout.screen(screen_id)?;
    Some(ScreenGeometry {
        screen_id: screen_id.0,
        width: screen.width,
        height: screen.height,
    })
}

/// Session-measured local geometry, published by in-session children for
/// headless daemons (see the connect_topology publish step):
/// `{"width":1536,"height":864}` in the daemon data dir.
const GEOMETRY_SIDECAR: &str = "local-geometry.json";

/// Interactive-desktop truth reported by the Windows helpers (logical
/// dims + DPI): the service runs in Session 0, where GetSystemMetrics
/// answers a 1024x768 fantasy that silently disarmed absolute motion
/// and clamped every entry warp. Primed from the helper bridge
/// (ReceiverInjector::prime_helper_dims); per-process, so session
/// children (which measure their own desktop directly) never see it.
#[cfg(target_os = "windows")]
static HELPER_DISPLAY_DIMS: std::sync::OnceLock<std::sync::Mutex<Option<(u32, u32, u32)>>> =
    std::sync::OnceLock::new();

/// Cached helper-reported logical dims + DPI, if any helper answered yet.
#[cfg(target_os = "windows")]
fn helper_display_dims() -> Option<(u32, u32, u32)> {
    HELPER_DISPLAY_DIMS
        .get_or_init(|| std::sync::Mutex::new(None))
        .lock()
        .ok()
        .and_then(|guard| *guard)
}

/// Remember the first helper answer (dims are boot-stable; later answers
/// agree). Logs once so the journal proves which truth the daemon maps in.
#[cfg(target_os = "windows")]
fn note_helper_display_dims(width: u32, height: u32, dpi: u32) {
    if let Ok(mut guard) = HELPER_DISPLAY_DIMS
        .get_or_init(|| std::sync::Mutex::new(None))
        .lock()
    {
        if guard.is_none() {
            *guard = Some((width, height, dpi));
            tracing::info!(
                width,
                height,
                dpi,
                "helper reported interactive display dims"
            );
        }
    }
}

/// Parse sidecar body into dims. Pure for tests.
fn parse_geometry_sidecar(text: &str) -> Option<(u32, u32)> {
    let value: serde_json::Value = serde_json::from_str(text).ok()?;
    let width = value.get("width")?.as_u64()?;
    let height = value.get("height")?.as_u64()?;
    if width == 0 || height == 0 || width > 16384 || height > 16384 {
        return None;
    }
    Some((width as u32, height as u32))
}

/// Parse the session display name from the sidecar body (`":0"`).
/// Validated hard: this string selects an X connection, so anything
/// that is not a plain local display id is rejected. Pure for tests.
fn parse_sidecar_display(text: &str) -> Option<String> {
    let value: serde_json::Value = serde_json::from_str(text).ok()?;
    let display = value.get("display")?.as_str()?;
    if display.len() > 32
        || !display.starts_with(':')
        || !display
            .chars()
            .all(|cell| cell.is_ascii_alphanumeric() || cell == ':' || cell == '.')
    {
        return None;
    }
    Some(display.to_owned())
}

/// Parse the session X cookie path from the sidecar body. Validated
/// hard: this path is trusted for X authentication, so only absolute
/// paths without NUL bytes pass. Existence is checked at use time, not
/// here, to keep this pure for tests.
///
/// Linux only: its one caller is `seed_session_xauthority`, which has no
/// X server to seed outside Linux. Gating the function itself (rather
/// than letting it go dead) keeps the build warning-free everywhere.
#[cfg(target_os = "linux")]
fn parse_sidecar_xauthority(text: &str) -> Option<std::path::PathBuf> {
    let value: serde_json::Value = serde_json::from_str(text).ok()?;
    let path = value.get("xauthority")?.as_str()?;
    if path.len() > 256 || !path.starts_with('/') || path.contains('\0') || path.contains("..") {
        return None;
    }
    Some(std::path::PathBuf::from(path))
}

/// Seed XAUTHORITY from the session sidecar when the process has none.
/// Headless daemons (User=thekvm, no session environment) otherwise lean
/// entirely on the UI-startup xhost grant; when that grant stops working
/// — lock greeters, X resets — every entry warp fails closed into
/// drive-unplaced. The cookie file itself survives all of that. Once the
/// environment carries a value this is a no-op, so the process-wide set
/// happens at most once per process lifetime in practice.
#[cfg(target_os = "linux")]
fn seed_session_xauthority() {
    if std::env::var("XAUTHORITY")
        .map(|value| !value.trim().is_empty())
        .unwrap_or(false)
    {
        return;
    }
    let cookie = std::fs::read_to_string(data_dir().join(GEOMETRY_SIDECAR))
        .ok()
        .and_then(|text| parse_sidecar_xauthority(&text));
    let Some(cookie) = cookie else {
        return;
    };
    if !cookie.is_file() {
        // Loud once per process: sandboxed daemons (ProtectHome, a
        // foreign data dir) cannot reach the session cookie, so entry
        // warps lean on the xhost grant and go unplaced the moment it
        // lapses — lock greeters, X resets — which reads as mid-screen
        // exits and offset clicks from a stale tracking origin.
        static WARNED: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
        if !WARNED.swap(true, std::sync::atomic::Ordering::Relaxed) {
            tracing::warn!(path = %cookie.display(), "session X cookie is not readable by this daemon; entry warps use the xhost grant and drive unplaced when it lapses (notably on lock screens)");
        }
        return;
    }
    std::env::set_var("XAUTHORITY", &cookie);
    tracing::debug!(path = %cookie.display(), "seeded session X cookie for entry warp");
}

/// Display the receiver should warp on: our own environment first, else
/// the session-published sidecar display (headless daemons have no
/// DISPLAY of their own). None means "no session display known".
fn receiver_display() -> Option<String> {
    if let Ok(display) = std::env::var("DISPLAY") {
        if !display.trim().is_empty() {
            return Some(display);
        }
    }
    std::fs::read_to_string(data_dir().join(GEOMETRY_SIDECAR))
        .ok()
        .and_then(|text| parse_sidecar_display(&text))
}

/// Pick the advertised geometry from best to worst evidence. Pure for
/// tests: session truth (a child measured it inside the live desktop)
/// beats a live platform query beats configured fallback dims.
fn pick_geometry(
    screen_id: u32,
    sidecar: Option<(u32, u32)>,
    measured: Option<(u32, u32)>,
    configured: Option<ScreenGeometry>,
) -> Option<ScreenGeometry> {
    if let Some((width, height)) = sidecar {
        return Some(ScreenGeometry {
            screen_id,
            width,
            height,
        });
    }
    if let Some((width, height)) = measured.filter(|(w, h)| *w != 0 && *h != 0) {
        return Some(ScreenGeometry {
            screen_id,
            width,
            height,
        });
    }
    configured
}

/// Dims the helper must track the remote cursor in (see proportional
/// absolute motion): the SENDER's truth. The Hello advertisement names
/// it directly; otherwise this stream's adopted peer screen (the same
/// truth one handshake later — see the receiver adoption above);
/// otherwise (0,0), which DISABLES absolute instead of mapping through
/// a fantasy. A local-space announce (the old session-0 1024x768
/// "measured") is what silently disarmed — or mis-mapped — every
/// drive, so this function can only name the peer's space. Pure for
/// tests; the source tag rides the journal line beside the announce.
/// Windows-only: the announcement path that calls it is the sender's
/// `Accepted`, which only the Windows sender builds. Kept out of other
/// targets (rather than left dead) so -D warnings stays clean everywhere.
#[cfg(target_os = "windows")]
#[cfg(test)]
fn remote_truth_for_announce(
    layout: &kvm_core::Layout,
    peer_fingerprint: &str,
    peer_geometry: &Option<ScreenGeometry>,
) -> ((u32, u32), &'static str) {
    if let Some(geometry) =
        peer_geometry.filter(|geometry| geometry.width >= 2 && geometry.height >= 2)
    {
        return ((geometry.width, geometry.height), "hello");
    }
    if let Some(screen) = layout
        .screens
        .iter()
        .find(|screen| screen.peer_fingerprint.as_deref() == Some(peer_fingerprint))
        .filter(|screen| screen.width >= 2 && screen.height >= 2)
    {
        return ((screen.width, screen.height), "layout-peer");
    }
    ((0, 0), "unknown")
}

/// Overwrite the self screen with interactive-desktop truth so the
/// receiver hop uses the same space as the entry warp.
fn apply_truthful_self_geometry(layout: &mut kvm_core::Layout) {
    let Some(truth) = truthful_local_geometry(layout) else {
        return;
    };
    if truth.width < 2 || truth.height < 2 {
        return;
    }
    let Some(screen) = layout
        .screens
        .iter_mut()
        .find(|screen| screen.id.0 == truth.screen_id)
    else {
        return;
    };
    if screen.width == truth.width && screen.height == truth.height {
        return;
    }
    tracing::info!(
        layout_width = screen.width,
        layout_height = screen.height,
        width = truth.width,
        height = truth.height,
        "receiver self geometry replaced with interactive desktop truth"
    );
    screen.width = truth.width;
    screen.height = truth.height;
}

/// Truthful local geometry for advertisements (Deskflow getShape parity).
/// The headless Mint daemon cannot query X11 itself, so without the
/// child-published sidecar it advertises fallback dims and the peer maps
/// every entry point against a screen that does not exist — entries land
/// off-edge and exits look like they fire mid-screen.
fn truthful_local_geometry(layout: &kvm_core::Layout) -> Option<ScreenGeometry> {
    let screen_id = layout
        .self_screen
        .or_else(|| layout.screens.first().map(|screen| screen.id))?;
    // Session-0 services measure a headless fantasy (1024x768): the
    // helpers' interactive-desktop answer wins wherever one exists.
    // (Per-process cache: session children measure directly and never
    // prime it, so their own truth is untouched.)
    #[cfg(target_os = "windows")]
    if let Some((width, height, _)) = helper_display_dims() {
        return Some(ScreenGeometry {
            screen_id: screen_id.0,
            width,
            height,
        });
    }
    let sidecar = std::fs::read_to_string(data_dir().join(GEOMETRY_SIDECAR))
        .ok()
        .and_then(|text| parse_geometry_sidecar(&text));
    let measured = kvm_platform::capture::screen_size()
        .ok()
        .flatten()
        .filter(|(width, height)| *width != 0 && *height != 0);
    pick_geometry(
        screen_id.0,
        sidecar,
        measured,
        local_screen_geometry(layout),
    )
}

/// Seed point for Android absolute anchoring: our truthful screen plus
/// the CURRENT visible cursor, but only when this process can credibly
/// read that cursor. Android sends no PointerHandoff, so without this
/// every phone MouseMove replays through the receiver OS's pointer
/// ballistics (Windows Enhance-precision / libinput accel) on top of
/// the phone's own calibrated map — the same flick travelled
/// differently on every desktop. Seeding remote_screen/remote_cursor
/// at the visible cursor switches process_remote_input to tracked
/// absolute placement (hop-back suppressed for Android: the phone has
/// nowhere to hop to). Processes that cannot see the real cursor
/// (Session-0 Windows service, Wayland) return None and keep today's
/// relative behaviour rather than anchoring to a fantasy point.
fn android_anchor_seed(
    layout: &kvm_core::Layout,
    recv_display: Option<&str>,
) -> Option<(ScreenGeometry, (u32, u32))> {
    let geom = truthful_local_geometry(layout)?;
    if geom.width == 0 || geom.height == 0 {
        return None;
    }
    #[cfg(target_os = "windows")]
    let pos = {
        use windows::Win32::System::RemoteDesktop::ProcessIdToSessionId;
        use windows::Win32::System::Threading::GetCurrentProcessId;
        let own_session = unsafe {
            let mut sid = 0u32;
            ProcessIdToSessionId(GetCurrentProcessId(), &mut sid)
                .ok()
                .map(|_| sid)
        };
        let console_session = crate::windows_helper::active_console_session_id().ok();
        if own_session.is_none() || own_session != console_session {
            None
        } else {
            kvm_platform::capture::current_cursor_position()
                .ok()
                .flatten()
        }
    };
    #[cfg(target_os = "linux")]
    let pos = {
        seed_session_xauthority();
        let display = receiver_display().or_else(|| recv_display.map(str::to_owned));
        kvm_platform::capture::current_cursor_position_on(display.as_deref())
            .ok()
            .flatten()
    };
    #[cfg(not(any(target_os = "windows", target_os = "linux")))]
    let pos = kvm_platform::capture::current_cursor_position_on(None)
        .ok()
        .flatten();
    let (x, y) = pos?;
    Some((
        geom.clone(),
        (
            x.min(geom.width.saturating_sub(1)),
            y.min(geom.height.saturating_sub(1)),
        ),
    ))
}

/// Seed tracked-absolute state for an Android episode at permit claim
/// (see android_anchor_seed). No-op for desktop peers (their handoffs
/// seed at PointerHandoff) and when no credible cursor read exists.
#[allow(clippy::too_many_arguments)]
fn seed_android_anchor(
    injector: &mut ReceiverInjector,
    remote_screen: &mut Option<kvm_core::ScreenId>,
    remote_cursor: &mut Option<(u32, u32)>,
    hop_edge: &mut Option<kvm_core::Edge>,
    hop_accum: &mut i64,
    hop_floor: &mut i64,
    layout: &kvm_core::Layout,
    peer_is_android: bool,
    recv_display: Option<&str>,
) {
    if !peer_is_android || remote_screen.is_some() {
        return;
    }
    let Some((geom, (sx, sy))) = android_anchor_seed(layout, recv_display) else {
        return;
    };
    *remote_screen = Some(kvm_core::ScreenId(geom.screen_id));
    *remote_cursor = Some((sx, sy));
    *hop_edge = None;
    *hop_accum = 0;
    *hop_floor = 0;
    #[cfg(target_os = "windows")]
    injector.set_target_size(geom.width, geom.height);
    #[cfg(target_os = "linux")]
    kvm_platform::capture::note_screen_size(geom.width, geom.height);
    // Seed the injector's absolute accumulator at the visible cursor
    // (a visual no-op: it is already there) so helper-side absolute
    // integration starts from truth, not (0,0).
    let placed = injector.place_motion(sx, sy, geom.width, geom.height);
    tracing::info!(
        width = geom.width,
        height = geom.height,
        seed_x = sx,
        seed_y = sy,
        placed,
        "android absolute anchor seeded at visible cursor"
    );
}

/// Publish session-measured geometry for the headless daemon to
/// advertise (see truthful_local_geometry). Best effort: an unwritable
/// daemon dir just keeps fallback advertisements, today's behavior.
fn publish_local_geometry(router: &EdgeRouter) {
    let Ok(daemon_dir) = std::env::var("THEKVM_DAEMON_DIR") else {
        return;
    };
    let Some(geometry) = local_screen_geometry(router.layout()) else {
        return;
    };
    // The session display travels with the dims: the headless daemon
    // needs it to place the entry warp on the right X server.
    let display = std::env::var("DISPLAY").ok().filter(|name| {
        let name = name.trim();
        !name.is_empty() && name.len() <= 32
    });
    // The session X cookie travels too: the daemon authenticates with the
    // one-shot xhost grant otherwise, and anything that invalidates that
    // grant (lock greeters, X resets) silently unplaces every later entry
    // warp — driving continues from the stale cursor, i.e. entries land
    // at the stored position. Cookie auth survives all of that.
    let xauthority = std::env::var("XAUTHORITY")
        .ok()
        .filter(|path| !path.trim().is_empty() && path.len() <= 256);
    // Multi-monitor recognition (phase 1): publish every detected
    // physical display (key, signed origin, logical size, scale) next
    // to the primary dims so the headless daemon can log/adopt the
    // real topology. Detection only — routing is unchanged this phase.
    let displays = kvm_platform::display::enumerate_displays();
    let displays_json: Vec<serde_json::Value> = displays
        .iter()
        .map(|d| {
            serde_json::json!({
                "key": d.key,
                "origin_x": d.origin_x,
                "origin_y": d.origin_y,
                "width": d.width,
                "height": d.height,
                "primary": d.primary,
                "scale": d.scale,
            })
        })
        .collect();
    if !displays.is_empty() {
        tracing::info!(
            count = displays.len(),
            monitors = %displays
                .iter()
                .map(|d| format!("{}@{}x{}+{}+{}", d.key, d.width, d.height, d.origin_x, d.origin_y))
                .collect::<Vec<_>>()
                .join(", "),
            "displays enumerated (session)"
        );
    }
    let body = serde_json::json!({ "width": geometry.width, "height": geometry.height, "display": display, "xauthority": xauthority, "displays": displays_json }).to_string();
    if let Err(error) = std::fs::write(
        std::path::Path::new(&daemon_dir).join(GEOMETRY_SIDECAR),
        body,
    ) {
        tracing::debug!(%error, "local geometry sidecar unavailable");
    }
}

/// Last truthful PEER geometry heard from each verified link, keyed by the
/// peer fingerprint. Every Hello/Accepted carries the peer's measured dims
/// (see truthful_local_geometry), but a fresh controller child builds its
/// router from config.json, where the peer screen can still hold fallback
/// dims from pairing day. Persisting the last advertisement lets the next
/// child start truthful before any session exists to re-teach it — the
/// first crossing otherwise pays entry insets, edge thresholds, and return
/// heights computed against a screen that does not exist.
const PEER_GEOMETRY_CACHE: &str = "peer-geometry.json";

fn remember_peer_geometry(dir: &std::path::Path, fingerprint: &str, geometry: ScreenGeometry) {
    if !(2..=16384).contains(&geometry.width) || !(2..=16384).contains(&geometry.height) {
        return;
    }
    let body = serde_json::json!({
        "fingerprint": fingerprint.to_ascii_lowercase(),
        "width": geometry.width,
        "height": geometry.height,
    })
    .to_string();
    if let Err(error) = std::fs::write(dir.join(PEER_GEOMETRY_CACHE), body) {
        tracing::debug!(%error, "peer geometry cache unavailable");
    }
}

/// Cached dims for this fingerprint, if any. A cache written for another
/// peer never applies: dims teach a screen, not a machine class.
fn cached_peer_geometry(dir: &std::path::Path, fingerprint: &str) -> Option<(u32, u32)> {
    let text = std::fs::read_to_string(dir.join(PEER_GEOMETRY_CACHE)).ok()?;
    let value: serde_json::Value = serde_json::from_str(&text).ok()?;
    if !value
        .get("fingerprint")?
        .as_str()?
        .eq_ignore_ascii_case(fingerprint)
    {
        return None;
    }
    let width = value.get("width")?.as_u64()? as u32;
    let height = value.get("height")?.as_u64()? as u32;
    ((2..=16384).contains(&width) && (2..=16384).contains(&height)).then_some((width, height))
}

/// Map a pointer position between inclusive logical screen coordinate spaces.
/// The edge coordinates are preserved (`0` maps to `0`, the last source pixel
/// maps to the last target pixel), which avoids a one-pixel drift accumulating
/// across repeated topology handoffs. Only the DIMENSIONS participate: the
/// geometry's screen id is a per-machine local number (one side's "screen 1"
/// says nothing about the other's), so comparing ids across the wire only
/// ever forced the unscaled fallback — entry at the raw local pixel instead
/// of the proportional edge point.
fn remap_position(
    x: u32,
    y: u32,
    source: Option<ScreenGeometry>,
    target: ScreenGeometry,
) -> (u32, u32) {
    let Some(source) = source.filter(|geometry| geometry.width > 0 && geometry.height > 0) else {
        return (
            x.min(target.width.saturating_sub(1)),
            y.min(target.height.saturating_sub(1)),
        );
    };
    (
        scale_coordinate(x, source.width, target.width),
        scale_coordinate(y, source.height, target.height),
    )
}

fn scale_coordinate(value: u32, source_span: u32, target_span: u32) -> u32 {
    if source_span <= 1 || target_span <= 1 {
        return 0;
    }
    (u64::from(value.min(source_span - 1)) * u64::from(target_span - 1)
        / u64::from(source_span - 1)) as u32
}

/// How close to an edge a receiver entry may sit and still be
/// snapped onto the edge itself. Senders land entries
/// `ENTRY_INSET_PX` (96) inside the edge; remapping wire→truthful dims
/// can stretch that a little on mismatched screens, hence the margin.
const ENTRY_SNAP_MARGIN_PX: u32 = 160;

/// Snap a receiver entry point onto its screen edge (strict edge entry
/// on every OS: the cursor enters AT the edge pixel, not at the
/// sender's 96px inset landing). Only the crossing axis snaps — the
/// axis sitting at the sender's inset distance from its edge — and
/// the along-edge coordinate stays exactly as mapped, so a
/// proportional entry near a corner keeps its along-edge position.
/// Points further than the margin from every edge pass through
/// unchanged. Pure for tests.
fn snap_entry_to_edge(x: u32, y: u32, width: u32, height: u32) -> (u32, u32) {
    if width < 2 || height < 2 {
        return (x, y);
    }
    let last_x = width - 1;
    let last_y = height - 1;
    let dist_left = x.min(last_x);
    let dist_right = last_x.saturating_sub(x);
    let dist_top = y.min(last_y);
    let dist_bottom = last_y.saturating_sub(y);
    // The crossing axis sits at the sender's inset distance
    // (`ENTRY_INSET_PX`, 96) from its edge; the along-edge coordinate
    // is proportional and arbitrary, so near a corner it can be
    // NEARER its edge than the crossing axis is. Picking the nearest
    // edge would snap the wrong axis there, so candidates are scored
    // by closeness to the inset distance instead, horizontal axes
    // first on ties (strict-better replacement keeps the first).
    let mut best: Option<(u32, u8)> = None;
    for (distance, axis) in [
        (dist_left, 0u8),
        (dist_right, 1u8),
        (dist_top, 2u8),
        (dist_bottom, 3u8),
    ] {
        if distance > ENTRY_SNAP_MARGIN_PX {
            continue;
        }
        let score = distance.abs_diff(kvm_core::layout::ENTRY_INSET_PX);
        if best.is_none_or(|(best_score, _)| score < best_score) {
            best = Some((score, axis));
        }
    }
    match best {
        Some((_, 0)) => (0, y),
        Some((_, 1)) => (last_x, y),
        Some((_, 2)) => (x, 0),
        Some((_, 3)) => (x, last_y),
        _ => (x, y),
    }
}

/// The border point a receiver exit rests the visible cursor
/// on: the clamped tracked point with the crossing axis pinned to the
/// exit edge. The along-edge coordinate is the tracked one, unchanged.
/// Pure for tests.
fn exit_border_point(
    edge: kvm_core::Edge,
    clamped: (u32, u32),
    width: u32,
    height: u32,
) -> (u32, u32) {
    if width < 2 || height < 2 {
        return clamped;
    }
    match edge {
        kvm_core::Edge::Left => (0, clamped.1),
        kvm_core::Edge::Right => (width - 1, clamped.1),
        kvm_core::Edge::Top => (clamped.0, 0),
        kvm_core::Edge::Bottom => (clamped.0, height - 1),
    }
}

async fn send_input(
    _connection: &quinn::Connection,
    send: &mut quinn::SendStream,
    sequence: u64,
    event: InputEvent,
) -> Result<bool> {
    // All input rides the ordered episode stream. QUIC datagrams proved
    // lossy in exactly one direction on real links (live-traced: streams
    // land, datagrams vanish with zero errors on either side), and a
    // motion update that never arrives freezes the driven cursor while
    // the driver still believes it drives. On LAN the stream costs ~0ms;
    // under loss the sequence filter still drops stale motion, so a
    // stalled packet delays the cursor by one RTT instead of teleporting
    // it. The receiver still accepts datagrams from older peers (shared
    // dedup sets cover both arms).
    //
    // BOUNDED (500ms): a peer that stops reading (wedged app, dead helper,
    // dropped network) would otherwise park this write — and the whole
    // drive task — until the next watchdog. That is the freeze class:
    // local suppression stays engaged while the stalled task cannot
    // stamp liveness. A timed-out write DROPS the event and counts a
    // strike instead of ending the episode (a dead peer then costs one
    // click, never every future click — the clicks-dead-while-motion-
    // glides shape); only the stall breaker (sustained silence, count
    // AND seconds) or a hard write error ends it. Motion never comes
    // here (see send_motion_best_effort): it drops, never waits. 500ms
    // (down from 800): key/button presses stay reliable on healthy LAN
    // (<5ms), but a half-dead peer releases local input faster instead
    // of reading as a "clicks dead" freeze while UDP motion keeps
    // gliding. Wheel never comes here either:
    // scroll deltas are superseded like motion, so they ride the motion
    // lane (or best-effort on the stream) instead of head-of-line
    // blocking clicks behind a reliable write. RELEASES never come here
    // either (see send_release): a dropped release is a stuck key.
    // Frame-atomic bounded writes (see write_frame_bounded): retrying
    // after Ok(false) is safe because zero bytes were accepted, so a
    // press is never abandoned mid-frame and never desyncs the stream.
    // A partial frame past the overall deadline returns Err, which the
    // drive loop treats as episode end (StateSync reconciles on the
    // next episode) — never silent stream corruption, never a dropped
    // click on <1.5s stalls.
    let packet = WireMessage::Input(InputPacket { sequence, event });
    for _attempt in 0..3 {
        match write_frame_bounded(&mut *send, &packet, Duration::from_millis(500)).await? {
            true => return Ok(true),
            false => continue,
        }
    }
    Ok(false)
}

/// Reliable send for hold-ending events (key/button releases, pinch-end
/// Ctrl releases): the anti-runaway path. A press that never arrives
/// costs one missing tap; a RELEASE that never arrives strands the hold
/// on the receiver, where OS auto-repeat turns one tap into an endless
/// stream. Generous bound (2s — releases are rare, one per tap, so
/// waiting cannot flood), and the caller reconciles with a full state
/// sync on stall (see the Forward arm): the hold terminates remotely
/// even when this write dies. Never silently dropped.
async fn send_release(
    send: &mut quinn::SendStream,
    sequence: u64,
    event: InputEvent,
) -> Result<bool> {
    // Frame-atomic bounded writes: retry while nothing was accepted
    // (safe), propagate the partial-frame error as episode end.
    let packet = WireMessage::Input(InputPacket { sequence, event });
    for _attempt in 0..2 {
        match write_frame_bounded(&mut *send, &packet, Duration::from_millis(1000)).await? {
            true => return Ok(true),
            false => continue,
        }
    }
    Ok(false)
}

/// Best-effort send for loss-tolerant pointer and scroll deltas (both
/// OSes, all drive paths): 120ms bound, then the delta is DROPPED —
/// never awaited, never fatal. The next delta supersedes a dropped one
/// (and UDP carries motion anyway when armed), while awaiting a dead
/// stream is what wedges the drive task with suppression held and
/// freezes the local desktop for seconds. Returns true when the delta
/// left on the stream. Callers count drops toward the stall breaker
/// (consecutive drops end the episode); a write ERROR still ends it
/// at once — only the timeout is survivable.
async fn send_motion_best_effort(
    send: &mut quinn::SendStream,
    sequence: u64,
    event: InputEvent,
) -> Result<bool> {
    // Frame-atomic bounded write: Ok(false) means nothing was written
    // (safe drop); a partial frame errors so the episode ends and the
    // stream is reopened — the old timeout-cancel could append the
    // next frame after a partial one and desync the receiver.
    let packet = WireMessage::Input(InputPacket { sequence, event });
    write_frame_bounded(&mut *send, &packet, Duration::from_millis(120))
        .await
        .map_err(Into::into)
}

/// Wheel transport rule: scroll deltas may ride the motion lane only when
/// one is open AND no key is held AND no pinch gesture is mid-expansion.
/// Ctrl+wheel zoom (and Shift+wheel) needs key/wheel arrival order, which
/// only a single stream guarantees; the legacy pinch expansion's
/// synthetic Ctrl travels the episode stream, so its wheels must too.
/// Key-free, gesture-free scroll has no order partner (motion adjacency
/// is approximate across transports already), so the lane's own loss
/// domain serves it. Pure for tests.
fn wheel_use_lane(lane_open: bool, keys_held: bool, pinch_held: bool) -> bool {
    lane_open && !keys_held && !pinch_held
}

async fn send_state_sync(send: &mut quinn::SendStream, state: InputState) -> Result<()> {
    // Bounded like every other drive-loop write (see send_input): an
    // unbounded sync pends forever on a half-dead association. Nothing
    // written (Ok(false)) and a partial frame (Err) both fail the sync
    // without desyncing the stream silently.
    match write_frame_bounded(send, &WireMessage::StateSync(state), Duration::from_secs(2)).await? {
        true => Ok(()),
        false => Err(anyhow::anyhow!("state sync stalled")),
    }
}

async fn reject(send: &mut quinn::SendStream, reason: &str) -> std::io::Result<()> {
    write_frame(
        send,
        &WireMessage::Reject {
            reason: reason.to_string(),
        },
    )
    .await?;
    // Finish the stream and give the peer a moment to read the reason.
    // Returning immediately drops the connection handle, which QUIC turns
    // into a bare "closed by peer" — the reason dies in flight and the
    // dialing side can never tell "not paired" from a network failure.
    let _ = send.finish();
    let _ = tokio::time::timeout(std::time::Duration::from_millis(500), send.stopped()).await;
    Ok(())
}

fn confirm_pairing() -> Result<bool> {
    if std::env::var("THEKVM_AUTO_CONFIRM").ok().as_deref() == Some("1") {
        return Ok(true);
    }
    print!("Type 'yes' to trust this peer: ");
    std::io::stdout().flush()?;
    let mut answer = String::new();
    std::io::stdin().read_line(&mut answer)?;
    Ok(answer.trim().eq_ignore_ascii_case("yes"))
}

fn local_node_name(config: &Config) -> String {
    config.device_name.clone()
}

/// Best-effort OS host name without new dependencies: environment first,
/// then the platform's canonical source. Returns None when nothing usable
/// is found, so callers keep their existing name.
fn os_host_name() -> Option<String> {
    let from_env = std::env::var("COMPUTERNAME")
        .or_else(|_| std::env::var("HOSTNAME"))
        .ok()
        .map(|name| name.trim().to_owned())
        .filter(|name| !name.is_empty());
    if from_env.is_some() {
        return from_env;
    }
    #[cfg(unix)]
    {
        if let Ok(raw) = std::fs::read_to_string("/etc/hostname") {
            let name = raw.trim().trim_matches('.').to_owned();
            if !name.is_empty() && name.len() <= 64 && !name.chars().any(char::is_control) {
                return Some(name);
            }
        }
    }
    #[cfg(target_os = "windows")]
    {
        // Last resort on Windows when COMPUTERNAME is absent (services
        // normally have it; this is only belt-and-braces).
        if let Ok(output) = std::process::Command::new("hostname").output() {
            let name = String::from_utf8_lossy(&output.stdout).trim().to_owned();
            if !name.is_empty() && !name.chars().any(char::is_control) {
                return Some(name);
            }
        }
    }
    None
}

fn peer_fingerprint(conn: &quinn::Connection) -> Result<String> {
    use sha2::{Digest, Sha256};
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

fn normalize_addr(address: &str) -> Result<SocketAddr> {
    let with_port = if address.parse::<SocketAddr>().is_ok() || address.contains(':') {
        address.to_string()
    } else {
        format!("{address}:{DEFAULT_PORT}")
    };
    if let Ok(addr) = with_port.parse() {
        return Ok(addr);
    }
    use std::net::ToSocketAddrs;
    with_port
        .to_socket_addrs()
        .context("resolving address")?
        .next()
        .context("address resolved to nothing")
}

fn saved_peer_fingerprint(peers: &PeerBook, address: SocketAddr) -> Option<&str> {
    peers.peers.iter().find_map(|peer| {
        let saved_address = peer.address.as_deref()?;
        (normalize_addr(saved_address).ok()? == address).then_some(peer.fingerprint_hex.as_str())
    })
}

fn validate_input_capability(config: &Config, lock_screen_requested: bool) -> Result<bool> {
    // Returns the EFFECTIVE lock-screen grant (requested AND allowed).
    // MWB-like both-ways rule: an ordinary desktop session never needs the
    // lock-screen opt-in on any OS — requiring it on Linux made every
    // fresh Mint install reject Windows-initiated links while Mint-initiated
    // ones worked, forcing a manual Connect on both computers for a link
    // that still crossed only one way. A privileged (lock-screen) request
    // without the local opt-in downgrades to an ordinary session on
    // Windows (the Default-desktop helper isolates it) and is rejected
    // elsewhere, so a one-sided checkbox can never silently kill reverse
    // control of ordinary desktop sessions.
    if lock_screen_requested && !config.allow_lock_screen_control {
        // Symmetric on every OS. A sender whose checkbox is on must never
        // kill an otherwise valid desktop session on the receiver: that
        // produced the exact "Mint can cross into Windows, Windows cannot
        // cross into Mint" asymmetry. Downgrade to an ordinary session
        // everywhere instead.
        return Ok(false);
    }
    Ok(lock_screen_requested && config.allow_lock_screen_control)
}

fn mode_allows_incoming(mode: Mode) -> bool {
    matches!(mode, Mode::Bidirectional | Mode::ClientOnly)
}

fn mode_allows_outgoing(mode: Mode) -> bool {
    matches!(mode, Mode::Bidirectional | Mode::ServerClient)
}

#[cfg(target_os = "windows")]
pub fn run_windows_service() -> Result<()> {
    use windows::core::PWSTR;
    use windows::Win32::System::Services::{StartServiceCtrlDispatcherW, SERVICE_TABLE_ENTRYW};

    let mut name = "TheKVM\0".encode_utf16().collect::<Vec<_>>();
    let table = [
        SERVICE_TABLE_ENTRYW {
            lpServiceName: PWSTR(name.as_mut_ptr()),
            lpServiceProc: Some(windows_service_main),
        },
        SERVICE_TABLE_ENTRYW::default(),
    ];
    unsafe { StartServiceCtrlDispatcherW(table.as_ptr()) }
        .map_err(|error| anyhow::anyhow!("StartServiceCtrlDispatcherW failed: {error}"))
}

#[cfg(target_os = "windows")]
static SERVICE_STATUS_HANDLE_VALUE: std::sync::atomic::AtomicIsize =
    std::sync::atomic::AtomicIsize::new(0);

#[cfg(target_os = "windows")]
unsafe extern "system" fn windows_service_handler(
    control: u32,
    _event_type: u32,
    _event_data: *mut std::ffi::c_void,
    _context: *mut std::ffi::c_void,
) -> u32 {
    use windows::Win32::System::Services::{
        SetServiceStatus, SERVICE_ACCEPT_STOP, SERVICE_CONTROL_STOP, SERVICE_STATUS,
        SERVICE_STATUS_HANDLE, SERVICE_STOP_PENDING, SERVICE_WIN32_OWN_PROCESS,
    };

    if control == SERVICE_CONTROL_STOP {
        let handle = SERVICE_STATUS_HANDLE(
            SERVICE_STATUS_HANDLE_VALUE.load(std::sync::atomic::Ordering::SeqCst) as *mut _,
        );
        if !handle.is_invalid() {
            let status = SERVICE_STATUS {
                dwServiceType: SERVICE_WIN32_OWN_PROCESS,
                dwCurrentState: SERVICE_STOP_PENDING,
                dwControlsAccepted: SERVICE_ACCEPT_STOP,
                dwWin32ExitCode: 0,
                dwServiceSpecificExitCode: 0,
                dwCheckPoint: 1,
                dwWaitHint: 5000,
            };
            let _ = SetServiceStatus(handle, &status);
        }
        shutdown_notifier().notify_waiters();
        // SCM stop is cooperative: if a blocking worker wedges, the
        // service would sit in STOP_PENDING forever and every deploy or
        // reboot would hang. Give teardown a bounded window, then exit.
        std::thread::spawn(|| {
            std::thread::sleep(std::time::Duration::from_secs(12));
            std::process::exit(0);
        });
    }
    0
}

#[cfg(target_os = "windows")]
unsafe extern "system" fn windows_service_main(
    _argument_count: u32,
    _arguments: *mut windows::core::PWSTR,
) {
    use windows::core::w;
    use windows::Win32::System::Services::{
        RegisterServiceCtrlHandlerExW, SetServiceStatus, SERVICE_ACCEPT_STOP, SERVICE_RUNNING,
        SERVICE_START_PENDING, SERVICE_STATUS, SERVICE_STOPPED, SERVICE_WIN32_OWN_PROCESS,
    };

    let Ok(handle) =
        RegisterServiceCtrlHandlerExW(w!("TheKVM"), Some(windows_service_handler), None)
    else {
        return;
    };
    SERVICE_STATUS_HANDLE_VALUE.store(handle.0 as isize, std::sync::atomic::Ordering::SeqCst);

    let mut status = SERVICE_STATUS {
        dwServiceType: SERVICE_WIN32_OWN_PROCESS,
        dwCurrentState: SERVICE_START_PENDING,
        dwControlsAccepted: 0,
        dwWin32ExitCode: 0,
        dwServiceSpecificExitCode: 0,
        dwCheckPoint: 1,
        dwWaitHint: 5000,
    };
    let _ = SetServiceStatus(handle, &status);

    status.dwCurrentState = SERVICE_RUNNING;
    status.dwControlsAccepted = SERVICE_ACCEPT_STOP;
    status.dwCheckPoint = 0;
    status.dwWaitHint = 0;
    let _ = SetServiceStatus(handle, &status);

    let runtime = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build();
    let result = runtime.and_then(|runtime| {
        let outcome = runtime
            .block_on(run())
            .map_err(|error| std::io::Error::other(error.to_string()));
        // Never let a wedged blocking worker (input-helper teardown,
        // capture join) keep SCM in STOP_PENDING after run() returned.
        runtime.shutdown_timeout(std::time::Duration::from_secs(2));
        outcome
    });

    status.dwCurrentState = SERVICE_STOPPED;
    status.dwControlsAccepted = 0;
    status.dwWin32ExitCode = u32::from(result.is_err());
    let _ = SetServiceStatus(handle, &status);
}

#[cfg(test)]
mod tests {
    #[test]
    fn edge_gate_requires_the_very_edge() {
        use super::{edge_truth_gap, truth_gap_allows};
        use kvm_core::Edge;
        let (w, h) = (1536u32, 960u32);
        // 0 = visible pointer on the last pixel; 1 = one pixel short.
        assert_eq!(edge_truth_gap(Edge::Left, w, h, 0, 480), 0);
        assert_eq!(edge_truth_gap(Edge::Left, w, h, 1, 480), 1);
        assert_eq!(edge_truth_gap(Edge::Right, w, h, w - 1, 480), 0);
        assert_eq!(edge_truth_gap(Edge::Right, w, h, w - 2, 480), 1);
        assert_eq!(edge_truth_gap(Edge::Top, w, h, 400, 0), 0);
        assert_eq!(edge_truth_gap(Edge::Top, w, h, 400, 1), 1);
        assert_eq!(edge_truth_gap(Edge::Bottom, w, h, 400, h - 1), 0);
        assert_eq!(edge_truth_gap(Edge::Bottom, w, h, 400, h - 2), 1);
        // Sustained push: the last pixel plus the 2px DPI-rounding
        // allowance commits; anything visibly short is refused.
        assert!(truth_gap_allows(0, false));
        assert!(truth_gap_allows(2, false));
        assert!(!truth_gap_allows(3, false));
        assert!(!truth_gap_allows(144, false));
        // Fling: 3px settle allowance, still refusing a visibly short
        // pointer (the live 144px phantom is far outside it).
        assert!(truth_gap_allows(3, true));
        assert!(!truth_gap_allows(4, true));
        assert!(!truth_gap_allows(144, true));
    }

    #[test]
    fn files_assembly_stages_then_applies_once() {
        use base64::Engine as _;
        let dir = std::env::temp_dir().join(format!(
            "thekvm-files-assembly-{}",
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let mut assembly = super::FilesAssembly::new();
        // Open one list of two files, aggregate 8 bytes.
        assert!(matches!(
            assembly.feed_start(7, 8, 2, 16),
            super::FilesFeed::Pending
        ));
        // File A: "hi" (one chunk).
        assert!(matches!(
            assembly.feed_file_start(7, "hi.txt", 2, 1, 16),
            super::FilesFeed::Pending
        ));
        let b64 = base64::engine::general_purpose::STANDARD.encode(b"hi");
        assert!(matches!(
            assembly.feed_file_chunk(7, 0, &b64),
            super::FilesFeed::Pending
        ));
        let path_a = match assembly.feed_file_end(7, &dir) {
            super::FilesFeed::FileReady(path) => path,
            _ => panic!("file A should stage"),
        };
        assert_eq!(std::fs::read(&path_a).unwrap(), b"hi");
        // File B: "ok!" (one chunk).
        assert!(matches!(
            assembly.feed_file_start(7, "ok.txt", 3, 1, 16),
            super::FilesFeed::Pending
        ));
        let b64 = base64::engine::general_purpose::STANDARD.encode(b"ok!");
        assert!(matches!(
            assembly.feed_file_chunk(7, 0, &b64),
            super::FilesFeed::Pending
        ));
        let _ = assembly.feed_file_end(7, &dir);
        // Count-exact end applies once with two staged paths.
        match assembly.feed_files_end(7, 2) {
            super::FilesFeed::Ready(staged) => assert_eq!(staged.len(), 2),
            _ => panic!("list should complete"),
        }
        // A stale duplicate end is now dropped (idempotency CB-07).
        assert!(matches!(
            assembly.feed_files_end(7, 2),
            super::FilesFeed::Dropped
        ));
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn files_assembly_refuses_over_cap_and_lies() {
        let mut assembly = super::FilesAssembly::new();
        // Aggregate over the link cap refuses at the header (CB-08).
        assert!(matches!(
            assembly.feed_start(9, 100, 1, 16),
            super::FilesFeed::Dropped
        ));
        // Malformed header refuses.
        assert!(matches!(
            assembly.feed_start(9, 4, 0, 16),
            super::FilesFeed::Dropped
        ));
    }

    #[test]
    fn files_assembly_transfers_zero_byte_file() {
        let dir = std::env::temp_dir().join(format!(
            "thekvm-zero-file-{}",
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let mut assembly = super::FilesAssembly::new();
        assert!(matches!(
            assembly.feed_start(3, 0, 1, 16),
            super::FilesFeed::Pending
        ));
        // A zero-byte file still carries one (empty) base64 chunk; it must
        // not poison the whole list.
        assert!(matches!(
            assembly.feed_file_start(3, "empty.txt", 0, 1, 16),
            super::FilesFeed::Pending
        ));
        assert!(matches!(
            assembly.feed_file_chunk(3, 0, ""),
            super::FilesFeed::Pending
        ));
        let path = match assembly.feed_file_end(3, &dir) {
            super::FilesFeed::FileReady(path) => path,
            _ => panic!("empty file should stage"),
        };
        assert_eq!(std::fs::read(&path).unwrap().len(), 0);
        match assembly.feed_files_end(3, 1) {
            super::FilesFeed::Ready(staged) => assert_eq!(staged.len(), 1),
            _ => panic!("zero-byte list should complete"),
        }
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn staged_file_keeps_real_basename() {
        let dir = std::env::temp_dir().join(format!(
            "thekvm-stage-name-{}",
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let mut assembly = super::FilesAssembly::new();
        assert!(matches!(
            assembly.feed_start(4, 4, 1, 16),
            super::FilesFeed::Pending
        ));
        assert!(matches!(
            assembly.feed_file_start(4, "report.pdf", 4, 1, 16),
            super::FilesFeed::Pending
        ));
        use base64::Engine as _;
        let b64 = base64::engine::general_purpose::STANDARD.encode(b"data");
        assert!(matches!(
            assembly.feed_file_chunk(4, 0, &b64),
            super::FilesFeed::Pending
        ));
        let path = match assembly.feed_file_end(4, &dir) {
            super::FilesFeed::FileReady(path) => path,
            _ => panic!("file should stage"),
        };
        // The staged filename is the user's real name: no numeric prefix.
        assert_eq!(path.file_name().unwrap().to_str().unwrap(), "report.pdf");
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn clipboard_frame_ordering_is_per_sender_sequence() {
        super::reset_clipboard_watermark_for_tests();
        // CB-07: the receiver applies only strictly newer events from
        // the per-sender sequence; replays (dedup, never applied
        // twice), stale/gap reordered arrivals, and disabled streams
        // are all dropped.
        assert!(super::clipboard_frame_current(true, 5, 4));
        assert!(!super::clipboard_frame_current(true, 4, 4)); // exact replay
        assert!(!super::clipboard_frame_current(true, 3, 4)); // stale arrival
        assert!(!super::clipboard_frame_current(false, 99, 0)); // disabled
        assert!(!super::clipboard_frame_current(true, 0, 0)); // pre-activation
    }

    #[test]
    fn clipboard_watermark_is_global_across_senders() {
        super::reset_clipboard_watermark_for_tests();
        // CB-07: once a paste from one sender advances the process-wide
        // watermark, an older paste arriving on another stream drops.
        assert!(super::clipboard_revision_advance(1_000_000));
        assert!(!super::clipboard_frame_current(true, 999_999, 0));
        assert!(super::clipboard_frame_current(true, 1_000_001, 0));
        assert!(super::clipboard_revision_advance(1_000_001));
        assert!(!super::clipboard_frame_current(true, 1_000_001, 0));
        super::reset_clipboard_watermark_for_tests();
    }

    #[test]
    fn clipboard_versions_are_globally_comparable() {
        // CB-07: the timestamp dominates, the sender tag breaks
        // same-millisecond ties, and the sequence orders events from
        // one sender. Legacy small counters remain below every HLC.
        let now_ms = 1_769_000_000_000_u64;
        let first = super::clipboard_version_candidate(now_ms, 0x123, 1);
        let same_ms_other_sender = super::clipboard_version_candidate(now_ms, 0x124, 0);
        let later = super::clipboard_version_candidate(now_ms + 1, 0x001, 0);
        assert!(first > 1_000_000);
        assert!(same_ms_other_sender > first);
        assert!(later > same_ms_other_sender);
        assert!(super::clipboard_version_candidate(now_ms, 0x124, 0) > 255);
    }

    use super::*;

    #[test]
    fn stuck_edge_report_names_silent_gates_without_panicking() {
        // Seeded at the facing edge: the first outward run clamps in the
        // fresh-entry gate, and reporting it (twice — the second is rate
        // limited) never panics and leaves the router usable.
        let layout = kvm_core::Layout {
            screens: vec![
                kvm_core::Screen {
                    id: kvm_core::ScreenId(1),
                    name: "main".into(),
                    x: 0,
                    y: 0,
                    width: 1920,
                    height: 1080,
                    peer_fingerprint: None,
                },
                kvm_core::Screen {
                    id: kvm_core::ScreenId(2),
                    name: "right".into(),
                    x: 1,
                    y: 0,
                    width: 1920,
                    height: 1080,
                    peer_fingerprint: Some("peer".into()),
                },
            ],
            self_screen: Some(kvm_core::ScreenId(1)),
            horizontal_edges: true,
            vertical_edges: true,
            wrap_edges: true,
        };
        let mut router = EdgeRouter::new(layout).unwrap();
        router.set_local_cursor_position(1919, 540).unwrap();
        let routed = router.route(InputEvent::MouseMove { dx: 40, dy: 0 });
        assert!(matches!(routed, RoutedEvent::Local(_)));
        let stamp = router.last_clamp().expect("gate clamp is reported");
        assert_eq!(stamp.reason, ClampReason::StartupGate);
        report_stuck_edge(&router);
        report_stuck_edge(&router);
    }

    #[test]
    fn input_capability_policy_matches_platform() {
        let locked_off = kvm_core::Config {
            allow_lock_screen_control: false,
            ..kvm_core::Config::default()
        };
        let locked_on = kvm_core::Config {
            allow_lock_screen_control: true,
            ..kvm_core::Config::default()
        };
        // Ordinary desktop sessions never need the lock-screen opt-in on
        // any OS: gating them stranded fresh Linux installs one-way (their
        // dials out worked, incoming links were rejected) and forced a
        // manual Connect on both computers.
        assert!(!validate_input_capability(&locked_off, false).unwrap());
        assert!(!validate_input_capability(&locked_on, false).unwrap());
        assert!(validate_input_capability(&locked_on, true).unwrap());
        // A privileged request without the local opt-in downgrades to an
        // ordinary session on EVERY OS: the sender must never kill an
        // otherwise valid desktop session because one checkbox differs.
        assert!(!validate_input_capability(&locked_off, true).unwrap());
    }

    #[test]
    fn prelogin_child_bridges_login_until_the_desktop_app_appears() {
        use super::prelogin_child_action;
        use super::PreloginChildAction::{Bridge, Handoff, Run, Stop};
        // Unattended greeter/lock screen: the service controller runs.
        assert_eq!(prelogin_child_action(true, true, false, false, false), Run);
        // A user logged in but the app has not registered presence yet:
        // keep the live link up instead of tearing it down on the login
        // edge (the restart trap).
        assert_eq!(
            prelogin_child_action(true, false, false, true, false),
            Bridge
        );
        // The app is here: hand the epoch over, then stop the child.
        assert_eq!(
            prelogin_child_action(true, false, true, true, false),
            Handoff
        );
        // Locked with the app present: the app owns the link, hand off.
        assert_eq!(
            prelogin_child_action(true, false, true, true, true),
            Handoff
        );
        // Disabled config (or no target) always stops the child, even if
        // the station looks unattended.
        assert_eq!(
            prelogin_child_action(false, true, false, false, false),
            Stop
        );
        assert_eq!(
            prelogin_child_action(false, false, false, true, false),
            Stop
        );
        // No interactive session, no app, not locked (between greeter
        // sessions): nothing to bridge, so stop.
        assert_eq!(
            prelogin_child_action(true, false, false, false, false),
            Stop
        );
    }

    #[test]
    fn prelogin_inbound_requires_both_flags_pinned_and_unattended() {
        let off = kvm_core::Config {
            allow_prelogin_auto_connect: false,
            allow_lock_screen_control: true,
            ..kvm_core::Config::default()
        };
        let on = kvm_core::Config {
            allow_prelogin_auto_connect: true,
            allow_lock_screen_control: true,
            ..kvm_core::Config::default()
        };
        let lock_off = kvm_core::Config {
            allow_prelogin_auto_connect: true,
            allow_lock_screen_control: false,
            ..kvm_core::Config::default()
        };
        // Opted-in station at the greeter: a pinned peer is admitted, so
        // the peer need not wait for the local login password.
        assert!(prelogin_inbound_allowed(&on, true, true));
        // Any one condition missing refuses.
        assert!(!prelogin_inbound_allowed(&off, true, true));
        assert!(!prelogin_inbound_allowed(&lock_off, true, true));
        assert!(!prelogin_inbound_allowed(&on, false, true));
        assert!(!prelogin_inbound_allowed(&on, true, false));
    }

    #[tokio::test]
    async fn verified_session_retires_same_named_ghost_identities() {
        let nonce = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir = std::env::temp_dir().join(format!("thekvm-ghost-retire-{nonce}"));
        std::fs::create_dir_all(&dir).unwrap();
        let live = "aa".repeat(32);
        let ghost = "bb".repeat(32);
        let other = "cc".repeat(32);
        let mut book = PeerBook::load_or_create(&dir).unwrap();
        book.pin_with_address("mint", live.clone(), Some("192.168.1.7:42110".into()))
            .unwrap();
        book.pin_with_address("mint", ghost.clone(), None).unwrap();
        book.pin_with_address("third", other.clone(), None).unwrap();
        let peers = Arc::new(tokio::sync::RwLock::new(book));
        retire_ghost_identities(&peers, &dir, "mint", &live, &dir).await;
        {
            let book = peers.read().await;
            assert!(book.is_pinned(&live));
            assert!(!book.is_pinned(&ghost));
            assert!(book.is_pinned(&other));
        }
        let file_book = PeerBook::load_or_create(&dir).unwrap();
        assert!(file_book.is_pinned(&live));
        assert!(!file_book.is_pinned(&ghost));
        assert!(file_book.is_pinned(&other));
        // A second verified session with nothing to retire is a no-op.
        retire_ghost_identities(&peers, &dir, "mint", &live, &dir).await;
        assert!(peers.read().await.is_pinned(&live));
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn ended_link_epochs_are_banned_until_replaced() {
        let id = 0xC0FF_EE00_u64;
        assert!(!link_ended(id));
        end_link(id);
        assert!(link_ended(id));
        assert!(!link_ended(id + 1));
        assert!(is_link_ended_rejection(&anyhow::anyhow!(
            "peer rejected session: link ended by this computer; press Connect for a fresh link"
        )));
        assert!(!is_link_ended_rejection(&anyhow::anyhow!(
            "peer rejected session: peer is not paired"
        )));
        // Display-case text never matches (the matcher is lowercase-only).
        assert!(!is_link_ended_rejection(&anyhow::anyhow!("Link ended")));
    }

    #[test]
    fn presence_lease_is_fresh_exclusive_and_ends_once() {
        let now = Instant::now();
        assert!(!presence_fresh(None, now));
        // TTL: a record older than PRESENCE_TTL is stale even without EOF
        // (the wedged-app case the janitor reaps).
        let stale_at = now
            .checked_sub(PRESENCE_TTL + Duration::from_millis(1))
            .expect("monotonic clock long enough");
        let fresh_at = now
            .checked_sub(PRESENCE_TTL - Duration::from_secs(1))
            .expect("monotonic clock long enough");
        assert!(!presence_fresh(
            Some(PresenceRecord {
                id: 1,
                last_seen: stale_at
            }),
            now
        ));
        assert!(presence_fresh(
            Some(PresenceRecord {
                id: 1,
                last_seen: fresh_at
            }),
            now
        ));
        // One live lease at a time: an app restarted faster than the old
        // socket noticed replaces it, and the old connection ends quietly.
        let first = presence_begin();
        assert!(ui_present());
        assert!(presence_touch(first));
        let second = presence_begin();
        assert!(!presence_touch(first));
        assert!(presence_touch(second));
        assert!(!presence_end(first));
        assert!(presence_end(second));
        assert!(!ui_present());
    }

    #[test]
    fn legacy_ui_contact_counts_only_until_a_lease_is_seen() {
        let now = Instant::now();
        assert!(!legacy_presence_fresh(None, false, now));
        let stale_at = now
            .checked_sub(PRESENCE_TTL + Duration::from_millis(1))
            .expect("monotonic clock long enough");
        let fresh_at = now
            .checked_sub(PRESENCE_TTL - Duration::from_secs(1))
            .expect("monotonic clock long enough");
        // An app that predates the presence lease still polls the device
        // lists; recent polling keeps the machine discoverable across a
        // daemon-only upgrade.
        assert!(!legacy_presence_fresh(Some(stale_at), false, now));
        assert!(legacy_presence_fresh(Some(fresh_at), false, now));
        // Once ANY real lease has been seen the fallback is off for good:
        // a wedged new app must not stay listed through its own polling.
        assert!(!legacy_presence_fresh(Some(fresh_at), true, now));
    }

    #[test]
    fn link_lease_lifecycle_is_epoch_scoped() {
        let fingerprint = "ab".repeat(32);
        let epoch = 0x5EED_0001_u64;
        let first = lease_begin(&fingerprint, "192.168.1.7:42110", Some(epoch));
        assert!(lease_touch(&fingerprint, Some(epoch), first));
        assert!(!lease_touch(&fingerprint, Some(epoch), first + 7));
        // A fresh child for the same peer+epoch supersedes the old record:
        // the old connection's EOF must not tear down the new link.
        let second = lease_begin(&fingerprint, "192.168.1.7:42110", Some(epoch));
        assert!(!lease_touch(&fingerprint, Some(epoch), first));
        assert!(lease_end(&fingerprint, Some(epoch), first).is_none());
        // Disconnect resolves the verified facts and removes the record,
        // making the child's later EOF a no-op instead of a second teardown.
        let taken = take_lease(Some(epoch), None).expect("lease resolved by epoch");
        assert_eq!(taken.fingerprint_hex, fingerprint);
        assert_eq!(taken.address, "192.168.1.7:42110");
        assert_eq!(taken.link_id, Some(epoch));
        assert!(lease_end(&fingerprint, Some(epoch), second).is_none());
        assert!(take_lease(Some(epoch), None).is_none());
        assert!(lease_end(&"cd".repeat(32), Some(epoch), 1).is_none());
    }

    #[test]
    fn outbound_epoch_owner_binds_the_dialed_peer() {
        let dialed = "5a".repeat(32);
        let other = "5b".repeat(32);
        let epoch = 0x5EED_0002_u64;
        let id = lease_begin(&dialed, "192.168.1.9:42110", Some(epoch));
        assert_eq!(
            outbound_epoch_owner(epoch).as_deref(),
            Some(dialed.as_str())
        );
        assert!(outbound_epoch_live(&dialed, epoch));
        assert!(outbound_epoch_live(&dialed.to_ascii_uppercase(), epoch));
        // A different paired device presenting the same epoch is not ours.
        assert!(!outbound_epoch_live(&other, epoch));
        assert!(!outbound_epoch_live(&dialed, epoch + 1));
        assert!(lease_end(&dialed, Some(epoch), id).is_some());
        assert_eq!(outbound_epoch_owner(epoch), None);
        assert!(!outbound_epoch_live(&dialed, epoch));
    }

    #[tokio::test]
    async fn teardown_link_bans_persists_and_is_idempotent() {
        let nonce = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir = std::env::temp_dir().join(format!("thekvm-teardown-{nonce}"));
        std::fs::create_dir_all(&dir).unwrap();
        let epoch = 0x7E5E_0000_u64 | (nonce % 0xFFFF) as u64;
        teardown_link(&dir, None, None, Some(epoch), "test").await;
        assert!(link_ended(epoch));
        let persisted = std::fs::read_to_string(dir.join("ended_links.json")).unwrap_or_default();
        assert!(persisted.contains(&epoch.to_string()), "{persisted}");
        // A second teardown for the same link (e.g. the child's lease EOF
        // after Disconnect already ran) must not panic or undo the ban.
        teardown_link(&dir, None, None, Some(epoch), "test-again").await;
        assert!(link_ended(epoch));
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn peer_geometry_cache_round_trips_and_rejects_other_peers() {
        let nonce = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir = std::env::temp_dir().join(format!("thekvm-geometry-{nonce}"));
        std::fs::create_dir_all(&dir).unwrap();
        assert_eq!(cached_peer_geometry(&dir, "ab"), None);
        remember_peer_geometry(
            &dir,
            "AB",
            ScreenGeometry {
                screen_id: 2,
                width: 1536,
                height: 864,
            },
        );
        // Fingerprints compare case-insensitively; a cache for another
        // peer (or a degenerate dim) never applies.
        assert_eq!(cached_peer_geometry(&dir, "ab"), Some((1536, 864)));
        assert_eq!(cached_peer_geometry(&dir, "cd"), None);
        remember_peer_geometry(
            &dir,
            "ab",
            ScreenGeometry {
                screen_id: 2,
                width: 0,
                height: 864,
            },
        );
        assert_eq!(cached_peer_geometry(&dir, "ab"), Some((1536, 864)));
        let _ = std::fs::remove_dir_all(dir);
    }

    /// The UI's long-poll take must wake the instant a paste lands — the
    /// whole point of the watch channel — not at the deadline, and it must
    /// answer empty at the deadline when nothing arrives (so the UI can
    /// observe settings changes and daemon restarts promptly).
    #[tokio::test]
    async fn clipboard_long_poll_wakes_on_stash_and_expires_quietly() {
        use kvm_protocol::control::{ClipboardKind, ClipboardUpdate, ControlResponse};
        let revision = (std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_millis() as u64)
            | 1;
        let waiting = tokio::spawn(await_inbound_clipboard(0, 0, 5_000, true));
        tokio::time::sleep(std::time::Duration::from_millis(30)).await;
        let started = std::time::Instant::now();
        stash_inbound_clipboard(revision, ClipboardKind::Text, "fast", 0, 0);
        let answer = tokio::time::timeout(std::time::Duration::from_secs(2), waiting)
            .await
            .expect("long poll did not wake on the stash")
            .unwrap();
        assert!(started.elapsed() < std::time::Duration::from_secs(2));
        match answer {
            ControlResponse::ClipboardUpdate(ClipboardUpdate {
                revision: seen,
                data,
                enabled,
                ..
            }) => {
                assert_eq!(seen, revision);
                assert_eq!(data, "fast");
                assert_eq!(enabled, Some(true));
            }
            other => panic!("unexpected long-poll answer: {other:?}"),
        }
        // Already-seen revision + short wait: empty answer at the deadline.
        let begun = std::time::Instant::now();
        match await_inbound_clipboard(revision, 0, 40, true).await {
            ControlResponse::ClipboardUpdate(ClipboardUpdate { revision: 0, .. }) => {}
            other => panic!("expected an empty update, got: {other:?}"),
        }
        assert!(begun.elapsed() >= std::time::Duration::from_millis(30));
    }

    #[test]
    fn declined_links_exit_instead_of_reringing_the_peer() {
        assert!(is_link_declined_rejection(&anyhow::anyhow!(
            "peer rejected session: declined the link on this computer"
        )));
        assert!(is_link_declined_rejection(&anyhow::anyhow!(
            "peer rejected session: link attempts from this device are paused for 1 minute after repeated denials"
        )));
        assert!(!is_link_declined_rejection(&anyhow::anyhow!(
            "peer rejected session: peer is not paired"
        )));
        assert!(!is_link_declined_rejection(&anyhow::anyhow!(
            "Connection refused (os error 111)"
        )));
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn run_user_fallback_ignores_greeter_and_service_accounts() {
        // Greeter service accounts hold /run/user/<uid>/bus at the login
        // screen; classifying one as logged-in dead-ends pre-login
        // control (the GDM-Wayland trap).
        assert!(!run_user_dir_counts_as_human(120, Some("gdm")));
        assert!(!run_user_dir_counts_as_human(998, Some("sddm")));
        assert!(!run_user_dir_counts_as_human(109, Some("lightdm")));
        assert!(!run_user_dir_counts_as_human(999, None));
        assert!(!run_user_dir_counts_as_human(1001, Some("_svc")));
        assert!(!run_user_dir_counts_as_human(1002, Some("greeter")));
        assert!(run_user_dir_counts_as_human(1000, Some("alice")));
        assert!(run_user_dir_counts_as_human(1000, None));
    }

    #[test]
    fn recent_inbound_hides_banned_and_expired_peers() {
        let fresh = RecentInboundRecordView {
            node_name: "mint".into(),
            address: "192.168.1.7:42110".into(),
            link_id: Some(11),
            kind: kvm_core::ClientKind::Desktop,
            age_secs: 0,
        };
        let old = RecentInboundRecordView {
            node_name: "old".into(),
            address: "192.168.1.9:42110".into(),
            link_id: None,
            kind: kvm_core::ClientKind::Android,
            age_secs: RECENT_INBOUND_MAX_SECS + 1,
        };
        let records = vec![("fp-fresh", &fresh), ("fp-old", &old)];
        // Banned epoch hidden, expired entry hidden, fresh survives.
        let view = recent_inbound_view(&records, &|id| id == Some(11));
        assert!(view.is_empty());
        let view = recent_inbound_view(&records, &|id| id == Some(99));
        assert_eq!(view.len(), 1);
        assert_eq!(view[0].fingerprint_hex, "fp-fresh");
        assert_eq!(view[0].link_id, Some(11));
        assert_eq!(view[0].last_seen_secs_ago, 0);
    }

    #[test]
    fn stale_hold_reaper_fires_only_without_a_drive() {
        // The total-freeze invariant: suppression requested + no active
        // drive = release now. Any other combination leaves the hold
        // alone (an active drive legitimately suppresses).
        assert!(stale_hold_needs_release(false, true));
        assert!(!stale_hold_needs_release(true, true));
        assert!(!stale_hold_needs_release(false, false));
        assert!(!stale_hold_needs_release(true, false));
    }

    #[test]
    fn reverse_scroll_inverts_wheel_and_trackpad_only() {
        use kvm_core::{InputEvent, WheelDelta};
        // Off: everything passes through untouched (the default feel).
        let wheel = InputEvent::SmoothWheel { x: 30, y: -240 };
        assert_eq!(apply_reverse_scroll(wheel, false), wheel);
        let motion = InputEvent::MouseMove { dx: 5, dy: -7 };
        assert_eq!(apply_reverse_scroll(motion, true), motion);
        let pinch = InputEvent::Pinch { delta: 240 };
        assert_eq!(apply_reverse_scroll(pinch, true), pinch);
        // On: mouse detents AND trackpad smooth deltas negate on both
        // axes (same inverse option for both devices); zoom/motion never.
        assert_eq!(
            apply_reverse_scroll(InputEvent::SmoothWheel { x: 30, y: -240 }, true),
            InputEvent::SmoothWheel { x: -30, y: 240 }
        );
        assert_eq!(
            apply_reverse_scroll(InputEvent::Wheel(WheelDelta { x: 1, y: -2 }), true),
            InputEvent::Wheel(WheelDelta { x: -1, y: 2 })
        );
        // Overflow-safe: extreme deltas saturate instead of wrapping.
        assert_eq!(
            apply_reverse_scroll(
                InputEvent::SmoothWheel {
                    x: i32::MIN,
                    y: i32::MAX
                },
                true
            ),
            InputEvent::SmoothWheel {
                x: i32::MAX,
                y: -i32::MAX
            }
        );
    }

    #[test]
    fn wheel_lane_needs_open_lane_quiet_keys_and_no_pinch() {
        // Key-free, gesture-free scroll may ride the motion lane's own
        // loss domain; anything needing order stays on the episode
        // stream (best-effort there, never the reliable write).
        assert!(wheel_use_lane(true, false, false));
        assert!(!wheel_use_lane(false, false, false));
        // Ctrl+wheel zoom (or Shift+wheel): the key and the wheel must
        // share one stream or zoom degrades to plain scroll.
        assert!(!wheel_use_lane(true, true, false));
        // Legacy pinch expansion's synthetic Ctrl travels the episode
        // stream, so its wheels must too.
        assert!(!wheel_use_lane(true, false, true));
        assert!(!wheel_use_lane(false, true, true));
    }

    #[test]
    fn geometry_sidecar_parses_and_preference_holds() {
        // Sidecar truth beats live measure beats configured fallback;
        // garbage never corrupts an advertisement.
        assert_eq!(
            parse_geometry_sidecar(r#"{"width":1536,"height":864}"#),
            Some((1536, 864))
        );
        assert_eq!(parse_geometry_sidecar(r#"{"width":0,"height":864}"#), None);
        assert_eq!(
            parse_geometry_sidecar(r#"{"width":99999,"height":864}"#),
            None
        );
        assert_eq!(parse_geometry_sidecar("not json"), None);
        assert_eq!(parse_geometry_sidecar(r#"{"width":1536}"#), None);
        let configured = Some(kvm_protocol::wire::ScreenGeometry {
            screen_id: 2,
            width: 1920,
            height: 1080,
        });
        // Sidecar wins over everything.
        assert_eq!(
            pick_geometry(2, Some((1536, 864)), Some((1280, 720)), configured)
                .map(|geometry| (geometry.width, geometry.height)),
            Some((1536, 864))
        );
        // Live measure wins over fallback.
        assert_eq!(
            pick_geometry(2, None, Some((1280, 720)), configured)
                .map(|geometry| (geometry.width, geometry.height)),
            Some((1280, 720))
        );
        // Zero live measure falls through to fallback.
        assert_eq!(
            pick_geometry(2, None, Some((0, 720)), configured)
                .map(|geometry| (geometry.width, geometry.height)),
            Some((1920, 1080))
        );
        // Nothing measured: configured fallback survives.
        assert_eq!(
            pick_geometry(2, None, None, configured)
                .map(|geometry| (geometry.width, geometry.height)),
            Some((1920, 1080))
        );
    }

    #[test]
    #[cfg(target_os = "windows")]
    fn announce_names_the_sender_space() {
        // The helper tracks the REMOTE cursor: the announce must name
        // the sender's dims — a local-space announce is the whole
        // silent-disarm class. Hello first, adopted layout second,
        // disabled never fantasy.
        use kvm_core::{Layout, Screen, ScreenId};
        let fingerprint = "cd".repeat(32);
        let layout = Layout {
            screens: vec![
                Screen {
                    id: ScreenId(2),
                    name: "local".into(),
                    x: 0,
                    y: 0,
                    width: 1536,
                    height: 960,
                    peer_fingerprint: None,
                },
                Screen {
                    id: ScreenId(1),
                    name: "peer".into(),
                    x: -1,
                    y: 0,
                    width: 1920,
                    height: 1080,
                    peer_fingerprint: Some(fingerprint.clone()),
                },
            ],
            self_screen: Some(ScreenId(2)),
            horizontal_edges: true,
            vertical_edges: true,
            wrap_edges: true,
        };
        let hello = Some(kvm_protocol::wire::ScreenGeometry {
            screen_id: 7,
            width: 1536,
            height: 864,
        });
        assert_eq!(
            remote_truth_for_announce(&layout, &fingerprint, &hello),
            ((1536, 864), "hello")
        );
        // No Hello: the adopted peer screen (same truth one handshake
        // later) — never the local screen.
        assert_eq!(
            remote_truth_for_announce(&layout, &fingerprint, &None),
            ((1920, 1080), "layout-peer")
        );
        // Unknown peer and no Hello: disabled, never fantasy.
        assert_eq!(
            remote_truth_for_announce(&layout, "unknown", &None),
            ((0, 0), "unknown")
        );
        // Degenerate Hello falls through to layout, not onto the wire.
        let degenerate = Some(kvm_protocol::wire::ScreenGeometry {
            screen_id: 7,
            width: 0,
            height: 864,
        });
        assert_eq!(
            remote_truth_for_announce(&layout, &fingerprint, &degenerate),
            ((1920, 1080), "layout-peer")
        );
    }

    #[test]
    fn sidecar_display_parses_strictly() {
        // Plain local display ids pass; anything else (paths, commands,
        // remote specs) is rejected — this string selects an X connection.
        assert_eq!(
            parse_sidecar_display(r#"{"width":1536,"height":864,"display":":0"}"#),
            Some(":0".to_owned())
        );
        assert_eq!(
            parse_sidecar_display(r#"{"width":1536,"height":864,"display":":0.0"}"#),
            Some(":0.0".to_owned())
        );
        assert_eq!(
            parse_sidecar_display(r#"{"width":1536,"height":864}"#),
            None
        );
        assert_eq!(parse_sidecar_display(r#"{"display":"/tmp/evil"}"#), None);
        assert_eq!(parse_sidecar_display(r#"{"display":"host:0"}"#), None);
        assert_eq!(parse_sidecar_display(r#"{"display":"; rm -rf ~"}"#), None);
    }

    #[test]
    #[cfg(target_os = "linux")]
    fn sidecar_xauthority_parses_strictly() {
        // Absolute cookie paths pass; relative paths, traversal, NUL
        // bytes, and overlong values are rejected — this path is trusted
        // for X authentication.
        assert_eq!(
            parse_sidecar_xauthority(
                r#"{"width":1536,"height":864,"xauthority":"/home/hs01/.Xauthority"}"#
            ),
            Some(std::path::PathBuf::from("/home/hs01/.Xauthority"))
        );
        assert_eq!(
            parse_sidecar_xauthority(r#"{"width":1536,"height":864}"#),
            None
        );
        assert_eq!(
            parse_sidecar_xauthority(r#"{"xauthority":"relative/.Xauthority"}"#),
            None
        );
        assert_eq!(
            parse_sidecar_xauthority(r#"{"xauthority":"/tmp/../etc/passwd"}"#),
            None
        );
        assert_eq!(parse_sidecar_xauthority(r#"{"xauthority":""}"#), None);
    }

    #[test]
    fn ban_exit_status_names_the_dead_epoch() {
        // The supervising UI parses this exact shape to auto-redial, so
        // the wording is a contract, not prose.
        assert_eq!(
            ban_ended_status(Some(16824951138575866452)),
            "ended ban 16824951138575866452 (link ended by the other side)"
        );
        assert_eq!(
            ban_ended_status(None),
            "ended ban none (link ended by the other side)"
        );
        assert!(is_link_ended_rejection(&anyhow::anyhow!(
            "peer rejected session: link ended by this computer"
        )));
        assert!(!is_link_ended_rejection(&anyhow::anyhow!(
            "connection refused"
        )));
    }

    #[test]
    fn starved_drives_trip_only_after_a_dozen_silent_pings() {
        // Healthy drives answer every Ping: the counter hovers near zero.
        assert!(!drive_starved(0));
        assert!(!drive_starved(1));
        assert!(!drive_starved(11));
        // Twelve consecutive Pings (~60s) with no Pong is proof, not noise.
        assert!(drive_starved(12));
        assert!(drive_starved(120));
    }

    #[test]
    fn inbound_settle_absorbs_echo_but_not_takeover() {
        // Settle window: small growth absorbed (echo), bursts fire.
        assert_eq!(inbound_absorb_threshold(0, false), 20);
        assert_eq!(inbound_absorb_threshold(300, false), 20);
        assert_eq!(inbound_absorb_threshold(500, false), 20);
        assert_eq!(inbound_absorb_threshold(999, false), 20);
        // Past the window the settle no longer suppresses on its own
        // (hot-drive stickiness is a separate threshold below).
        assert_eq!(inbound_absorb_threshold(1000, false), 0);
        assert_eq!(inbound_absorb_threshold(u64::MAX, false), 0);
        // Hot drive (our outbound flowing): echo trickles absorbed up to
        // the higher bar, real counter-runs still fire.
        assert_eq!(inbound_absorb_threshold(500, true), 20);
        assert_eq!(inbound_absorb_threshold(5000, false), 0);
        assert_eq!(inbound_absorb_threshold(5000, true), 10);
        assert_eq!(inbound_absorb_threshold(u64::MAX, true), 10);
    }

    #[test]
    fn single_fling_test_separates_phantom_shape() {
        use kvm_core::InputEvent;
        // One giant delta carrying the whole 16px budget: a fling, the
        // only shape the phantom veto may refuse.
        assert!(handoff_is_single_fling(InputEvent::MouseMove {
            dx: 500,
            dy: 30
        }));
        assert!(handoff_is_single_fling(InputEvent::MouseMove {
            dx: 16,
            dy: 0
        }));
        // Small final overshoots accumulated over many events: a
        // sustained deliberate push, never vetoed.
        assert!(!handoff_is_single_fling(InputEvent::MouseMove {
            dx: 3,
            dy: 0
        }));
        assert!(!handoff_is_single_fling(InputEvent::MouseMove {
            dx: 0,
            dy: -3
        }));
        // Non-motion handoffs never bypass the veto.
        assert!(handoff_is_single_fling(InputEvent::PinchEnd));
    }

    #[test]
    fn pinch_for_send_passes_native_and_expands_legacy() {
        use kvm_core::{InputEvent, KeyEvent};
        // Capable peer: gestures cross the wire untouched, no synthetic
        // modifier anywhere.
        let mut held = false;
        assert_eq!(
            pinch_for_send(InputEvent::Pinch { delta: 240 }, true, false, &mut held),
            vec![InputEvent::Pinch { delta: 240 }]
        );
        assert!(!held);
        assert_eq!(
            pinch_for_send(InputEvent::PinchEnd, true, false, &mut held),
            vec![InputEvent::PinchEnd]
        );
        // Older peer: identical to the legacy expansion (Ctrl wrap).
        let mut held = false;
        let out = pinch_for_send(InputEvent::Pinch { delta: 240 }, false, false, &mut held);
        assert!(held);
        assert_eq!(
            out,
            vec![
                InputEvent::Key(KeyEvent {
                    usage: HID_LEFT_CTRL,
                    pressed: true,
                    repeat: false,
                }),
                InputEvent::SmoothWheel { x: 0, y: 240 },
            ]
        );
        let out = pinch_for_send(InputEvent::PinchEnd, false, false, &mut held);
        assert!(!held);
        assert_eq!(
            out,
            vec![InputEvent::Key(KeyEvent {
                usage: HID_LEFT_CTRL,
                pressed: false,
                repeat: false,
            })]
        );
        // Non-gestures pass through on both paths.
        let mut held = false;
        let key = InputEvent::Key(KeyEvent {
            usage: 0x04,
            pressed: true,
            repeat: false,
        });
        assert_eq!(pinch_for_send(key, true, false, &mut held), vec![key]);
        assert_eq!(pinch_for_send(key, false, false, &mut held), vec![key]);
    }

    #[test]
    fn live_topology_config_hot_applies_mode_and_placement() {
        use kvm_core::{Edge, EdgeMode, InputEvent, Layout, RoutedEvent};
        let nonce = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir = std::env::temp_dir().join(format!("thekvm-live-config-{nonce}"));
        std::fs::create_dir_all(&dir).unwrap();
        let peer = "ab".repeat(32);
        let mut config = Config {
            device_name: "me".into(),
            layout: Layout::pair_default("me", "peer", &peer),
            edge_mode: EdgeMode::Double,
            ..Config::default()
        };
        config.save(&dir.join("config.json")).unwrap();
        let mut bytes_seen = std::fs::read(dir.join("config.json")).ok();
        let mut router = EdgeRouter::new(config.layout.clone()).unwrap();
        router.adopt_local_screen_size(1600, 900);
        let mut pending = None;
        // Unchanged file: nothing moves.
        apply_live_topology_config(
            &dir,
            &mut config,
            &mut router,
            &mut bytes_seen,
            &mut pending,
        );
        assert!(pending.is_none());
        assert_eq!(
            router.layout().self_screen().map(|s| (s.width, s.height)),
            Some((1600, 900))
        );
        // Mid-drive: the drive keeps the arrangement it entered under.
        router.place_local_cursor(1580, 450).unwrap();
        let handoff = router.route(InputEvent::MouseMove { dx: 5000, dy: 0 });
        assert!(matches!(
            handoff,
            RoutedEvent::Handoff {
                edge: Edge::Right,
                ..
            }
        ));
        let target = router.active_remote().unwrap();
        let mut updated = config.clone();
        updated.edge_mode = EdgeMode::Single;
        updated.layout.place_peer(&peer, Edge::Left).unwrap();
        updated.save(&dir.join("config.json")).unwrap();
        apply_live_topology_config(
            &dir,
            &mut config,
            &mut router,
            &mut bytes_seen,
            &mut pending,
        );
        assert!(pending.is_some(), "placement waits for the active drive");
        // Mode applied at once even mid-drive (it gates the next crossing).
        assert_eq!(config.edge_mode, EdgeMode::Single);
        router.restore_local(target).unwrap();
        // The retry runs on the next tick even though the file is unchanged.
        apply_live_topology_config(
            &dir,
            &mut config,
            &mut router,
            &mut bytes_seen,
            &mut pending,
        );
        assert!(pending.is_none(), "settled router adopts the edit");
        assert_eq!(
            router.layout().self_screen().map(|s| (s.width, s.height)),
            Some((1600, 900)),
            "placement edits must never overwrite measured geometry"
        );
        router.place_local_cursor(20, 450).unwrap();
        assert!(matches!(
            router.route(InputEvent::MouseMove { dx: -5000, dy: 0 }),
            RoutedEvent::Handoff {
                edge: Edge::Left,
                ..
            }
        ));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn failed_handoff_pins_the_cursor_on_the_border_and_cools_down() {
        use kvm_core::{InputEvent, RoutedEvent};
        let mut router = EdgeRouter::new(kvm_core::Layout::pair_default(
            "me",
            "peer",
            &"ab".repeat(32),
        ))
        .unwrap();
        // Crossing runs start at the border (see PHANTOM_START_GUARD_PX).
        router.place_local_cursor(1900, 540).unwrap();
        let handoff = router.route(InputEvent::MouseMove { dx: 5000, dy: 0 });
        assert!(matches!(handoff, RoutedEvent::Handoff { .. }));
        let target = router.active_remote().unwrap();
        router.restore_local(target).unwrap();
        let (x_before, y_before) = router.cursor_position();
        park_inside(&mut router, kvm_core::Edge::Right);
        let (x_after, y_after) = router.cursor_position();
        // Pinned ON the border pixel (Deskflow denial), along-edge kept.
        let screen = router.layout().screen(router.local_screen()).unwrap();
        assert_eq!(x_after, screen.width - 1);
        assert_eq!(y_after, y_before);
        assert!(!episode_cooling_down(None));
        assert!(episode_cooling_down(Some(std::time::Instant::now())));
        assert!(!episode_cooling_down(Some(
            std::time::Instant::now() - Duration::from_secs(2)
        )));
    }

    #[test]
    fn deferred_queue_stays_bounded_over_long_links() {
        assert!(!deferred_overflowed(0));
        assert!(!deferred_overflowed(63));
        assert!(deferred_overflowed(64));
        assert!(deferred_overflowed(10_000));
    }

    #[test]
    fn mesh_arrangement_validation_rejects_selfless_and_duplicate_meshes() {
        let me = "aa".repeat(32);
        let screen = |fp: &str, name: &str, col: i32, row: i32| MeshScreen {
            fingerprint_hex: fp.to_owned(),
            node_name: name.to_owned(),
            col,
            row,
            address: None,
        };
        let valid = vec![
            screen(&me, "this-pc", 0, 0),
            screen(&"bb".repeat(32), "peer", 1, 0),
        ];
        assert!(validate_mesh_arrangement(&valid, &me).is_ok());
        // Self-less mesh (the layout-wiping case).
        let selfless = vec![
            screen(&"bb".repeat(32), "peer", 0, 0),
            screen(&"cc".repeat(32), "other", 1, 0),
        ];
        assert!(validate_mesh_arrangement(&selfless, &me).is_err());
        // Self twice (via duplicate fingerprint).
        let dup_self = vec![
            screen(&me, "this-pc", 0, 0),
            screen(&me.to_uppercase(), "again", 1, 0),
        ];
        assert!(validate_mesh_arrangement(&dup_self, &me).is_err());
        // Duplicate names make name-based handoff routing ambiguous.
        let dup_name = vec![
            screen(&me, "same", 0, 0),
            screen(&"bb".repeat(32), "SAME", 1, 0),
        ];
        assert!(validate_mesh_arrangement(&dup_name, &me).is_err());
        // Duplicate cells.
        let dup_cell = vec![
            screen(&me, "this-pc", 0, 0),
            screen(&"bb".repeat(32), "peer", 0, 0),
        ];
        assert!(validate_mesh_arrangement(&dup_cell, &me).is_err());
        // Too few / too many / out of grid / empty name.
        assert!(validate_mesh_arrangement(&valid[..1], &me).is_err());
        let off_grid = vec![
            screen(&me, "this-pc", 5, 0),
            screen(&"bb".repeat(32), "peer", 1, 0),
        ];
        assert!(validate_mesh_arrangement(&off_grid, &me).is_err());
        let empty_name = vec![
            screen(&me, "  ", 0, 0),
            screen(&"bb".repeat(32), "peer", 1, 0),
        ];
        assert!(validate_mesh_arrangement(&empty_name, &me).is_err());
    }

    #[test]
    fn reconnect_backoff_grows_and_caps_without_a_fixed_cadence() {
        // 0 attempts is the first-retry delay; growth is exponential,
        // always within ±20% jitter of the 1/2/4/8/16/30s ladder, and
        // never exceeds the 30s cap (36s with +20% jitter).
        let ladder_ms = [1000u64, 2000, 4000, 8000, 16000, 30000, 30000];
        for (attempts, base) in ladder_ms.iter().enumerate() {
            let delay = reconnect_backoff(attempts as u64 + 1).as_millis() as u64;
            assert!(
                delay * 100 >= base * 80 && delay * 100 <= base * 120,
                "attempt {} delay {delay}ms outside ±20% of {base}ms",
                attempts + 1
            );
        }
        // Deterministic: same attempt, same delay (no RNG in the loop).
        assert_eq!(reconnect_backoff(7), reconnect_backoff(7));
        // Deep failure stays bounded.
        assert!(reconnect_backoff(10_000).as_secs() <= 36);
    }

    #[test]
    fn stall_breaker_trips_on_sustained_silence_only() {
        // Brief loss bursts never trip, however deep: the episode rides
        // them out in drops and recovers.
        assert!(!stall_breaker_tripped(0, 0));
        assert!(!stall_breaker_tripped(29, 10_000));
        assert!(!stall_breaker_tripped(1_000, 0));
        // Sustained silence trips: nothing getting through for seconds
        // means dead network, and the episode ends at once instead of
        // grinding one timeout per event with suppression held.
        assert!(!stall_breaker_tripped(30, 1_999));
        assert!(stall_breaker_tripped(30, 2_000));
        assert!(stall_breaker_tripped(100, 5_000));
    }

    #[test]
    fn inbound_yield_ignores_strays_but_honors_takeover() {
        // Handoff-less strays (echo, resting noise, single redialed
        // events) never yank control home mid-display.
        assert!(!inbound_yield_fires(0, false));
        assert!(!inbound_yield_fires(1, false));
        assert!(!inbound_yield_fires(4, false));
        // A sustained Handoff-less run still yields (a peer driving
        // without a Handoff flag, e.g. older peers, still pre-empts).
        assert!(inbound_yield_fires(5, false));
        assert!(inbound_yield_fires(50, false));
        // A peer that took the cursor (Handoff seen) pre-empts on any
        // fresh input within one probe tick.
        assert!(inbound_yield_fires(1, true));
        assert!(inbound_yield_fires(3, true));
    }

    #[test]
    fn divert_burst_needs_a_sustained_run_after_the_settle_window() {
        // The tail of the episode we just left (in-flight injected
        // events, a hand-off storm while the injector devices appear)
        // lands inside the settle window: it must never fire, however
        // many of them arrive.
        assert!(!divert_burst_fires(50, Duration::from_millis(0)));
        assert!(!divert_burst_fires(50, Duration::from_millis(300)));
        // Inside the window a trickle is absorbed too...
        assert!(!divert_burst_fires(1, Duration::from_millis(300)));
        assert!(!divert_burst_fires(4, Duration::from_millis(300)));
        // ...and past it only a real run fires: a peer actively driving
        // us back produces dozens per probe tick.
        assert!(divert_burst_fires(5, Duration::from_millis(900)));
        assert!(divert_burst_fires(200, Duration::from_secs(30)));
        // A quiet drive stays quiet forever.
        assert!(!divert_burst_fires(0, Duration::from_secs(600)));
    }

    #[test]
    fn native_reclaim_fires_only_on_fresh_peer_growth_plus_native_insistence() {
        let t0 = std::time::Instant::now();
        let mv = |dx: i32| InputEvent::MouseMove { dx, dy: 0 };
        let press = InputEvent::Key(kvm_core::KeyEvent {
            usage: 0x04,
            pressed: true,
            repeat: false,
        });
        let mut reclaim = NativeReclaim::default();
        // Peer quiet (echo never grew): any amount of native motion is
        // ordinary local use and never fires.
        assert!(!reclaim.on_native_event(&mv(-500), 0, t0));
        assert!(!reclaim.on_native_event(&press, 0, t0));
        // Peer driving (echo grew by 2): below the growth floor, neither
        // a press nor motion fires — one stray echo tail must not end a
        // drive. The motion still banks toward the px budget.
        assert!(!reclaim.on_native_event(&press, 2, t0));
        assert!(!reclaim.on_native_event(&mv(-10), 2, t0));
        // Growth reaches the floor: sustained motion crosses the px
        // budget (10 + 30 + 30 + 40 >= 96) and fires exactly once.
        assert!(!reclaim.on_native_event(&mv(-30), 5, t0));
        assert!(!reclaim.on_native_event(&mv(-30), 5, t0));
        assert!(reclaim.on_native_event(&mv(-40), 5, t0));
        // Re-baselined + cooldown: the same growth cannot re-fire, and a
        // press inside the cooldown is absorbed too.
        assert!(!reclaim.on_native_event(&mv(-500), 9, t0));
        assert!(!reclaim.on_native_event(&press, 9, t0));
        // After the cooldown, a fresh press under fresh growth fires.
        let t1 = t0 + NATIVE_RECLAIM_COOLDOWN + Duration::from_secs(1);
        assert!(reclaim.on_native_event(&press, 12, t1));
        // Peer goes quiet: accumulation forgotten, baseline follows.
        assert!(!reclaim.on_native_event(&mv(-500), 12, t1));
        reclaim.reset(20);
        assert!(!reclaim.on_native_event(&mv(-500), 20, t1));
    }

    #[test]
    fn inbound_activity_stamp_moves_on_any_growth() {
        // The idle-dual arbitration reads "did the peer move recently?"
        // from this stamp, so it must track OBSERVED growth rather than
        // only yields: a drive the peer is quietly reading never
        // qualifies as a standoff, and one where the peer is actively
        // pushing never looks idle.
        let counter = std::sync::Arc::new(std::sync::atomic::AtomicU64::new(0));
        let stamp = std::sync::Arc::new(std::sync::atomic::AtomicU64::new(NO_INPUT_YET));
        // Nothing seen yet: the sentinel, which never reads as a real age
        // (see NO_INPUT_YET for why plain 0 cannot be used).
        assert_eq!(
            stamp.load(std::sync::atomic::Ordering::Relaxed),
            NO_INPUT_YET
        );
        note_inbound_activity(&counter, &stamp);
        let stamped = stamp.load(std::sync::atomic::Ordering::Relaxed);
        assert_ne!(
            stamped, NO_INPUT_YET,
            "one event must produce a real timestamp"
        );
        let age = now_millis().saturating_sub(stamped);
        assert!(age < 1_000, "activity must stamp a fresh age, got {age}ms");
        // Every event moves the counter, and the listing sees the count.
        note_inbound_activity(&counter, &stamp);
        assert_eq!(counter.load(std::sync::atomic::Ordering::Relaxed), 2);
    }

    #[test]
    fn sticky_driving_only_counts_while_the_peer_actually_moved() {
        // The regression: `driving` is sticky for the whole session, so a
        // peer that took the cursor once and then walked away used to read
        // as an active counter-drive, hanging up every later crossing.
        // Fresh input = a real takeover; stale = history.
        assert!(peer_drive_is_active(true, Some(0)));
        assert!(peer_drive_is_active(true, Some(PEER_DRIVE_FRESH_MS)));
        // A takeover two seconds ago is still a takeover.
        assert!(peer_drive_is_active(true, Some(2_000)));
        // ...ten seconds ago it is history, whatever the flag says.
        assert!(!peer_drive_is_active(true, Some(10_000)));
        assert!(!peer_drive_is_active(true, Some(u64::MAX)));
        // An older daemon reports no age at all: never pre-empt on the
        // bare flag, let the input-growth probe decide instead.
        assert!(!peer_drive_is_active(true, None));
        // Not driving is not driving, freshness or not.
        assert!(!peer_drive_is_active(false, Some(0)));
        assert!(!peer_drive_is_active(false, None));
    }

    #[test]
    fn base64_chunks_split_anywhere_but_reassemble() {
        let payload = "eA==".repeat(30_000);
        let chunks = split_base64_chunks(&payload);
        assert!(chunks.len() > 1);
        assert!(chunks.iter().all(|chunk| chunk.len() <= 48 * 1024));
        assert_eq!(chunks.concat(), payload);
        let tiny = "eA==";
        assert_eq!(split_base64_chunks(tiny), vec![tiny]);
    }

    #[test]
    fn relay_payload_never_splits_utf8() {
        let payload = "héllo—world—".repeat(8_000);
        let chunks = split_relay_payload(&payload, true);
        assert!(chunks.len() > 1);
        for chunk in &chunks {
            assert!(chunk.len() <= 48 * 1024);
        }
        assert_eq!(chunks.concat(), payload);
        // Base64 takes the plain path with identical reassembly.
        let b64 = "eA==".repeat(30_000);
        assert_eq!(split_relay_payload(&b64, false).concat(), b64);
    }

    #[test]
    fn image_assembly_is_byte_exact_and_fail_closed() {
        let mut assembly = ImageAssembly::default();
        // Over-cap header refused before the first chunk.
        assert!(matches!(
            assembly.feed_start(7, u64::MAX, 99, 800, 600, 1024),
            ImageFeed::Dropped
        ));
        // Degenerate dims refused.
        assert!(matches!(
            assembly.feed_start(7, 100, 1, 0, 600, 1024),
            ImageFeed::Dropped
        ));
        // Honest transfer assembles byte-exact.
        assert!(matches!(
            assembly.feed_start(7, 8, 2, 800, 600, 1024),
            ImageFeed::Pending
        ));
        assert!(matches!(
            assembly.feed_chunk(7, 0, "eA=="),
            ImageFeed::Pending
        ));
        // Wrong index aborts the whole transfer.
        assert!(matches!(
            assembly.feed_chunk(7, 2, "eA=="),
            ImageFeed::Dropped
        ));
        assert!(matches!(
            assembly.feed_start(7, 8, 2, 800, 600, 1024),
            ImageFeed::Pending
        ));
        assert!(matches!(
            assembly.feed_chunk(7, 0, "eA=="),
            ImageFeed::Pending
        ));
        assert!(matches!(
            assembly.feed_chunk(7, 1, "eA=="),
            ImageFeed::Pending
        ));
        match assembly.feed_end(7) {
            ImageFeed::Ready(paste) => {
                assert_eq!(paste.png_base64, "eA==eA==");
                assert_eq!((paste.width, paste.height), (800, 600));
            }
            _ => panic!("honest image transfer must complete"),
        }
    }

    #[test]
    fn transfer_debounce_matches_mwb_last_jump() {
        // No transfer yet: drive.
        assert!(!transfer_debounced(None));
        let just = std::time::Instant::now();
        // A transfer that just finished: hold.
        assert!(transfer_debounced(Some(just)));
        // An old transfer: drive again.
        let old = just - Duration::from_secs(1);
        assert!(!transfer_debounced(Some(old)));
    }

    #[test]
    fn yield_cooldown_paces_repush_after_yielding_to_inbound() {
        // Never yielded: drive.
        assert!(!yield_cooling_down(None));
        let just = std::time::Instant::now();
        // Just yielded to an inbound drive: hold briefly, so opposite-edge
        // holding cannot ping-pong the drive back instantly — but only
        // briefly, so a deliberate push a beat later crosses at once
        // instead of demanding the wiggle ritual.
        assert!(yield_cooling_down(Some(just)));
        assert!(yield_cooling_down(Some(just - Duration::from_millis(100))));
        assert!(!yield_cooling_down(Some(just - Duration::from_millis(300))));
        // An old yield: drive again.
        let old = just - Duration::from_secs(3);
        assert!(!yield_cooling_down(Some(old)));
    }

    #[test]
    fn control_candidates_cover_user_daemon_and_system_dirs() {
        // The deadlock fix queries every local control endpoint that may
        // know about an inbound drive: the child dir, the daemon dir
        // override, and the privileged system dir. Duplicates collapse.
        let primary = std::path::PathBuf::from("/tmp/thekvm-user");
        let candidates = daemon_control_candidates(&primary);
        assert!(candidates.contains(&primary));
        assert!(candidates.contains(&system_data_dir()));
        // No daemon-dir override in test env: exactly user + system.
        assert_eq!(candidates.len(), 2);
    }

    #[test]
    fn pinch_expands_to_ctrl_wheel_with_gesture_scoped_hold() {
        use kvm_core::KeyEvent;
        let ctrl_down = InputEvent::Key(KeyEvent {
            usage: HID_LEFT_CTRL,
            pressed: true,
            repeat: false,
        });
        let ctrl_up = InputEvent::Key(KeyEvent {
            usage: HID_LEFT_CTRL,
            pressed: false,
            repeat: false,
        });
        // Gesture start: synthetic Ctrl down, then the wheel.
        let mut held = false;
        assert_eq!(
            pinch_expansion(InputEvent::Pinch { delta: 240 }, false, &mut held),
            vec![ctrl_down, InputEvent::SmoothWheel { x: 0, y: 240 }]
        );
        assert!(held);
        // Mid-gesture: wheel only, no repeated Ctrl.
        assert_eq!(
            pinch_expansion(InputEvent::Pinch { delta: -120 }, false, &mut held),
            vec![InputEvent::SmoothWheel { x: 0, y: -120 }]
        );
        // Zero-delta tick: nothing (no empty wheel on the wire).
        assert!(pinch_expansion(InputEvent::Pinch { delta: 0 }, false, &mut held).is_empty());
        // Gesture end: synthetic Ctrl up, hold cleared.
        assert_eq!(
            pinch_expansion(InputEvent::PinchEnd, false, &mut held),
            vec![ctrl_up]
        );
        assert!(!held);
        // Stray end without a hold: silent.
        assert!(pinch_expansion(InputEvent::PinchEnd, false, &mut held).is_empty());
    }

    #[test]
    fn pinch_never_steals_a_physically_held_ctrl() {
        // The user really holds Ctrl while pinching: no synthetic down,
        // and the gesture end must NOT release their key.
        let mut held = false;
        assert_eq!(
            pinch_expansion(InputEvent::Pinch { delta: 120 }, true, &mut held),
            vec![InputEvent::SmoothWheel { x: 0, y: 120 }]
        );
        assert!(!held);
        assert!(pinch_expansion(InputEvent::PinchEnd, true, &mut held).is_empty());
    }

    #[test]
    fn inbound_link_registry_tracks_and_drops_live_sessions() {
        let fp = "dd".repeat(32);
        // No session: nothing listed, nothing to drop.
        remove_inbound_link(&fp, 1);
        assert!(!drop_inbound_link(&fp));
        assert!(list_inbound_links().iter().all(|s| s.fingerprint_hex != fp));
        // Register: listed with name and address, droppable.
        let (id, _rx, inputs, driving, last_input) = register_inbound_link(
            &fp,
            "mint",
            "192.168.1.7:42110",
            kvm_core::ClientKind::Desktop,
            Some(7),
        );
        let listed: Vec<_> = list_inbound_links()
            .into_iter()
            .filter(|s| s.fingerprint_hex == fp)
            .collect();
        assert_eq!(listed.len(), 1);
        assert_eq!(listed[0].node_name, "mint");
        assert_eq!(listed[0].address, "192.168.1.7:42110");
        assert_eq!(listed[0].link_id, Some(7));
        // Fresh registration reports zero input activity and not driving.
        assert_eq!(listed[0].input_events, 0);
        assert!(!listed[0].driving);
        // Serve-loop bumps surface through the listing (the yield
        // probe's activity signal), together with the freshness stamp
        // that makes the sticky driving flag decidable. One call per
        // event, exactly as the serve loop does it.
        for _ in 0..25 {
            note_inbound_activity(&inputs, &last_input);
        }
        driving.store(true, std::sync::atomic::Ordering::Relaxed);
        let relisted: Vec<_> = list_inbound_links()
            .into_iter()
            .filter(|s| s.fingerprint_hex == fp)
            .collect();
        assert_eq!(relisted[0].input_events, 25);
        assert!(relisted[0].driving);
        assert!(relisted[0].last_input_age_ms.is_some_and(|age| age < 1_000));
        assert!(drop_inbound_link(&fp));
        // Wrong id must not unregister (a redialed successor survives).
        remove_inbound_link(&fp, id + 999);
        assert!(list_inbound_links().iter().any(|s| s.fingerprint_hex == fp));
        // Right id unregisters.
        remove_inbound_link(&fp, id);
        assert!(list_inbound_links().iter().all(|s| s.fingerprint_hex != fp));
    }

    #[test]
    fn inbound_activity_growth_fires_only_on_fresh_input() {
        use std::collections::HashMap;
        let mut baseline = HashMap::new();
        // Idle persistent link (the two-way-edge dial-back): static
        // totals never fire, no matter how large.
        let mut current = HashMap::new();
        current.insert("peer".to_owned(), 10_000u64);
        assert_eq!(inbound_inputs_growth(&mut baseline, &current), 0);
        // Still static on the next probe: still nothing.
        assert_eq!(inbound_inputs_growth(&mut baseline, &current), 0);
        // Fresh motion while we drive: fires with the exact growth.
        current.insert("peer".to_owned(), 10_041u64);
        assert_eq!(inbound_inputs_growth(&mut baseline, &current), 41);
        // Baseline absorbed it: same snapshot is quiet again.
        assert_eq!(inbound_inputs_growth(&mut baseline, &current), 0);
        // A redialed session (counter reset) refreshes without firing.
        current.insert("peer".to_owned(), 3u64);
        assert_eq!(inbound_inputs_growth(&mut baseline, &current), 0);
        // ...and growth on the new session fires normally.
        current.insert("peer".to_owned(), 5u64);
        assert_eq!(inbound_inputs_growth(&mut baseline, &current), 2);
        // A brand-new fingerprint mid-drive records without firing
        // (never yank a healthy drive for a redial).
        current.insert("peer2".to_owned(), 7u64);
        assert_eq!(inbound_inputs_growth(&mut baseline, &current), 0);
        // Continued driving on either session fires.
        current.insert("peer2".to_owned(), 9u64);
        assert_eq!(inbound_inputs_growth(&mut baseline, &current), 2);
        // Empty snapshot (link down) is quiet and keeps baselines.
        let empty = HashMap::new();
        assert_eq!(inbound_inputs_growth(&mut baseline, &empty), 0);
        assert_eq!(inbound_inputs_growth(&mut baseline, &current), 0);
    }

    #[test]
    fn scroll_lock_press_detects_only_the_lock_key_down() {
        use kvm_core::{InputEvent, KeyEvent};
        assert!(is_scroll_lock_press(&InputEvent::Key(KeyEvent {
            usage: SCROLL_LOCK_USAGE,
            pressed: true,
            repeat: false,
        })));
        assert!(!is_scroll_lock_press(&InputEvent::Key(KeyEvent {
            usage: SCROLL_LOCK_USAGE,
            pressed: false,
            repeat: false,
        })));
        assert!(!is_scroll_lock_press(&InputEvent::Key(KeyEvent {
            usage: 0x04,
            pressed: true,
            repeat: false,
        })));
        assert!(!is_scroll_lock_press(&InputEvent::MouseMove {
            dx: 1,
            dy: 0
        }));
    }

    #[test]
    fn hotkey_switch_reads_ctrl_shift_digits_only() {
        use kvm_core::{InputEvent, InputState, KeyEvent};
        let both = InputState {
            pressed_keys: vec![HID_LEFT_CTRL_USAGE, HID_LEFT_SHIFT_USAGE],
            pressed_buttons: Vec::new(),
        };
        let shift_only = InputState {
            pressed_keys: vec![HID_LEFT_SHIFT_USAGE],
            pressed_buttons: Vec::new(),
        };
        let ctrl_only = InputState {
            pressed_keys: vec![HID_RIGHT_CTRL_USAGE],
            pressed_buttons: Vec::new(),
        };
        let plain = InputState::default();
        let key = |usage, pressed, repeat| {
            InputEvent::Key(KeyEvent {
                usage,
                pressed,
                repeat,
            })
        };
        assert_eq!(
            hotkey_switch_number(&key(HOTKEY_DIGIT1_USAGE, true, false), &both),
            Some(1)
        );
        assert_eq!(
            hotkey_switch_number(&key(HOTKEY_DIGIT1_USAGE + 1, true, false), &both),
            Some(2)
        );
        assert_eq!(
            hotkey_switch_number(&key(HOTKEY_DIGIT9_USAGE, true, false), &both),
            Some(9)
        );
        // Numpad digits count too.
        assert_eq!(
            hotkey_switch_number(&key(HOTKEY_NUMPAD1_USAGE + 2, true, false), &both),
            Some(3)
        );
        // Either modifier alone, a release, an auto-repeat, "0", F-keys
        // and ordinary keys are never switches.
        assert_eq!(
            hotkey_switch_number(&key(HOTKEY_DIGIT1_USAGE, true, false), &shift_only),
            None
        );
        assert_eq!(
            hotkey_switch_number(&key(HOTKEY_DIGIT1_USAGE, true, false), &ctrl_only),
            None
        );
        assert_eq!(
            hotkey_switch_number(&key(HOTKEY_DIGIT1_USAGE, true, false), &plain),
            None
        );
        assert_eq!(
            hotkey_switch_number(&key(HOTKEY_DIGIT1_USAGE, false, false), &both),
            None
        );
        assert_eq!(
            hotkey_switch_number(&key(HOTKEY_DIGIT1_USAGE, true, true), &both),
            None
        );
        assert_eq!(
            hotkey_switch_number(&key(HOTKEY_DIGIT1_USAGE - 1, true, false), &both),
            None
        );
        assert_eq!(hotkey_switch_number(&key(0x3a, true, false), &both), None);
        assert_eq!(
            hotkey_switch_number(&InputEvent::MouseMove { dx: 9, dy: 0 }, &both),
            None
        );
    }

    #[test]
    fn unknown_peer_rejection_matches_only_trust_failures() {
        assert!(unknown_peer_rejection(&anyhow::anyhow!(
            "peer 192.168.1.7:42110 is not paired (fingerprint {})",
            "ab".repeat(32)
        )));
        assert!(unknown_peer_rejection(&anyhow::anyhow!(
            "peer rejected session: peer is not paired"
        )));
        assert!(!unknown_peer_rejection(&anyhow::anyhow!(
            "peer rejected session: privileged remote input is disabled locally"
        )));
        assert!(!unknown_peer_rejection(&anyhow::anyhow!(
            "connect daemon control socket timed out after 3s"
        )));
        assert!(!unknown_peer_rejection(&anyhow::anyhow!(
            "no answer from 192.168.1.7:42110 after 10s"
        )));
    }

    #[test]
    fn audit_log_sanitizes_multiline_boundary_records() {
        let nonce = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir = std::env::temp_dir().join(format!("thekvm-audit-test-{nonce}"));
        audit_event(&dir, "session-accepted peer=test\nunexpected-line");
        let contents = std::fs::read_to_string(dir.join("audit.log")).unwrap();
        assert!(contents.contains("session-accepted peer=test unexpected-line"));
        assert_eq!(contents.lines().count(), 1);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn state_sync_rejects_duplicate_or_oversized_control_sets() {
        assert!(sync_state(&InputState {
            pressed_keys: vec![0x04, 0x04],
            pressed_buttons: Vec::new(),
        })
        .is_err());
        assert!(sync_state(&InputState {
            pressed_keys: vec![0x04; MAX_SYNC_KEYS + 1],
            pressed_buttons: Vec::new(),
        })
        .is_err());
        assert!(sync_state(&InputState {
            pressed_keys: vec![0x04, 0xe0],
            pressed_buttons: vec![MouseButton::Left, MouseButton::Forward],
        })
        .is_ok());
    }

    #[test]
    fn capture_snapshot_barrier_covers_events_already_reflected_in_state() {
        let mut captured = CapturedState::default();
        let pressed = captured
            .record(InputEvent::Key(kvm_core::KeyEvent {
                usage: 0xe0,
                pressed: true,
                repeat: false,
            }))
            .unwrap();
        let motion = captured
            .record(InputEvent::MouseMove { dx: 4, dy: -2 })
            .unwrap();
        let released = captured
            .record(InputEvent::Key(kvm_core::KeyEvent {
                usage: 0xe0,
                pressed: false,
                repeat: false,
            }))
            .unwrap();
        let snapshot = captured.snapshot();

        assert_eq!(pressed.event_id, 1);
        assert_eq!(motion.event_id, 2);
        assert_eq!(released.event_id, 3);
        assert_eq!(snapshot.last_event_id, 3);
        assert!(snapshot.state.pressed_keys.is_empty());
    }

    #[test]
    fn clipboard_chunks_split_on_char_boundaries() {
        // Small text is a single piece.
        assert_eq!(split_clipboard_chunks("hello"), vec!["hello"]);
        // Large multi-byte text splits without breaking UTF-8: every
        // piece re-joins exactly, and no piece exceeds the wire chunk.
        let text = "é".repeat(100_000);
        let chunks = split_clipboard_chunks(&text);
        assert!(chunks.len() > 1);
        for chunk in &chunks {
            assert!(chunk.len() <= CLIPBOARD_CHUNK_BYTES);
        }
        assert_eq!(chunks.concat(), text);
    }

    #[test]
    fn clipboard_assembly_applies_only_byte_exact_transfers() {
        let cap = 2 * 1024 * 1024;
        let mut assembly = ClipboardAssembly::default();
        // Over-cap header refused before any chunk.
        assert!(matches!(
            assembly.feed_start(1, cap + 1, 50, cap),
            ClipboardFeed::Dropped
        ));
        // Happy path: 100KB in 3 chunks applies.
        let text = "x".repeat(100_000);
        let pieces = split_clipboard_chunks(&text);
        assert!(matches!(
            assembly.feed_start(7, text.len() as u64, pieces.len() as u32, cap),
            ClipboardFeed::Pending
        ));
        for (index, piece) in pieces.iter().enumerate() {
            assert!(matches!(
                assembly.feed_chunk(7, index as u32, piece),
                ClipboardFeed::Pending
            ));
        }
        assert!(matches!(
            assembly.feed_end(7),
            ClipboardFeed::Ready(done) if done == text
        ));
        // Wrong index aborts.
        assert!(matches!(
            assembly.feed_start(8, 10, 1, cap),
            ClipboardFeed::Pending
        ));
        assert!(matches!(
            assembly.feed_chunk(8, 3, "late"),
            ClipboardFeed::Dropped
        ));
        // Truncated End (bytes short of declared total) fails closed.
        assert!(matches!(
            assembly.feed_start(9, 10, 1, cap),
            ClipboardFeed::Pending
        ));
        assert!(matches!(
            assembly.feed_chunk(9, 0, "short"),
            ClipboardFeed::Pending
        ));
        assert!(matches!(assembly.feed_end(9), ClipboardFeed::Dropped));
        // A newer Start supersedes an open transfer.
        assert!(matches!(
            assembly.feed_start(10, 5, 1, cap),
            ClipboardFeed::Pending
        ));
        assert!(matches!(
            assembly.feed_start(11, 5, 1, cap),
            ClipboardFeed::Pending
        ));
        assert!(matches!(
            assembly.feed_chunk(11, 0, "hello"),
            ClipboardFeed::Pending
        ));
        assert!(matches!(
            assembly.feed_end(11),
            ClipboardFeed::Ready(done) if done == "hello"
        ));
    }

    #[test]
    fn registry_freshness_covers_udp_motion_for_the_lease() {
        // UDP motion bypasses the episode task, so the lease must read
        // the registry stamp: fresh stamp counts, unseen/stale/sentinel
        // does not. Explicit clock: the test process is younger than the
        // 45s lease, so "old" is constructed arithmetically.
        let fp = "fd".repeat(32);
        assert!(!registry_input_recent_at(&fp, 1_000_000));
        let (id, _drop, _events, _driving, last_input) = register_inbound_link(
            &fp,
            "lease-probe",
            "192.168.1.9:42110",
            kvm_core::ClientKind::Desktop,
            Some(7),
        );
        // Registered but silent: the sentinel is not freshness.
        assert!(!registry_input_recent_at(&fp, 1_000_000));
        last_input.store(900_000, std::sync::atomic::Ordering::Relaxed);
        // 44.999s old: fresh; exactly 45s: past the lease.
        assert!(registry_input_recent_at(&fp, 944_999));
        assert!(!registry_input_recent_at(&fp, 945_000));
        // Future stamps (clock skew) never count.
        assert!(!registry_input_recent_at(&fp, 899_999));
        remove_inbound_link(&fp, id);
        assert!(!registry_input_recent_at(&fp, 944_999));
    }

    #[test]
    fn capture_state_tags_and_throttles_key_repeats_and_always_forwards_buttons() {
        use kvm_core::KeyEvent;
        let mut captured = CapturedState::default();
        let press = || {
            InputEvent::Key(kvm_core::KeyEvent {
                usage: 0x04,
                pressed: true,
                repeat: false,
            })
        };
        // Fresh press flows untagged.
        let first = captured.record(press()).unwrap();
        assert!(matches!(
            first.event,
            InputEvent::Key(KeyEvent {
                pressed: true,
                repeat: false,
                ..
            })
        ));
        // First typematic repeat flows TAGGED (Windows re-taps it; Linux
        // drops it on the held key and repeats natively).
        let second = captured.record(press()).unwrap();
        assert!(matches!(
            second.event,
            InputEvent::Key(KeyEvent {
                pressed: true,
                repeat: true,
                ..
            })
        ));
        // An immediate second repeat is the same finger inside the
        // throttle window: collapsed here so the release never queues
        // behind its own flood (the WIIIIIL shape).
        assert!(captured.record(press()).is_none());
        std::thread::sleep(REPEAT_THROTTLE_WINDOW + std::time::Duration::from_millis(10));
        assert!(captured.record(press()).is_some());
        // Release flows untagged; a duplicate release is nothing.
        let release = captured
            .record(InputEvent::Key(kvm_core::KeyEvent {
                usage: 0x04,
                pressed: false,
                repeat: false,
            }))
            .unwrap();
        assert!(matches!(
            release.event,
            InputEvent::Key(KeyEvent {
                pressed: false,
                repeat: false,
                ..
            })
        ));
        assert!(captured
            .record(InputEvent::Key(kvm_core::KeyEvent {
                usage: 0x04,
                pressed: false,
                repeat: false,
            }))
            .is_none());

        let button = InputEvent::MouseButton {
            button: MouseButton::Left,
            pressed: true,
        };
        let first = captured.record(button).unwrap();
        let second = captured
            .record(button)
            .expect("a repeated press still forwards");
        assert!(second.event_id > first.event_id);
        let up = InputEvent::MouseButton {
            button: MouseButton::Left,
            pressed: false,
        };
        assert!(captured.record(up).is_some());
        assert!(
            captured.record(up).is_some(),
            "a release of an already-up button still forwards"
        );
    }

    #[test]
    fn crossing_barrier_keeps_the_click_queued_after_the_motion() {
        // The barrier is the triggering motion, not a later snapshot.
        assert!(event_passes_barrier(101, 0, Some(100), false));
        assert!(!event_passes_barrier(100, 0, Some(100), false));
        assert!(!event_passes_barrier(50, 80, Some(100), false));
        assert!(event_passes_barrier(50, 80, Some(100), true));
        assert!(event_passes_barrier(1, 0, None, false));
    }

    #[test]
    fn resting_on_the_peer_screen_does_not_yield() {
        assert!(!idle_rest_yields());
    }

    #[test]
    fn local_clipboard_offer_assembles_and_resets_on_a_new_generation() {
        use kvm_protocol::control::ClipboardKind;
        let mut assembly = OfferAssembly::default();
        assert!(assembly
            .push(1, ClipboardKind::Text, 2, 0, "hel".into(), 0, 0)
            .unwrap()
            .is_none());
        let ready = assembly
            .push(1, ClipboardKind::Text, 2, 1, "lo".into(), 0, 0)
            .unwrap()
            .expect("two chunks make one paste");
        assert_eq!(ready.generation, 1);
        assert_eq!(ready.payload, "hello");
        assert!(assembly
            .push(2, ClipboardKind::Text, 1, 0, "next".into(), 0, 0)
            .unwrap()
            .is_some());
        assert!(assembly
            .push(0, ClipboardKind::Text, 1, 0, "nope".into(), 0, 0)
            .is_err());
    }

    #[test]
    fn motion_sequence_discards_reordered_datagrams_and_handles_wrap() {
        let mut sequence = MotionSequence::default();
        assert!(sequence.accept(10));
        assert!(sequence.accept(11));
        assert!(!sequence.accept(10));
        assert!(!sequence.accept(11));

        let mut wrapped = MotionSequence {
            latest: Some(u64::MAX),
        };
        assert!(wrapped.accept(0));
        assert!(!wrapped.accept(u64::MAX));
    }

    #[test]
    fn fingerprint_validation_rejects_ambiguous_peer_ids() {
        assert!(valid_fingerprint(&"ab".repeat(32)));
        assert!(valid_fingerprint(&"AB".repeat(32)));
        assert!(!valid_fingerprint("ab"));
        assert!(!valid_fingerprint(&format!("{}g", "ab".repeat(31))));
    }

    #[test]
    fn dialback_address_is_dialable_never_ephemeral() {
        use kvm_protocol::pairing::Peer;
        use std::net::{IpAddr, Ipv4Addr};

        let fp = "aa".repeat(32);
        let inbound: SocketAddr = SocketAddr::new(IpAddr::V4(Ipv4Addr::new(192, 168, 1, 6)), 53622);
        // Exact book entry wins, even when the inbound source port differs.
        let mut book = PeerBook::default();
        book.peers.push(Peer {
            name: "mint".into(),
            fingerprint_hex: fp.clone(),
            address: Some("192.168.1.6:42110".into()),
            kind: kvm_core::ClientKind::Desktop,
        });
        assert_eq!(
            dialable_peer_address(&book, &fp, "mint", inbound),
            "192.168.1.6:42110"
        );
        // Same-named sibling (same machine, re-paired identity) heals a
        // book entry pinned without an address.
        book.peers[0].address = None;
        book.peers.push(Peer {
            name: "mint".into(),
            fingerprint_hex: "bb".repeat(32),
            address: Some("192.168.1.6:42110".into()),
            kind: kvm_core::ClientKind::Desktop,
        });
        assert_eq!(
            dialable_peer_address(&book, &fp, "mint", inbound),
            "192.168.1.6:42110"
        );
        // Unknown peer: inbound IP on the standard daemon port — the
        // ephemeral source port (53622 here) must never come back out.
        book.peers.clear();
        let dialed = dialable_peer_address(&book, &fp, "mint", inbound);
        assert_eq!(dialed, "192.168.1.6:42110");
        assert!(!dialed.contains("53622"));
        // Stale book IP after a DHCP move: the live inbound IP wins, but
        // the book's custom port is preserved (disconnect/reconnect must
        // re-arm both directions even when the LAN address changed).
        book.peers.push(Peer {
            name: "mint".into(),
            fingerprint_hex: fp.clone(),
            address: Some("192.168.1.7:42110".into()),
            kind: kvm_core::ClientKind::Desktop,
        });
        assert_eq!(
            dialable_peer_address(&book, &fp, "mint", inbound),
            "192.168.1.6:42110"
        );
        book.peers[0].address = Some("192.168.1.7:43110".into());
        assert_eq!(
            dialable_peer_address(&book, &fp, "mint", inbound),
            "192.168.1.6:43110"
        );
    }

    #[test]
    fn smooth_wheel_downgrade_keeps_sub_detent_debt() {
        use kvm_core::InputEvent;
        let mut debt = WheelDowngrade::default();
        // Smooth peers take events untouched.
        assert_eq!(
            outgoing_wheel_event(InputEvent::SmoothWheel { x: 18, y: -45 }, true, &mut debt),
            Some(InputEvent::SmoothWheel { x: 18, y: -45 })
        );
        // Older peers: sub-detent motion banks debt and sends nothing…
        assert_eq!(
            outgoing_wheel_event(InputEvent::SmoothWheel { x: 18, y: -45 }, false, &mut debt),
            None
        );
        // …until a whole detent exists (truncation toward zero: -90/120
        // total waits, -135/120 fires exactly one).
        assert_eq!(
            outgoing_wheel_event(InputEvent::SmoothWheel { x: 0, y: -45 }, false, &mut debt),
            None
        );
        assert_eq!(
            outgoing_wheel_event(InputEvent::SmoothWheel { x: 130, y: -45 }, false, &mut debt),
            Some(InputEvent::Wheel(WheelDelta { x: 1, y: -1 }))
        );
        // Non-wheel events always pass through.
        assert_eq!(
            outgoing_wheel_event(InputEvent::MouseMove { dx: 3, dy: 4 }, false, &mut debt),
            Some(InputEvent::MouseMove { dx: 3, dy: 4 })
        );
    }

    #[test]
    fn smooth_wheel_downgrade_reversal_nets_against_the_bank() {
        use kvm_core::InputEvent;
        let mut debt = WheelDowngrade::default();
        // Bank +100 down, then reverse with -10: net 90 sits waiting —
        // nothing lost to the turn, nothing eaten either.
        assert_eq!(
            outgoing_wheel_event(InputEvent::SmoothWheel { x: 0, y: 100 }, false, &mut debt),
            None
        );
        assert_eq!(
            outgoing_wheel_event(InputEvent::SmoothWheel { x: 0, y: -10 }, false, &mut debt),
            None
        );
        assert_eq!(debt.y, 90);
        // A zero axis never resets the other axis's bank: banking x while
        // a y bank sits untouched must preserve both.
        let mut debt2 = WheelDowngrade::default();
        assert_eq!(
            outgoing_wheel_event(InputEvent::SmoothWheel { x: 0, y: 100 }, false, &mut debt2),
            None
        );
        assert_eq!(
            outgoing_wheel_event(InputEvent::SmoothWheel { x: 50, y: 0 }, false, &mut debt2),
            None
        );
        assert_eq!((debt2.x, debt2.y), (50, 100));
    }

    #[test]
    fn reverse_scroll_negates_wheel_only() {
        use kvm_core::InputEvent;
        // Off: identity for every event kind.
        assert_eq!(
            apply_reverse_scroll(InputEvent::SmoothWheel { x: 10, y: -20 }, false),
            InputEvent::SmoothWheel { x: 10, y: -20 }
        );
        // On: smooth wheel negates on both axes (before downgrade debt, so
        // legacy peers and census sums see reversed direction consistently).
        assert_eq!(
            apply_reverse_scroll(InputEvent::SmoothWheel { x: 10, y: -20 }, true),
            InputEvent::SmoothWheel { x: -10, y: 20 }
        );
        // On: detent wheel negates too (legacy path).
        assert_eq!(
            apply_reverse_scroll(InputEvent::Wheel(WheelDelta { x: 1, y: -2 }), true),
            InputEvent::Wheel(WheelDelta { x: -1, y: 2 })
        );
        // On: everything else passes through — motion, keys, buttons, and
        // pinch gestures are never inverted (reverse scroll inverts the
        // wheel only, never zoom or pointer motion).
        let motion = InputEvent::MouseMove { dx: 5, dy: -7 };
        assert_eq!(apply_reverse_scroll(motion, true), motion);
        let pinch = InputEvent::Pinch { delta: 120 };
        assert_eq!(apply_reverse_scroll(pinch, true), pinch);
        assert_eq!(
            apply_reverse_scroll(InputEvent::PinchEnd, true),
            InputEvent::PinchEnd
        );
    }

    #[test]
    fn input_roles_are_enforced_in_both_directions() {
        assert!(mode_allows_incoming(Mode::Bidirectional));
        assert!(!mode_allows_incoming(Mode::ServerClient));
        assert!(mode_allows_incoming(Mode::ClientOnly));
        assert!(mode_allows_outgoing(Mode::Bidirectional));
        assert!(mode_allows_outgoing(Mode::ServerClient));
        assert!(!mode_allows_outgoing(Mode::ClientOnly));
    }

    #[test]
    fn geometry_remapping_preserves_inclusive_edges() {
        let source = ScreenGeometry {
            screen_id: 7,
            width: 1920,
            height: 1080,
        };
        let target = ScreenGeometry {
            screen_id: 7,
            width: 2560,
            height: 1440,
        };
        assert_eq!(remap_position(0, 0, Some(source), target), (0, 0));
        assert_eq!(
            remap_position(1919, 1079, Some(source), target),
            (2559, 1439)
        );
        assert_eq!(remap_position(960, 540, Some(source), target), (1280, 720));
    }

    #[test]
    fn geometry_remapping_keeps_legacy_handoffs_safe() {
        let target = ScreenGeometry {
            screen_id: 3,
            width: 1280,
            height: 720,
        };
        assert_eq!(remap_position(4000, 4000, None, target), (1279, 719));
        // Degenerate source geometry still clamps instead of dividing.
        assert_eq!(
            remap_position(
                4000,
                4000,
                Some(ScreenGeometry {
                    screen_id: 3,
                    width: 0,
                    height: 0,
                }),
                target,
            ),
            (1279, 719)
        );
    }

    #[test]
    fn geometry_remapping_ignores_cross_machine_screen_numbers() {
        // Screen ids are per-machine local numbers: the sender's id for
        // the peer screen never equals the receiver's id for itself, so
        // the mapping must scale by dimensions anyway. Comparing ids
        // forced the unscaled fallback — entry at the raw local pixel
        // instead of the proportional edge point.
        let source = ScreenGeometry {
            screen_id: 1,
            width: 1920,
            height: 1080,
        };
        let target = ScreenGeometry {
            screen_id: 2,
            width: 2560,
            height: 1440,
        };
        assert_eq!(
            remap_position(1919, 1079, Some(source), target),
            (2559, 1439)
        );
        assert_eq!(remap_position(960, 540, Some(source), target), (1280, 720));
    }

    #[test]
    fn receiver_entry_snaps_onto_the_edge() {
        // Sender inset landings (96px inside) rest ON the border pixel.
        assert_eq!(snap_entry_to_edge(96, 496, 1536, 960), (0, 496));
        assert_eq!(snap_entry_to_edge(1439, 365, 1536, 960), (1535, 365));
        assert_eq!(snap_entry_to_edge(700, 96, 1536, 960), (700, 0));
        assert_eq!(snap_entry_to_edge(700, 863, 1536, 960), (700, 959));
        // Only the nearest (crossing) axis snaps: a proportional
        // along-edge coordinate near a corner stays mapped.
        assert_eq!(snap_entry_to_edge(96, 40, 1536, 960), (0, 40));
        // Mid-screen points are untouched, as are degenerate screens.
        assert_eq!(snap_entry_to_edge(768, 480, 1536, 960), (768, 480));
        assert_eq!(snap_entry_to_edge(96, 496, 1, 1), (96, 496));
    }

    #[test]
    fn receiver_exit_rests_on_the_border() {
        assert_eq!(
            exit_border_point(kvm_core::Edge::Left, (0, 496), 1536, 960),
            (0, 496)
        );
        assert_eq!(
            exit_border_point(kvm_core::Edge::Right, (1535, 365), 1536, 960),
            (1535, 365)
        );
        assert_eq!(
            exit_border_point(kvm_core::Edge::Top, (700, 0), 1536, 960),
            (700, 0)
        );
        assert_eq!(
            exit_border_point(kvm_core::Edge::Bottom, (700, 959), 1536, 960),
            (700, 959)
        );
        // A fling that crosses from inside still rests on the edge.
        assert_eq!(
            exit_border_point(kvm_core::Edge::Right, (1500, 400), 1536, 960),
            (1535, 400)
        );
        assert_eq!(
            exit_border_point(kvm_core::Edge::Left, (5, 5), 1, 1),
            (5, 5)
        );
    }

    #[cfg(target_os = "windows")]
    #[test]
    fn windows_centre_park_residue_is_recognised() {
        // The park is the logical centre (768, 480 on 1536x960): exact
        // hits and sampler-warp residue within tolerance both count.
        assert!(cursor_at_screen_centre(768, 480, 1536, 960));
        assert!(cursor_at_screen_centre(780, 466, 1536, 960));
        // Genuine positions away from centre do not.
        assert!(!cursor_at_screen_centre(8, 480, 1536, 960));
        assert!(!cursor_at_screen_centre(768, 100, 1536, 960));
        assert!(!cursor_at_screen_centre(768, 480, 1, 960));
    }

    #[test]
    fn initial_clipboard_signature_cache_agrees_with_hash() {
        // Memoized signature must equal the direct hash for identical
        // content, and differ when content changes (even at a fresh
        // allocation, and even same-length different bytes).
        let a = ClipboardInitial {
            text: Some("hello crossing".into()),
            ..Default::default()
        };
        let direct = clipboard_initial_signature(&a);
        assert_eq!(clipboard_initial_signature_cached(&a), direct);
        // Second call hits the cache (same allocations): same value.
        assert_eq!(clipboard_initial_signature_cached(&a), direct);
        // Same length, different content, fresh allocation: value must
        // track the direct hash, never a stale cache hit.
        let b = ClipboardInitial {
            text: Some("hallo crossing".into()),
            ..Default::default()
        };
        assert_eq!(
            clipboard_initial_signature_cached(&b),
            clipboard_initial_signature(&b)
        );
        assert_ne!(direct, clipboard_initial_signature(&b));
        // Empty initial hashes stably too.
        let empty = ClipboardInitial::default();
        assert_eq!(
            clipboard_initial_signature_cached(&empty),
            clipboard_initial_signature(&empty)
        );
    }

    #[test]
    fn park_residue_matches_only_around_the_centre() {
        // is_park_residue is the adopt_local_truth predicate: tolerance
        // box around the REAL virtual-desktop centre.
        assert!(is_park_residue(768, 480, 768, 480));
        assert!(is_park_residue(752, 464, 768, 480));
        assert!(is_park_residue(784, 496, 768, 480));
        // Edge landings and roaming positions are never residue.
        assert!(!is_park_residue(8, 480, 768, 480));
        assert!(!is_park_residue(1527, 480, 768, 480));
        assert!(!is_park_residue(768, 951, 768, 480));
        // Just outside tolerance on either axis does not count.
        assert!(!is_park_residue(751, 480, 768, 480));
        assert!(!is_park_residue(768, 497, 768, 480));
    }

    #[cfg(target_os = "windows")]
    #[test]
    fn adopt_local_truth_refuses_park_residue_at_the_edge() {
        // The centre-leak regression: router just landed at an edge,
        // OS truth still reads the drive-park centre (helper glue won
        // the race). Adoption must refuse, or the landing is overwritten
        // with mid-screen in both live and saved positions.
        let Some((cx, cy)) = kvm_platform::capture::virtual_centre() else {
            return;
        };
        let layout = Layout::pair_default("me", "peer", &"ab".repeat(32));
        let mut router = EdgeRouter::new(layout).unwrap();
        let (w, h) = {
            let layout = router.layout();
            let screen = layout.screen(router.local_screen()).unwrap();
            (screen.width, screen.height)
        };
        let _ = router.set_local_cursor_position(8, h / 2);
        assert!(router.near_crossing_edge(64));
        let before = router.cursor_position();
        assert!(!adopt_local_truth(&mut router, cx, cy));
        assert_eq!(router.cursor_position(), before);
        // Genuine roaming adopts freely: from mid-screen the same centre
        // read is the user's own position, truth by construction.
        let _ = router.set_local_cursor_position(w / 2, h / 2);
        assert!(!router.near_crossing_edge(64));
        assert!(adopt_local_truth(&mut router, cx, cy));
        assert_eq!(router.cursor_position(), (cx, cy));
    }

    #[tokio::test]
    async fn receiver_input_session_slot_allows_one_live_controller() {
        let slot = Arc::new(tokio::sync::Semaphore::new(1));
        let first = slot.clone().try_acquire_owned().unwrap();
        assert!(slot.clone().try_acquire_owned().is_err());
        drop(first);
        assert!(slot.try_acquire_owned().is_ok());
    }

    #[test]
    fn lock_screen_requests_require_local_opt_in() {
        // Default config has `allow_lock_screen_control: true` so lock-screen
        // control works out of the box; explicit opt-out (`false`) downgrades
        // on Windows and rejects on non-Windows.
        assert!(validate_input_capability(&Config::default(), true).unwrap());
        let opted_out = Config {
            allow_lock_screen_control: false,
            ..Config::default()
        };
        // Downgrade, not rejection: a one-sided checkbox must never silently
        // kill reverse control of an ordinary desktop session.
        assert!(!validate_input_capability(&opted_out, true).unwrap());
        assert!(validate_input_capability(
            &Config {
                allow_lock_screen_control: true,
                ..Config::default()
            },
            true
        )
        .unwrap());
    }

    #[cfg(target_os = "windows")]
    #[test]
    fn ordinary_windows_sessions_do_not_require_lock_screen_opt_in() {
        assert!(validate_input_capability(&Config::default(), false).is_ok());
    }

    #[cfg(not(target_os = "windows"))]
    #[test]
    fn ordinary_non_windows_sessions_do_not_need_lock_screen_opt_in() {
        assert!(validate_input_capability(&Config::default(), false).is_ok());
    }
}
