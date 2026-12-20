//! Windows interactive-session bridge for the LocalSystem service.
//!
//! A service runs in Session 0 and must not try to inject input directly from
//! there. This module keeps the QUIC receiver in the service, then forwards
//! already-authorized events over an authenticated loopback pipe to SYSTEM
//! helpers created in the active console session. The helpers are placed on
//! the Winlogon and Default desktops so the same receiver can cover the
//! password prompt and the normal logged-in desktop.

use anyhow::{bail, Context, Result};
use kvm_core::InputEvent;
use kvm_platform::capture::CaptureBackend;
use kvm_platform::inject::Injector;
use serde::{Deserialize, Serialize};
use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::time::Duration;

const MAX_IPC_FRAME: usize = 64 * 1024;
const HELPER_CONNECT_TIMEOUT: Duration = Duration::from_secs(15);

#[derive(Debug, Serialize, Deserialize)]
enum HelperMessage {
    Input(InputEvent),
    /// Unicode text from an Android controller. `paste` chooses real
    /// keystrokes (false) or clipboard + Ctrl+V (true).
    TextInput {
        text: String,
        paste: bool,
    },
    ReleaseAll,
    WarpCursor {
        x: u32,
        y: u32,
    },
    /// Service-to-helper fallback-target announce: the dims of the screen
    /// this helper injects into (LOCAL logical pixels). The helper's
    /// accumulator integrates the same deltas as the daemon's tracked
    /// cursor in the same space, so a helper that cannot place absolutely
    /// still lands proportionally. Unknown to pre-absolute helpers, which
    /// drop the frame and stay relative.
    SetTargetSize {
        width: u32,
        height: u32,
    },
    /// Service-to-helper live motion placement: put the visible cursor at
    /// this LOCAL-logical point (inside `width`x`height`) with absolute
    /// SendInput. Absolute motion is acceleration-proof, so the receiver's
    /// visible cursor stays exactly on the daemon's tracked cursor instead
    /// of drifting with the pointer ballistics curve. Unknown to older
    /// helpers, which drop the frame; the service then falls back to
    /// relative Input for them (see WarpDone `absolute_placement`).
    PlaceAbsolute {
        x: u32,
        y: u32,
        width: u32,
        height: u32,
    },
    SetExclusive(bool),
    /// Capture-helper-to-sender reply: the SetExclusive above has been
    /// APPLIED in this process (suppression state actually flipped, not
    /// merely framed). Homecoming warps wait for the release ack before
    /// warping: without it, a warp issued against a still-exclusive
    /// helper is glued straight back to the drive park by the warp's own
    /// generated motion — and a fast readback can even verify "landed"
    /// before the glue fires. Unknown to older daemons (ignored) and
    /// older helpers never send it (warp falls back to retry+readback).
    ExclusiveDone {
        enabled: bool,
    },
    /// Sender-to-capture-helper request: the homecoming landing warp has
    /// completed; lift the shield hold NOW so the local arrow becomes
    /// visible at the landing edge instead of flashing at the park
    /// centre. Without it the helper's shield timer (600ms) is the only
    /// release — visible-delayed, or centre-visible if it lapses first.
    ShowCursor,
    /// Capture-helper-to-sender witness: an executed park warp in the
    /// helper (count + BLOCK_LOCAL captured AT warp execution + warp
    /// uptime). Relayed by the helper's command thread (polls even with
    /// no input flowing) so fast-fling centre relapses correlate
    /// against crossing records.
    ParkWarpCount {
        count: u64,
        block_local_at_warp: bool,
        warp_uptime_ms: u64,
    },
    /// Service-to-helper request: report this helper's own display dims
    /// (physical metrics + DPI-derived logical space). The service runs
    /// in Session 0 and cannot measure the interactive desktop itself —
    /// its session-0 "measured" 1024x768 fantasy is what silently
    /// disarmed absolute motion and clamped entry warps fleet-wide.
    /// Unknown to older helpers (dropped frame, fallback dims).
    TakePrimaryDims,
    /// Helper-to-service reply for TakePrimaryDims. Physical dims come
    /// from DPI-aware metrics; logical dims divide by the DPI scale
    /// (the daemon's coordinate space); dpi names the scale (96 = 100%).
    /// Zeros when the helper cannot measure (service falls back).
    PrimaryDims {
        phys_width: u32,
        phys_height: u32,
        logical_width: u32,
        logical_height: u32,
        dpi: u32,
    },
    /// Helper-to-service reply for WarpCursor: whether this helper
    /// actually moved the visible cursor. Without it a skipped warp
    /// (idle desktop) reads as success and entries land stale.
    WarpDone {
        placed: bool,
        detail: String,
        /// This helper understands PlaceAbsolute. Absent/false on older
        /// helpers, which keep the relative Input path (with the legacy
        /// SetTargetSize integration still armed).
        #[serde(default)]
        absolute_placement: bool,
    },
    /// Service-to-helper request at input-session teardown: report what
    /// happened to the Input messages since the last request. The
    /// helper's own logs never reach the service journal (stderr is a
    /// black hole for session-0-spawned children), so without this the
    /// service cannot tell injected-ok from SendInput-failed from
    /// gate-skipped — all three read identically green upstream.
    TakeReceipts,
    /// Helper-to-service reply for TakeReceipts. Counters reset on send,
    /// so each report covers exactly one session. Newer fields default
    /// so pre-absolute helpers still decode on a mixed fleet (their
    /// counts land in ok/failed/skipped, absolute stays zero).
    InputReceipt {
        ok: u64,
        failed: u64,
        skipped: u64,
        last_error: String,
        #[serde(default)]
        absolute: u64,
        #[serde(default)]
        relative: u64,
        #[serde(default)]
        version: String,
        #[serde(default)]
        absolute_detail: String,
    },
    /// Helper-to-consumer relay: cumulative count of peer-injected
    /// (ECHO_TAG) arrivals the helper's hooks observed while driving out.
    /// The auto-yield arbitration reads this in the router process; in
    /// the SYSTEM-helper sender path the hooks live in the helper, so the
    /// count is streamed home (see kvm_platform note_inbound_echo).
    /// Unknown to older consumers, which drop the frame.
    EchoCount(u64),
    /// Helper-to-consumer relay: the drive park point just published by
    /// the helper's guard teardown, consumed by the router's homecoming
    /// resync exactly like the in-process park hint. One-shot per drive.
    ParkHint {
        x: i32,
        y: i32,
    },
    /// Helper-to-consumer relay: the visible cursor position in LOCAL
    /// LOGICAL pixels, measured on this helper's own desktop just before
    /// the Input frame it precedes. The pre-login service controller
    /// seeds/truth-checks its edge router from it (Session-0 in-process
    /// reads are fantasy; the helper's desktop is the truth). Emitted
    /// only on change. Unknown to older consumers, which drop the frame.
    CursorPos {
        x: u32,
        y: u32,
    },
    /// Helper-to-consumer relay: backend channel census snapshot
    /// (hook keys/buttons/motion/wheel, raw motion/wheel, PTP scroll).
    /// Keeps the once-a-minute census journal truthful when capture runs
    /// in the helper instead of the router process.
    CaptureCensus {
        hook_key: u64,
        hook_button: u64,
        hook_move: u64,
        hook_wheel: u64,
        raw_move: u64,
        raw_wheel: u64,
        ptp_scroll: u64,
    },
    /// Service-to-input-helper: begin the OLE `DoDragDrop` loop for a
    /// staged bridge drag. Sent ONLY to the default-desktop helper
    /// (the one owning user input); winlogon helpers never see it.
    /// Unknown to older helpers (dropped frame, no drag loop).
    StartDragDrop {
        transfer_id: u64,
        paths: Vec<PathBuf>,
    },
    /// Service-to-capture-helper opt-in: relay CursorPos frames ahead
    /// of Input. Only the service controller (Session-0 greeter router)
    /// needs visible-cursor truth; the normal UI-child capture backend
    /// ignores CursorPos, so the relay stays off unless requested (the
    /// per-event GetCursorPos + extra IPC frame used to tax every
    /// Windows→peer motion event). Unknown to older helpers (ignored).
    EnableCursorPos {
        enabled: bool,
    },
    /// Service-to-input-helper: cancel the running loop (its next
    /// `QueryContinueDrag` poll returns DRAGDROP_S_CANCEL).
    CancelDragDrop {
        transfer_id: u64,
    },
    /// Service-to-input-helper: report the drag loop's state now
    /// (reaps a finished loop). Synchronous like TakeReceipts.
    TakeDragState,
    /// Helper-to-service reply for TakeDragState. `effect` is OLE's
    /// final/source DROPEFFECT (COPY=1 on a real drop). Fields default
    /// so older consumers ignore the frame safely.
    DragState {
        #[serde(default)]
        transfer_id: u64,
        #[serde(default)]
        running: bool,
        #[serde(default)]
        effect: i32,
        #[serde(default)]
        feedbacks: u64,
    },
}

/// Summed injection receipts across the helpers that answered. Helpers
/// that stay silent are pre-receipt builds: tolerated (the session
/// census notes them) so upgrades never hang on a mixed fleet.
#[derive(Debug, Default)]
pub struct InjectionReceipts {
    pub ok: u64,
    pub failed: u64,
    pub skipped: u64,
    pub answered: u64,
    pub last_error: String,
    pub absolute: u64,
    pub relative: u64,
    pub versions: Vec<String>,
    pub absolute_detail: String,
}

/// Idle offload window for pooled input helpers. Pooled helpers are
/// the fast-onload mechanism: a session that starts within the window
/// reuses warm helper processes and pays zero spawn latency. Past the
/// window the helpers are offloaded (streams shut down, helper
/// processes exit on EOF) so an idle machine does not carry ~4 extra
/// daemon processes forever — the next session simply spawns fresh.
const HELPER_IDLE_OFFLOAD: std::time::Duration = std::time::Duration::from_secs(120);

struct PooledInputProxy {
    pooled_at: std::time::Instant,
    proxy: ServiceInputProxy,
}

static POOLED_INPUT_PROXIES: std::sync::OnceLock<std::sync::Mutex<Vec<PooledInputProxy>>> =
    std::sync::OnceLock::new();

/// Whether the connected helpers understand `PlaceAbsolute` (reported in
/// their `WarpDone`). Sticky: helpers are spawned from this same
/// executable, so one positive answer describes the fleet. Legacy helpers
/// leave it false and the receiver keeps relative injection.
static HELPER_ABSOLUTE_PLACEMENT: std::sync::atomic::AtomicBool =
    std::sync::atomic::AtomicBool::new(false);

fn pooled_input_proxies() -> &'static std::sync::Mutex<Vec<PooledInputProxy>> {
    POOLED_INPUT_PROXIES.get_or_init(|| std::sync::Mutex::new(Vec::new()))
}

/// Shut down every pooled proxy older than HELPER_IDLE_OFFLOAD. Their
/// helper processes exit immediately on EOF (see Drop below), which
/// is the offload: resident set drops back to service + UI only.
fn evict_expired_pooled() -> usize {
    let now = std::time::Instant::now();
    let mut expired: Vec<PooledInputProxy> = Vec::new();
    if let Ok(mut guard) = pooled_input_proxies().lock() {
        let mut index = 0;
        while index < guard.len() {
            if now.duration_since(guard[index].pooled_at) >= HELPER_IDLE_OFFLOAD {
                expired.push(guard.remove(index));
            } else {
                index += 1;
            }
        }
    }
    let count = expired.len();
    for mut entry in expired {
        for stream in &entry.proxy.streams {
            let _ = stream.shutdown(std::net::Shutdown::Both);
        }
        entry.proxy.streams.clear();
    }
    if count > 0 {
        tracing::info!(
            offloaded = count,
            idle_secs = HELPER_IDLE_OFFLOAD.as_secs(),
            "idle offload: released pooled input helpers (fast onload re-spawns on demand)"
        );
    }
    count
}

/// Background reaper: evicts expired pooled helpers even when no new
/// session ever arrives to trigger the lazy eviction in create().
fn ensure_offload_reaper() {
    static REAPER: std::sync::Once = std::sync::Once::new();
    REAPER.call_once(|| {
        std::thread::spawn(|| loop {
            std::thread::sleep(std::time::Duration::from_secs(30));
            evict_expired_pooled();
        });
    });
}

/// Pre-warm the interactive input helpers at Windows service startup so the
/// first incoming `Hello` handshake pays zero process-creation latency.
pub fn prewarm_input_helpers(lock_screen_enabled: bool) {
    if let Ok(proxy) = ServiceInputProxy::create(lock_screen_enabled) {
        drop(proxy);
    }
}

/// The service-side fan-out connection to the interactive helpers.
pub struct ServiceInputProxy {
    streams: Vec<TcpStream>,
    /// Desktop name per stream, index-aligned with `streams`: fan-out
    /// drop warnings name the departed helper instead of a bare count.
    desktops: Vec<String>,
    session_id: u32,
}

impl ServiceInputProxy {
    pub fn create(lock_screen_enabled: bool) -> Result<Self> {
        // Lazy offload sweep: expired pooled helpers never get reused.
        evict_expired_pooled();
        if let Ok(mut guard) = pooled_input_proxies().lock() {
            while let Some(mut cached) = guard.pop().map(|entry| entry.proxy) {
                let has_winlogon = cached
                    .desktops
                    .iter()
                    .any(|d| d.eq_ignore_ascii_case("winsta0\\winlogon"));
                if (!lock_screen_enabled || has_winlogon)
                    && cached.ensure_session().is_ok()
                    && !cached.streams.is_empty()
                    && cached.release_all().is_ok()
                {
                    return Ok(cached);
                }
                for stream in &cached.streams {
                    let _ = stream.shutdown(std::net::Shutdown::Both);
                }
                cached.streams.clear();
            }
        }
        Self::spawn_fresh(lock_screen_enabled)
    }

    fn spawn_fresh(lock_screen_enabled: bool) -> Result<Self> {
        let listener =
            TcpListener::bind(("127.0.0.1", 0)).context("bind Windows helper loopback listener")?;
        let port = listener.local_addr()?.port();
        listener.set_nonblocking(true)?;

        let token = helper_token()?;
        let executable = std::env::current_exe().context("locate kvm-daemon executable")?;
        let session_id = active_console_session_id()?;
        let desktops: &[&str] = if lock_screen_enabled {
            &["winsta0\\winlogon", "winsta0\\default"]
        } else {
            &["winsta0\\default"]
        };
        for desktop in desktops {
            spawn_helper(&executable, port, &token, desktop, false)
                .with_context(|| format!("launch helper on {desktop}"))?;
        }

        let deadline = std::time::Instant::now() + HELPER_CONNECT_TIMEOUT;
        let mut streams = Vec::with_capacity(desktops.len());
        while streams.len() < desktops.len() {
            match listener.accept() {
                Ok((mut stream, address)) => {
                    stream.set_nonblocking(false)?;
                    stream.set_nodelay(true)?;
                    stream.set_read_timeout(Some(Duration::from_secs(5)))?;
                    // A backed-up helper must never wedge the input hot
                    // path: with no write timeout one stuck SendInput
                    // consumer turns every motion event into a multi-second
                    // block (the periodic input stall). One second still
                    // absorbs a scheduling hiccup; past it the helper is
                    // genuinely wedged, the write fails, fan_out drops that
                    // stream, and the drive continues on the healthy ones.
                    stream.set_write_timeout(Some(Duration::from_secs(1)))?;
                    let received =
                        read_ipc_frame(&mut stream).context("read helper authentication frame")?;
                    if received != token.as_bytes() {
                        bail!("rejected unauthenticated helper connection from {address}");
                    }
                    streams.push(stream);
                }
                Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                    if std::time::Instant::now() >= deadline {
                        bail!("interactive helper processes did not connect within 15 seconds");
                    }
                    std::thread::sleep(Duration::from_millis(25));
                }
                Err(error) => return Err(error).context("accept Windows helper connection"),
            }
        }

        tracing::info!(
            helpers = streams.len(),
            session_id,
            "Windows interactive input helpers connected"
        );
        Ok(Self {
            streams,
            desktops: desktops.iter().map(|name| name.to_string()).collect(),
            session_id,
        })
    }

    pub fn send(&mut self, event: InputEvent) -> Result<()> {
        self.ensure_session()?;
        let message = serde_json::to_vec(&HelperMessage::Input(event))?;
        fan_out(
            &mut self.streams,
            &mut self.desktops,
            "send event to Windows helper",
            &message,
        )
        .map(|_| ())
    }

    pub fn send_text(&mut self, text: &str, paste: bool) -> Result<()> {
        self.ensure_session()?;
        let message = serde_json::to_vec(&HelperMessage::TextInput {
            text: text.to_owned(),
            paste,
        })?;
        fan_out(
            &mut self.streams,
            &mut self.desktops,
            "send text to Windows helper",
            &message,
        )
        .map(|_| ())
    }

    pub fn ensure_session(&self) -> Result<()> {
        let current_session = active_console_session_id()?;
        if current_session != self.session_id {
            bail!(
                "active Windows session changed from {} to {}; reconnecting helpers",
                self.session_id,
                current_session
            );
        }
        Ok(())
    }

    pub fn release_all(&mut self) -> Result<()> {
        let message = serde_json::to_vec(&HelperMessage::ReleaseAll)?;
        fan_out(
            &mut self.streams,
            &mut self.desktops,
            "release input in Windows helper",
            &message,
        )
        .map(|_| ())
    }

    pub fn warp_cursor(&mut self, x: u32, y: u32) -> Result<()> {
        self.ensure_session()?;
        let message = serde_json::to_vec(&HelperMessage::WarpCursor { x, y })?;
        fan_out(
            &mut self.streams,
            &mut self.desktops,
            "warp cursor in Windows helper",
            &message,
        )?;
        collect_warp_acks(&mut self.streams, x, y)
    }

    /// Place live motion absolutely in the helpers (see
    /// `HelperMessage::PlaceAbsolute`). False when the helpers predate the
    /// message or the frame cannot be delivered; the caller then falls
    /// back to relative injection, which is exactly the old behavior.
    pub fn place_absolute(&mut self, x: u32, y: u32, width: u32, height: u32) -> bool {
        if !HELPER_ABSOLUTE_PLACEMENT.load(std::sync::atomic::Ordering::Acquire) {
            return false;
        }
        if self.ensure_session().is_err() {
            return false;
        }
        let Ok(message) = serde_json::to_vec(&HelperMessage::PlaceAbsolute {
            x,
            y,
            width,
            height,
        }) else {
            return false;
        };
        fan_out(
            &mut self.streams,
            &mut self.desktops,
            "place absolute motion in Windows helper",
            &message,
        )
        .is_ok()
    }

    /// Announce the drive target's dims so helpers can inject absolute
    /// (ballistics-proof) motion. Fire-and-forget: helpers without the
    /// message stay relative, and dead streams are already gone or going
    /// (the warp acks report them).
    pub fn set_target_size(&mut self, width: u32, height: u32) {
        let Ok(message) = serde_json::to_vec(&HelperMessage::SetTargetSize { width, height })
        else {
            return;
        };
        let _ = fan_out(
            &mut self.streams,
            &mut self.desktops,
            "announce drive target size to Windows helper",
            &message,
        );
    }

    /// Ask one helper round for its display dims (see TakePrimaryDims):
    /// first sane reply wins; silence keeps None (fallback dims). The
    /// reply is small and helpers answer from cached metrics, but the
    /// bound is 1s, not the receipts' 250ms: this runs at session start
    /// on a busy daemon, and a helper thread starved past 250ms used to
    /// drop the one sane answer and fall back to guessed geometry.
    pub fn primary_dims(&mut self) -> Option<(u32, u32, u32, u32, u32)> {
        let message = serde_json::to_vec(&HelperMessage::TakePrimaryDims).ok()?;
        let _ = fan_out(
            &mut self.streams,
            &mut self.desktops,
            "take primary dims from Windows helper",
            &message,
        );
        const DIMS_TIMEOUT: Duration = Duration::from_secs(1);
        const STREAM_TIMEOUT: Duration = Duration::from_secs(5);
        let mut dims = None;
        self.streams.retain_mut(|stream| {
            let _ = stream.set_read_timeout(Some(DIMS_TIMEOUT));
            let reply = read_ipc_frame(stream)
                .ok()
                .and_then(|frame| serde_json::from_slice::<HelperMessage>(&frame).ok());
            let _ = stream.set_read_timeout(Some(STREAM_TIMEOUT));
            if let Some(HelperMessage::PrimaryDims {
                phys_width,
                phys_height,
                logical_width,
                logical_height,
                dpi,
            }) = reply
            {
                if phys_width >= 2
                    && phys_height >= 2
                    && logical_width >= 2
                    && logical_height >= 2
                    && dims.is_none()
                {
                    dims = Some((phys_width, phys_height, logical_width, logical_height, dpi));
                }
            }
            true
        });
        dims
    }

    /// Index of the default-desktop helper stream (the only one that
    /// may run a DoDragDrop loop). None when no such helper is live.
    fn default_stream_index(&self) -> Option<usize> {
        self.desktops
            .iter()
            .position(|d| d.eq_ignore_ascii_case("winsta0\\default"))
    }

    /// Start the OLE drag loop in the default-desktop helper. True when
    /// the frame was delivered to a live helper stream.
    pub fn drag_start(&mut self, transfer_id: u64, paths: &[PathBuf]) -> bool {
        let Some(index) = self.default_stream_index() else {
            return false;
        };
        let Ok(message) = serde_json::to_vec(&HelperMessage::StartDragDrop {
            transfer_id,
            paths: paths.to_vec(),
        }) else {
            return false;
        };
        write_ipc_frame(&mut self.streams[index], &message).is_ok()
    }

    /// Cancel the helper's drag loop (fire-and-forget).
    pub fn drag_cancel(&mut self, transfer_id: u64) {
        let Some(index) = self.default_stream_index() else {
            return;
        };
        if let Ok(message) = serde_json::to_vec(&HelperMessage::CancelDragDrop { transfer_id }) {
            let _ = write_ipc_frame(&mut self.streams[index], &message);
        }
    }

    /// Poll the helper's drag state now: (transfer_id, running, effect,
    /// feedbacks). Synchronous request/reply on the default stream
    /// only, like the receipts/dims rounds; silent helpers (legacy or
    /// dead) yield None and the caller keeps its previous state.
    pub fn drag_take_state(&mut self) -> Option<(u64, bool, i32, u64)> {
        let index = self.default_stream_index()?;
        let message = serde_json::to_vec(&HelperMessage::TakeDragState).ok()?;
        write_ipc_frame(&mut self.streams[index], &message).ok()?;
        const POLL_TIMEOUT: Duration = Duration::from_millis(150);
        const STREAM_TIMEOUT: Duration = Duration::from_secs(5);
        let stream = &mut self.streams[index];
        let _ = stream.set_read_timeout(Some(POLL_TIMEOUT));
        let reply = read_ipc_frame(stream)
            .ok()
            .and_then(|frame| serde_json::from_slice::<HelperMessage>(&frame).ok());
        let _ = stream.set_read_timeout(Some(STREAM_TIMEOUT));
        match reply {
            Some(HelperMessage::DragState {
                transfer_id,
                running,
                effect,
                feedbacks,
            }) => Some((transfer_id, running, effect, feedbacks)),
            _ => None,
        }
    }

    /// Ask every helper what happened to its Input messages since the
    /// last request. Best-effort like everything here: dead streams drop
    /// with a named warning, silent streams count as legacy, and the
    /// summed taxpayer-visible numbers go into the session census.
    pub fn take_receipts(&mut self) -> InjectionReceipts {
        let message = serde_json::to_vec(&HelperMessage::TakeReceipts);
        let Ok(message) = message else {
            return InjectionReceipts::default();
        };
        let _ = fan_out(
            &mut self.streams,
            &mut self.desktops,
            "take input receipts from Windows helper",
            &message,
        );
        collect_receipts(&mut self.streams)
    }
}

/// Request/response over the helper command streams: every current
/// helper answers WarpCursor with WarpDone. Fails only when helpers
/// explicitly report the cursor was NOT placed, so the receiver logs a
/// truthful warning (and drives unplaced) instead of a fake success.
/// Silent streams are legacy pre-ack helpers: tolerated as Ok to stay
/// mixed-version compatible during upgrades. Each stream waits at most
/// 500ms; crossings are human-paced, so the stall is bounded and rare.
fn collect_warp_acks(streams: &mut Vec<TcpStream>, x: u32, y: u32) -> Result<()> {
    const ACK_TIMEOUT: Duration = Duration::from_millis(500);
    const STREAM_TIMEOUT: Duration = Duration::from_secs(5);
    let mut placed = false;
    let mut answered = false;
    let mut details: Vec<String> = Vec::new();
    streams.retain_mut(|stream| {
        let _ = stream.set_read_timeout(Some(ACK_TIMEOUT));
        let reply = read_ipc_frame(stream)
            .ok()
            .and_then(|frame| serde_json::from_slice::<HelperMessage>(&frame).ok());
        let _ = stream.set_read_timeout(Some(STREAM_TIMEOUT));
        match reply {
            Some(HelperMessage::WarpDone {
                placed: ok,
                detail,
                absolute_placement,
            }) => {
                answered = true;
                placed |= ok;
                if absolute_placement {
                    HELPER_ABSOLUTE_PLACEMENT.store(true, std::sync::atomic::Ordering::Release);
                }
                details.push(detail);
                true
            }
            _ => {
                details.push("no acknowledgement (legacy helper?)".to_owned());
                true
            }
        }
    });
    if placed || !answered {
        tracing::info!(x, y, placed, details = ?details, "Windows helper entry warp outcome");
        return Ok(());
    }
    bail!(
        "no Windows helper placed the entry warp at ({x}, {y}): {}",
        details.join("; ")
    );
}

/// Bounded receipt collection mirroring collect_warp_acks: every current
/// helper answers TakeReceipts with InputReceipt. Silent streams are
/// legacy pre-receipt helpers: tolerated, counted by absence (answered
/// < live streams at the call site if it cares).
fn collect_receipts(streams: &mut Vec<TcpStream>) -> InjectionReceipts {
    const RECEIPT_TIMEOUT: Duration = Duration::from_millis(250);
    const STREAM_TIMEOUT: Duration = Duration::from_secs(5);
    let mut receipts = InjectionReceipts::default();
    streams.retain_mut(|stream| {
        let _ = stream.set_read_timeout(Some(RECEIPT_TIMEOUT));
        let reply = read_ipc_frame(stream)
            .ok()
            .and_then(|frame| serde_json::from_slice::<HelperMessage>(&frame).ok());
        let _ = stream.set_read_timeout(Some(STREAM_TIMEOUT));
        match reply {
            Some(HelperMessage::InputReceipt {
                ok,
                failed,
                skipped,
                last_error,
                absolute,
                relative,
                version,
                absolute_detail,
            }) => {
                receipts.answered += 1;
                receipts.ok += ok;
                receipts.failed += failed;
                receipts.skipped += skipped;
                receipts.absolute += absolute;
                receipts.relative += relative;
                if !last_error.is_empty() {
                    receipts.last_error = last_error;
                }
                if !version.is_empty() && !receipts.versions.contains(&version) {
                    receipts.versions.push(version);
                }
                if !absolute_detail.is_empty() {
                    receipts.absolute_detail = absolute_detail;
                }
                true
            }
            _ => true,
        }
    });
    receipts
}
/// dropped, never fatal. The old fail-on-first-dead stream turned one
/// departed helper (e.g. the winlogon helper after a desktop switch)
/// into a dead input session even though the other helper was healthy.
/// Drops warn with the desktop name (streams/desktops stay
/// index-aligned): a helper dying mid-drive used to be invisible, and
/// its motion died with it while every counter upstream stayed green.
/// Returns the live helper count so the sender can name total blindness.
fn fan_out(
    streams: &mut Vec<TcpStream>,
    desktops: &mut Vec<String>,
    context: &str,
    payload: &[u8],
) -> Result<usize> {
    let mut dead = Vec::new();
    for (index, stream) in streams.iter_mut().enumerate() {
        if write_ipc_frame(stream, payload).is_err() {
            dead.push(index);
        }
    }
    for index in dead.iter().rev() {
        let name = desktops.get(*index).map(String::as_str).unwrap_or("?");
        tracing::warn!(
            desktop = name,
            context,
            "Windows helper stream failed; dropping it"
        );
        streams.remove(*index);
        if *index < desktops.len() {
            desktops.remove(*index);
        }
    }
    if streams.is_empty() {
        bail!("{context}: all Windows helpers are gone");
    }
    Ok(streams.len())
}

pub(crate) fn active_console_session_id() -> Result<u32> {
    use windows::Win32::System::RemoteDesktop::WTSGetActiveConsoleSessionId;

    let session_id = unsafe { WTSGetActiveConsoleSessionId() };
    if session_id == u32::MAX {
        bail!("there is no active Windows console session");
    }
    Ok(session_id)
}

impl Drop for ServiceInputProxy {
    fn drop(&mut self) {
        let released = self.release_all().is_ok();
        // Return healthy real-session helpers back to the pool (up to 2 so
        // overlapping verify + prewarm streams both reuse helpers without
        // respawning). Any excess or dead streams are shut down cleanly so
        // their helper processes exit immediately on EOF.
        if released
            && !self.streams.is_empty()
            && self.desktops.iter().any(|d| d.starts_with("winsta0\\"))
            && self.ensure_session().is_ok()
        {
            if let Ok(mut guard) = pooled_input_proxies().lock() {
                if guard.len() < 2 {
                    guard.push(PooledInputProxy {
                        pooled_at: std::time::Instant::now(),
                        proxy: ServiceInputProxy {
                            streams: std::mem::take(&mut self.streams),
                            desktops: std::mem::take(&mut self.desktops),
                            session_id: self.session_id,
                        },
                    });
                    drop(guard);
                    ensure_offload_reaper();
                    return;
                }
            }
        }
        for stream in &self.streams {
            let _ = stream.shutdown(std::net::Shutdown::Both);
        }
    }
}

/// Capture-side bridge used by the optional Windows service controller path.
/// The service owns the network connection while desktop-bound helpers own
/// the low-level hooks. Capture helpers report events upstream and accept only
/// the exclusive-capture control message; they never receive network input.
pub struct ServiceCaptureProxy {
    receiver: tokio::sync::mpsc::Receiver<ServiceCaptureEvent>,
    command_streams: Vec<TcpStream>,
    session_id: u32,
    stop: std::sync::Arc<std::sync::atomic::AtomicBool>,
    readers: Vec<std::thread::JoinHandle<()>>,
}

pub enum ServiceCaptureEvent {
    Input(InputEvent),
    /// Cumulative peer-echo count relayed by the capture helpers (see
    /// HelperMessage::EchoCount): the inbound-while-driving signal for
    /// consumers in THIS process, whose own hooks never see the tagged
    /// arrivals the helpers count.
    EchoCount(u64),
    /// Visible cursor truth (LOCAL logical px) from the owning helper,
    /// ahead of the Input frame it describes (see HelperMessage::CursorPos).
    CursorPos(u32, u32),
    HelpersClosed,
}

impl ServiceCaptureProxy {
    pub fn create(lock_screen_enabled: bool) -> Result<Self> {
        let listener =
            TcpListener::bind(("127.0.0.1", 0)).context("bind Windows capture-helper listener")?;
        let port = listener.local_addr()?.port();
        listener.set_nonblocking(true)?;

        let token = helper_token()?;
        let executable = std::env::current_exe().context("locate kvm-daemon executable")?;
        let session_id = active_console_session_id()?;
        let desktops: &[&str] = if lock_screen_enabled {
            &["winsta0\\winlogon", "winsta0\\default"]
        } else {
            &["winsta0\\default"]
        };
        for desktop in desktops {
            spawn_helper(&executable, port, &token, desktop, true)
                .with_context(|| format!("launch capture helper on {desktop}"))?;
        }

        let deadline = std::time::Instant::now() + HELPER_CONNECT_TIMEOUT;
        let (event_tx, event_rx) = tokio::sync::mpsc::channel(256);
        let stop = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let mut command_streams = Vec::with_capacity(desktops.len());
        let mut readers = Vec::with_capacity(desktops.len());
        // Every failure path tears down whatever already started: a helper
        // that connected must not be left running with its reader thread
        // spinning forever (it used to leak processes per retry).
        fn teardown_capture_helpers(
            stop: &std::sync::Arc<std::sync::atomic::AtomicBool>,
            readers: Vec<std::thread::JoinHandle<()>>,
            command_streams: Vec<std::net::TcpStream>,
        ) {
            stop.store(true, std::sync::atomic::Ordering::Release);
            use std::net::Shutdown;
            for stream in &command_streams {
                let _ = stream.shutdown(Shutdown::Both);
            }
            for reader in readers {
                let _ = reader.join();
            }
        }
        while command_streams.len() < desktops.len() {
            match listener.accept() {
                Ok((mut stream, address)) => {
                    stream.set_nodelay(true)?;
                    stream.set_read_timeout(Some(Duration::from_secs(5)))?;
                    // A wedged helper must never park the service/UI child
                    // in set_exclusive/warp while suppression is held.
                    stream.set_write_timeout(Some(Duration::from_secs(1)))?;
                    let received = read_ipc_frame(&mut stream)
                        .context("read capture helper authentication")?;
                    if received != token.as_bytes() {
                        teardown_capture_helpers(&stop, readers, command_streams);
                        bail!("rejected unauthenticated capture helper from {address}");
                    }
                    let mut reader = stream.try_clone()?;
                    reader.set_read_timeout(Some(Duration::from_millis(500)))?;
                    let reader_stop = stop.clone();
                    let reader_tx = event_tx.clone();
                    readers.push(std::thread::spawn(move || {
                        loop {
                            if reader_stop.load(std::sync::atomic::Ordering::Acquire) {
                                break;
                            }
                            match read_ipc_frame_optional(&mut reader) {
                                Ok(Some(frame)) => {
                                    // Input and the EchoCount relay surface
                                    // (in stream order, so a consumer can
                                    // apply echo growth before the native
                                    // event that follows it); ParkHint /
                                    // CaptureCensus relays are dropped here
                                    // — the service-controller consumer has
                                    // no park to resync and reads census
                                    // from its own counters. Unknown frames
                                    // from older helpers skip silently.
                                    let mapped =
                                        match serde_json::from_slice::<HelperMessage>(&frame) {
                                            Ok(HelperMessage::Input(event)) => {
                                                Some(ServiceCaptureEvent::Input(event))
                                            }
                                            Ok(HelperMessage::EchoCount(count)) => {
                                                Some(ServiceCaptureEvent::EchoCount(count))
                                            }
                                            Ok(HelperMessage::CursorPos { x, y }) => {
                                                Some(ServiceCaptureEvent::CursorPos(x, y))
                                            }
                                            _ => None,
                                        };
                                    let Some(mapped) = mapped else {
                                        continue;
                                    };
                                    if reader_tx.blocking_send(mapped).is_err() {
                                        break;
                                    }
                                }
                                Ok(None) => break,
                                Err(error)
                                    if matches!(
                                        error.kind(),
                                        std::io::ErrorKind::TimedOut
                                            | std::io::ErrorKind::WouldBlock
                                    ) => {}
                                Err(_) => break,
                            }
                        }
                        let _ = reader_tx.blocking_send(ServiceCaptureEvent::HelpersClosed);
                    }));
                    command_streams.push(stream);
                }
                Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                    if std::time::Instant::now() >= deadline {
                        teardown_capture_helpers(&stop, readers, command_streams);
                        bail!("Windows capture helper processes did not connect within 15 seconds");
                    }
                    std::thread::sleep(Duration::from_millis(25));
                }
                Err(error) => {
                    teardown_capture_helpers(&stop, readers, command_streams);
                    return Err(error).context("accept Windows capture helper");
                }
            }
        }
        drop(event_tx);
        // The service controller consumes CursorPos for greeter router
        // seeding; ask these helpers to relay it (throttled, and only
        // while not driving). Helpers that predate the request simply
        // ignore the unknown frame.
        if let Ok(message) = serde_json::to_vec(&HelperMessage::EnableCursorPos { enabled: true }) {
            for stream in &mut command_streams {
                let _ = write_ipc_frame(stream, &message);
            }
        }
        tracing::info!(
            helpers = command_streams.len(),
            session_id,
            "Windows interactive capture helpers connected"
        );
        Ok(Self {
            receiver: event_rx,
            command_streams,
            session_id,
            stop,
            readers,
        })
    }

    pub async fn recv(&mut self) -> Option<ServiceCaptureEvent> {
        self.receiver.recv().await
    }

    /// The helpers are bound to one interactive session. A console switch,
    /// fast-user switch, or RDP handoff must tear down this bridge so the
    /// outer controller loop can create helpers for the new session.
    pub fn session_changed(&self) -> bool {
        active_console_session_id()
            .map(|session_id| session_id != self.session_id)
            .unwrap_or(true)
    }

    /// Send one command frame to every live helper stream, pruning dead
    /// ones. Succeeds when at least one helper received the frame: a dead
    /// Winlogon helper must never prevent SetExclusive(false) from reaching
    /// the live Default helper (that left suppression armed locally after a
    /// secure-desktop helper exited).
    fn send_command(&mut self, payload: &[u8], context: &str) -> Result<usize> {
        let mut dead = Vec::new();
        let mut sent = 0usize;
        for (index, stream) in self.command_streams.iter_mut().enumerate() {
            match write_ipc_frame(stream, payload) {
                Ok(()) => sent += 1,
                Err(_) => dead.push(index),
            }
        }
        for index in dead.into_iter().rev() {
            tracing::warn!(
                context,
                "Windows capture helper command stream failed; dropping it"
            );
            self.command_streams.remove(index);
        }
        if sent == 0 {
            bail!("{context}: all Windows capture helpers are gone");
        }
        Ok(sent)
    }

    pub fn set_exclusive(&mut self, enabled: bool) -> Result<()> {
        let message = serde_json::to_vec(&HelperMessage::SetExclusive(enabled))?;
        self.send_command(&message, "set Windows capture exclusivity")
            .map(|_| ())
    }

    /// Warp the visible cursor on the helpers (LOCAL logical px).
    /// Fire-and-forget: the capture helper's command thread applies
    /// frames in stream order, so a SetExclusive(false) issued just
    /// before lands first and the warp cannot be glued back to the
    /// drive park. Best effort — a failed write only loses the landing,
    /// never the drive state.
    pub fn warp_cursor(&mut self, x: u32, y: u32) {
        if let Ok(message) = serde_json::to_vec(&HelperMessage::WarpCursor { x, y }) {
            let _ = self.send_command(&message, "warp Windows helper cursor");
        }
    }
}

impl Drop for ServiceCaptureProxy {
    fn drop(&mut self) {
        let _ = self.set_exclusive(false);
        self.stop.store(true, std::sync::atomic::Ordering::Release);
        use std::net::Shutdown;
        for stream in &self.command_streams {
            let _ = stream.shutdown(Shutdown::Both);
        }
        for reader in self.readers.drain(..) {
            let _ = reader.join();
        }
    }
}

/// Validate + spawn ONE SYSTEM capture helper on behalf of a local
/// control-pipe caller (see `ControlRequest::SpawnCaptureHelper`). Only
/// the interactive Default desktop is offered: the caller is a logged-in
/// session's router, and lock-screen capture keeps its existing
/// service-controller path. Validation rejects anything else before any
/// process is created. The helper authenticates back to the caller's
/// loopback listener with the caller-minted token, so a stolen spawn
/// slot streams to nobody but the token holder.
pub(crate) fn spawn_capture_helper_on_behalf(port: u16, token: &str, desktop: &str) -> Result<()> {
    validate_capture_spawn_request(port, token, desktop)?;
    let executable = std::env::current_exe().context("locate kvm-daemon executable")?;
    spawn_helper(&executable, port, token, desktop, true)
}

/// Pure request validation for `spawn_capture_helper_on_behalf` (unit-tested
/// without spawning anything).
fn validate_capture_spawn_request(port: u16, token: &str, desktop: &str) -> Result<()> {
    if port == 0 {
        bail!("capture helper port must be nonzero");
    }
    if token.len() != 64 || !token.bytes().all(|byte| byte.is_ascii_hexdigit()) {
        bail!("capture helper token must be 64 hexadecimal characters");
    }
    if !desktop.eq_ignore_ascii_case("winsta0\\default") {
        bail!("capture helper desktop must be winsta0\\default");
    }
    Ok(())
}

/// Sender-side capture backend streaming from a SYSTEM capture helper
/// (`--capture-helper`, spawned by the service — see
/// `spawn_capture_helper_on_behalf`).
///
/// Why this exists: the in-process `Win32Capture` runs at the caller's
/// integrity level. When a HIGHER-integrity window is foreground (an
/// elevated terminal, Task Manager), UIPI stops a medium process's
/// low-level hooks and RawInput sink from receiving input at all — the
/// cursor reaches the edge and nothing happens until a medium window is
/// focused. A SYSTEM helper (system integrity) observes input over
/// every window regardless of foreground integrity, so capturing there
/// removes foreground from the equation entirely.
///
/// Shape mirrors the in-process backend's contract: `next_event` polls
/// the shared exclusive flag (plus the force-release latch, so the
/// suppression watchdog disarms the helper within one poll) and syncs
/// transitions to the helper as SetExclusive frames; Input frames
/// arrive on a reader thread that also applies the EchoCount / ParkHint
/// / CaptureCensus relays to this process's platform statics, keeping
/// auto-yield, homecoming resync and the census journal truthful.
/// Dropping the backend closes the stream: the helper sees EOF,
/// releases suppression locally, and exits — no orphan hooks.
struct SystemCaptureBackend {
    rx: std::sync::mpsc::Receiver<InputEvent>,
    stream: TcpStream,
    sent_exclusive: Option<bool>,
    /// Exclusivity the helper has acknowledged APPLIED (ExclusiveDone
    /// frames, applied by the reader thread). See the trait method.
    applied_exclusive: std::sync::Arc<std::sync::atomic::AtomicBool>,
    /// Set by the sender after a homecoming warp; drained by next_event
    /// into a ShowCursor frame (see the trait method).
    show_requested: std::sync::Arc<std::sync::atomic::AtomicBool>,
    reader: Option<std::thread::JoinHandle<()>>,
}

impl SystemCaptureBackend {
    fn sync_exclusive(
        &mut self,
        effective: bool,
    ) -> std::result::Result<(), kvm_platform::PlatformError> {
        if self.sent_exclusive == Some(effective) {
            return Ok(());
        }
        let frame =
            serde_json::to_vec(&HelperMessage::SetExclusive(effective)).map_err(|error| {
                kvm_platform::PlatformError::Capture(format!(
                    "serialize capture exclusivity: {error}"
                ))
            })?;
        write_ipc_frame(&mut self.stream, &frame).map_err(|error| {
            kvm_platform::PlatformError::Capture(format!(
                "send capture exclusivity to SYSTEM helper: {error}"
            ))
        })?;
        self.sent_exclusive = Some(effective);
        Ok(())
    }
}

/// Effective suppression for the remote backend: the shared exclusive
/// flag gated by the force-release latch — the exact re-assert rule the
/// in-process capture loop applies (see Win32Capture::next_event).
fn effective_remote_exclusive(exclusive: &std::sync::atomic::AtomicBool) -> bool {
    use std::sync::atomic::Ordering;
    exclusive.load(Ordering::Acquire) && !kvm_platform::capture::suppression_force_released()
}

impl CaptureBackend for SystemCaptureBackend {
    fn next_event(
        &mut self,
        stop: &std::sync::atomic::AtomicBool,
        exclusive: &std::sync::atomic::AtomicBool,
        _release: &std::sync::atomic::AtomicBool,
    ) -> std::result::Result<InputEvent, kvm_platform::PlatformError> {
        use std::sync::atomic::Ordering;
        loop {
            if stop.load(Ordering::Acquire) {
                return Err(kvm_platform::PlatformError::Capture(
                    "capture stopped".into(),
                ));
            }
            self.sync_exclusive(effective_remote_exclusive(exclusive))?;
            // Homecoming show request (see show_cursor_flag): frame it
            // promptly — the capture thread loops every ≤5ms here, so the
            // helper lifts its shield within one poll of the landing warp.
            if self
                .show_requested
                .swap(false, std::sync::atomic::Ordering::AcqRel)
            {
                if let Ok(frame) = serde_json::to_vec(&HelperMessage::ShowCursor) {
                    let _ = write_ipc_frame(&mut self.stream, &frame);
                }
            }
            match self.rx.recv_timeout(Duration::from_millis(5)) {
                Ok(event) => return Ok(event),
                Err(std::sync::mpsc::RecvTimeoutError::Timeout) => continue,
                Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => {
                    return Err(kvm_platform::PlatformError::Capture(
                        "SYSTEM capture helper disconnected".into(),
                    ));
                }
            }
        }
    }

    fn set_exclusive(
        &mut self,
        enabled: bool,
    ) -> std::result::Result<(), kvm_platform::PlatformError> {
        let effective = enabled && !kvm_platform::capture::suppression_force_released();
        self.sync_exclusive(effective)
    }

    fn exclusive_applied_flag(&self) -> Option<std::sync::Arc<std::sync::atomic::AtomicBool>> {
        Some(self.applied_exclusive.clone())
    }

    fn show_cursor_flag(&self) -> Option<std::sync::Arc<std::sync::atomic::AtomicBool>> {
        Some(self.show_requested.clone())
    }
}

impl Drop for SystemCaptureBackend {
    fn drop(&mut self) {
        // Closing the stream is the helper's exit signal: its command
        // reader sees EOF, releases local suppression, and the hook
        // thread unhooks before the process ends.
        let _ = self.stream.shutdown(std::net::Shutdown::Both);
        if let Some(reader) = self.reader.take() {
            let _ = reader.join();
        }
    }
}

/// Create the SYSTEM-helper sender backend: bind a loopback listener,
/// ask the service over the control pipe to spawn the helper, accept
/// its authenticated connection, and start the frame reader. Every
/// failure is a plain error — the caller falls back to in-process
/// capture (portable installs without a SYSTEM service keep working,
/// with the UIPI limitation documented on the struct).
pub(crate) fn create_system_capture_backend(
) -> std::result::Result<Box<dyn CaptureBackend>, kvm_platform::PlatformError> {
    use kvm_platform::PlatformError;
    let fail = |message: String| PlatformError::Capture(message);
    if std::env::var("THEKVM_SYSTEM_CAPTURE").as_deref() == Ok("0") {
        return Err(fail(
            "SYSTEM capture disabled by THEKVM_SYSTEM_CAPTURE=0".into(),
        ));
    }
    let listener = TcpListener::bind(("127.0.0.1", 0))
        .map_err(|error| fail(format!("bind capture-helper listener: {error}")))?;
    listener
        .set_nonblocking(true)
        .map_err(|error| fail(format!("capture-helper listener nonblocking: {error}")))?;
    let port = listener
        .local_addr()
        .map_err(|error| fail(format!("capture-helper listener address: {error}")))?
        .port();
    let token = helper_token().map_err(|error| fail(format!("capture helper token: {error:#}")))?;
    let request = kvm_protocol::control::ControlRequest::SpawnCaptureHelper {
        port,
        token: token.clone(),
        desktop: "winsta0\\default".to_owned(),
    };
    request_system_capture_spawn(&request)?;
    // The helper dials back within moments of CreateProcessAsUser; 6s
    // covers a loaded service without parking capture startup on a
    // wedged spawn. On timeout the listener drops and the late helper
    // finds nobody home, then exits.
    let deadline = std::time::Instant::now() + Duration::from_secs(6);
    let mut stream = loop {
        match listener.accept() {
            Ok((stream, _address)) => break stream,
            Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                if std::time::Instant::now() >= deadline {
                    return Err(fail(
                        "SYSTEM capture helper did not connect within 6 seconds".into(),
                    ));
                }
                std::thread::sleep(Duration::from_millis(10));
            }
            Err(error) => {
                return Err(fail(format!("accept SYSTEM capture helper: {error}")));
            }
        }
    };
    drop(listener);
    stream
        .set_nodelay(true)
        .map_err(|error| fail(format!("capture helper nodelay: {error}")))?;
    stream
        .set_read_timeout(Some(Duration::from_secs(5)))
        .map_err(|error| fail(format!("capture helper read timeout: {error}")))?;
    let received = read_ipc_frame(&mut stream)
        .map_err(|error| fail(format!("read capture helper authentication: {error}")))?;
    if received != token.as_bytes() {
        return Err(fail("capture helper authentication mismatch".into()));
    }
    stream
        .set_read_timeout(Some(Duration::from_millis(500)))
        .map_err(|error| fail(format!("capture helper read timeout: {error}")))?;
    stream
        .set_write_timeout(Some(Duration::from_secs(1)))
        .map_err(|error| fail(format!("capture helper write timeout: {error}")))?;
    let mut reader_stream = stream
        .try_clone()
        .map_err(|error| fail(format!("clone capture helper stream: {error}")))?;
    let applied_exclusive = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
    let applied_reader = applied_exclusive.clone();
    let (tx, rx) = std::sync::mpsc::channel::<InputEvent>();
    let reader = std::thread::Builder::new()
        .name("thekvm-system-capture".into())
        .spawn(move || loop {
            match read_ipc_frame_optional(&mut reader_stream) {
                Ok(Some(frame)) => match serde_json::from_slice::<HelperMessage>(&frame) {
                    Ok(HelperMessage::Input(event)) => {
                        if tx.send(event).is_err() {
                            break;
                        }
                    }
                    Ok(HelperMessage::EchoCount(count)) => {
                        kvm_platform::capture::note_inbound_echo(count);
                    }
                    Ok(HelperMessage::ExclusiveDone { enabled }) => {
                        applied_reader.store(enabled, std::sync::atomic::Ordering::Release);
                    }
                    Ok(HelperMessage::ParkWarpCount {
                        count,
                        block_local_at_warp,
                        warp_uptime_ms,
                    }) => {
                        kvm_platform::capture::note_helper_park_warps(
                            count,
                            block_local_at_warp,
                            warp_uptime_ms,
                        );
                    }
                    Ok(HelperMessage::ParkHint { x, y }) => {
                        kvm_platform::capture::note_park_hint((x, y));
                    }
                    Ok(HelperMessage::CaptureCensus {
                        hook_key,
                        hook_button,
                        hook_move,
                        hook_wheel,
                        raw_move,
                        raw_wheel,
                        ptp_scroll,
                    }) => {
                        kvm_platform::capture::note_backend_census((
                            hook_key,
                            hook_button,
                            hook_move,
                            hook_wheel,
                            raw_move,
                            raw_wheel,
                            ptp_scroll,
                        ));
                    }
                    Ok(_) => {}
                    Err(_) => continue,
                },
                Ok(None) => break,
                Err(error)
                    if matches!(
                        error.kind(),
                        std::io::ErrorKind::TimedOut | std::io::ErrorKind::WouldBlock
                    ) => {}
                Err(_) => break,
            }
        })
        .map_err(|error| fail(format!("spawn capture reader thread: {error}")))?;
    tracing::info!("sender capture via SYSTEM helper connected");
    Ok(Box::new(SystemCaptureBackend {
        rx,
        stream,
        sent_exclusive: None,
        applied_exclusive,
        show_requested: std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false)),
        reader: Some(reader),
    }))
}

/// Synchronous control-pipe client for one SpawnCaptureHelper round
/// trip. The pipe open + read run on a short-lived thread behind a 4s
/// recv timeout (a wedged service must cost a fallback, never a parked
/// capture startup); an abandoned thread finishes on its own when the
/// service answers or the pipe breaks.
fn request_system_capture_spawn(
    request: &kvm_protocol::control::ControlRequest,
) -> std::result::Result<(), kvm_platform::PlatformError> {
    use kvm_protocol::control::{ControlResponse, MAX_CONTROL_FRAME_SIZE};
    use std::io::{Read, Write};
    let fail = |message: String| kvm_platform::PlatformError::Capture(message);
    let payload = serde_json::to_vec(request)
        .map_err(|error| fail(format!("serialize capture spawn request: {error}")))?;
    let pipe = kvm_protocol::control::windows_control_pipe();
    let (tx, rx) = std::sync::mpsc::channel::<std::io::Result<bool>>();
    std::thread::Builder::new()
        .name("thekvm-capture-spawn".into())
        .spawn(move || {
            let result = (|| -> std::io::Result<bool> {
                let mut file = std::fs::OpenOptions::new()
                    .read(true)
                    .write(true)
                    .open(&pipe)?;
                let mut frame = Vec::with_capacity(payload.len() + 4);
                frame.extend_from_slice(&(payload.len() as u32).to_be_bytes());
                frame.extend_from_slice(&payload);
                file.write_all(&frame)?;
                file.flush()?;
                let mut header = [0u8; 4];
                file.read_exact(&mut header)?;
                let len = u32::from_be_bytes(header) as usize;
                if len == 0 || len > MAX_CONTROL_FRAME_SIZE {
                    return Err(std::io::Error::new(
                        std::io::ErrorKind::InvalidData,
                        "control response frame out of bounds",
                    ));
                }
                let mut body = vec![0u8; len];
                file.read_exact(&mut body)?;
                let response: ControlResponse = serde_json::from_slice(&body)
                    .map_err(|error| std::io::Error::new(std::io::ErrorKind::InvalidData, error))?;
                Ok(matches!(response, ControlResponse::Applied { .. }))
            })();
            let _ = tx.send(result);
        })
        .map_err(|error| fail(format!("spawn capture-spawn request thread: {error}")))?;
    match rx.recv_timeout(Duration::from_secs(4)) {
        Ok(Ok(true)) => Ok(()),
        Ok(Ok(false)) => Err(fail(
            "daemon refused the SYSTEM capture helper spawn".into(),
        )),
        Ok(Err(error)) => Err(fail(format!(
            "SYSTEM capture helper spawn request failed: {error}"
        ))),
        Err(_) => Err(fail("SYSTEM capture helper spawn request timed out".into())),
    }
}

/// Per-helper injection receipts: what happened to Input messages since
/// the last TakeReceipts. Single-threaded use (the helper loop is
/// sequential), but statics must be Sync: plain atomics plus one short
/// mutex for the latest error text (bounded, replaced not appended).
struct HelperReceipts {
    ok: std::sync::atomic::AtomicU64,
    failed: std::sync::atomic::AtomicU64,
    skipped: std::sync::atomic::AtomicU64,
    absolute: std::sync::atomic::AtomicU64,
    relative: std::sync::atomic::AtomicU64,
    last_error: std::sync::Mutex<String>,
}

static RECEIPTS: HelperReceipts = HelperReceipts {
    ok: std::sync::atomic::AtomicU64::new(0),
    failed: std::sync::atomic::AtomicU64::new(0),
    skipped: std::sync::atomic::AtomicU64::new(0),
    absolute: std::sync::atomic::AtomicU64::new(0),
    relative: std::sync::atomic::AtomicU64::new(0),
    last_error: std::sync::Mutex::new(String::new()),
};

/// Consecutive SendInput failures without one success. A transient blip
/// resets on the next ok; a sustained run means the injector is dead
/// (revoked seat, lost desktop rights) while SetCursorPos warps keep the
/// cursor gliding - the moves-but-wont-click split with green upstream
/// counters. The helper exits loudly past the bound so the session tears
/// down and re-dials instead of sitting half-dead forever.
static CONSECUTIVE_FAILURES: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

/// Bound for CONSECUTIVE_FAILURES: 50 straight failures is never a blip.
const CONSECUTIVE_FAILURE_BOUND: u64 = 50;

impl HelperReceipts {
    fn ok(&self) -> u64 {
        self.ok.load(std::sync::atomic::Ordering::Relaxed)
    }
    fn failed(&self) -> u64 {
        self.failed.load(std::sync::atomic::Ordering::Relaxed)
    }
    fn skipped(&self) -> u64 {
        self.skipped.load(std::sync::atomic::Ordering::Relaxed)
    }
    fn absolute(&self) -> u64 {
        self.absolute.load(std::sync::atomic::Ordering::Relaxed)
    }
    fn relative(&self) -> u64 {
        self.relative.load(std::sync::atomic::Ordering::Relaxed)
    }
    fn take_last_error(&self) -> String {
        self.last_error
            .lock()
            .map(|guard| guard.clone())
            .unwrap_or_default()
    }
    fn reset(&self) {
        CONSECUTIVE_FAILURES.store(0, std::sync::atomic::Ordering::Relaxed);
        self.ok.store(0, std::sync::atomic::Ordering::Relaxed);
        self.failed.store(0, std::sync::atomic::Ordering::Relaxed);
        self.skipped.store(0, std::sync::atomic::Ordering::Relaxed);
        self.absolute.store(0, std::sync::atomic::Ordering::Relaxed);
        self.relative.store(0, std::sync::atomic::Ordering::Relaxed);
        if let Ok(mut guard) = self.last_error.lock() {
            guard.clear();
        }
    }
}

fn receipt_ok() {
    RECEIPTS
        .ok
        .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    CONSECUTIVE_FAILURES.store(0, std::sync::atomic::Ordering::Relaxed);
}

fn receipt_failed(error: String) {
    RECEIPTS
        .failed
        .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    CONSECUTIVE_FAILURES.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    if let Ok(mut guard) = RECEIPTS.last_error.lock() {
        guard.clear();
        guard.push_str(&error.chars().take(256).collect::<String>());
    }
}

fn receipt_skipped() {
    RECEIPTS
        .skipped
        .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
}

fn receipt_absolute() {
    RECEIPTS
        .absolute
        .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
}

fn receipt_relative() {
    RECEIPTS
        .relative
        .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
}

/// Entry point used by the same executable when SCM starts an interactive
/// helper. The arguments are private service-to-helper IPC credentials.
pub fn run_helper(port: u16, token: &str, desktop: &str) -> Result<()> {
    if !matches!(desktop, "winsta0\\winlogon" | "winsta0\\default") {
        bail!("unsupported helper desktop");
    }
    claim_physical_pixels();

    attach_to_desktop(desktop).context("attach helper thread to target desktop")?;

    let mut stream = TcpStream::connect(("127.0.0.1", port))
        .context("connect to Windows service helper bridge")?;
    stream.set_nodelay(true)?;
    write_ipc_frame(&mut stream, token.as_bytes()).context("authenticate helper")?;

    let injector = Injector::create().context("create helper input injector")?;
    tracing::info!(desktop, "Windows interactive helper started");
    // Drag-bridge OLE loop (phase 2c: the loop lives HERE, on the
    // interactive desktop, never in the Session-0 service). Reaped
    // lazily by TakeDragState polls; a finished loop's verdict is
    // held in `drag_done` until the service reads it.
    let mut drag_loop: Option<(u64, kvm_platform::ole_drop::DragLoop)> = None;
    let mut drag_done: Option<(u64, i32, u64)> = None;
    loop {
        let frame = match read_ipc_frame_optional(&mut stream) {
            Ok(Some(frame)) => frame,
            Ok(None) => {
                injector.release_all()?;
                return Ok(());
            }
            Err(error)
                if matches!(
                    error.kind(),
                    std::io::ErrorKind::TimedOut
                        | std::io::ErrorKind::WouldBlock
                        | std::io::ErrorKind::Interrupted
                ) =>
            {
                continue;
            }
            Err(error) => {
                tracing::info!(%error, "helper bridge closed; exiting helper");
                let _ = injector.release_all();
                return Ok(());
            }
        };
        let message: HelperMessage = match serde_json::from_slice(&frame) {
            Ok(message) => message,
            Err(error) => {
                tracing::warn!(%error, bytes = frame.len(), "helper dropping undecodable frame; continuing");
                continue;
            }
        };
        match message {
            HelperMessage::TextInput { text, paste } => match current_desktop_is_input() {
                Ok(true) => match injector.send_text(&text, paste, None) {
                    Ok(()) => receipt_ok(),
                    Err(error) => {
                        tracing::warn!(%error, "helper text injection failed");
                        receipt_failed(error.to_string());
                    }
                },
                Ok(false) => {
                    let _ = injector.release_all();
                }
                Err(error) => {
                    tracing::warn!(%error, "helper desktop check failed on text");
                    receipt_failed(error.to_string());
                }
            },
            HelperMessage::Input(event) => {
                // Both helpers stay alive so a desktop transition does not
                // require tearing down the QUIC session. SendInput is a
                // process-global input path, however, so only the helper
                // whose desktop currently owns input may inject. The other
                // helper releases any state it previously held and waits.
                match current_desktop_is_input() {
                    Ok(true) => {
                        // Never die on one bad injection: a transient
                        // SendInput failure used to exit the whole helper,
                        // and every later motion vanished silently into the
                        // dropped pipe while the session looked alive. The
                        // failure itself now logs with its cause, and every
                        // outcome feeds the receipts the service collects
                        // at session teardown (the only channel whose
                        // contents provably reach the journal).
                        match injector.send(event) {
                            Ok(()) => {
                                receipt_ok();
                                // Absolute vs relative is decided inside
                                // the injector per event (see
                                // Win32Injector::motion_input): count the
                                // mode so the journal proves which path
                                // carried the drive.
                                if matches!(event, InputEvent::MouseMove { .. }) {
                                    if injector.last_motion_absolute() {
                                        receipt_absolute();
                                    } else {
                                        receipt_relative();
                                    }
                                }
                            }
                            Err(error) => {
                                tracing::warn!(%error, "helper input injection failed; continuing");
                                receipt_failed(error.to_string());
                                if CONSECUTIVE_FAILURES.load(std::sync::atomic::Ordering::Relaxed)
                                    >= CONSECUTIVE_FAILURE_BOUND
                                {
                                    anyhow::bail!(
                                        "helper injector dead: consecutive SendInput failures; tearing down so the session re-dials"
                                    );
                                }
                            }
                        }
                    }
                    Ok(false) => {
                        receipt_skipped();
                        injector.release_all()?;
                    }
                    Err(error) => {
                        // Desktop transitions can briefly make the user
                        // object query unavailable. Keep the helper alive,
                        // but fail safe by releasing anything it believes it
                        // owns instead of injecting into an unknown desktop.
                        tracing::debug!(%error, "cannot identify active Windows input desktop");
                        receipt_skipped();
                        injector.release_all()?;
                    }
                }
            }
            HelperMessage::TakeReceipts => {
                let reply = serde_json::to_vec(&HelperMessage::InputReceipt {
                    ok: RECEIPTS.ok(),
                    failed: RECEIPTS.failed(),
                    skipped: RECEIPTS.skipped(),
                    last_error: RECEIPTS.take_last_error(),
                    absolute: RECEIPTS.absolute(),
                    relative: RECEIPTS.relative(),
                    version: env!("CARGO_PKG_VERSION").to_owned(),
                    absolute_detail: injector.absolute_detail(),
                });
                // Take-then-reset keeps each report to exactly one session.
                // Reset even if the reply itself fails: a stale count in
                // the next session is worse than a lost one.
                RECEIPTS.reset();
                if let Ok(reply) = reply {
                    let _ = write_ipc_frame(&mut stream, &reply);
                }
            }
            HelperMessage::ReleaseAll => {
                // A parked/ended drive must not strand a modal OLE
                // loop: ask it to cancel at its next poll (the button
                // release below also ends it via OLE's own tracking).
                if let Some((_, handle)) = &drag_loop {
                    handle.request_cancel();
                }
                injector.release_all()?
            }
            HelperMessage::StartDragDrop { transfer_id, paths } => {
                // Only the desktop owning input may present the drag;
                // the service routes here only, so a mismatch means a
                // desktop switch raced us: log and drop rather than
                // modal-dragging on the wrong desktop.
                match current_desktop_is_input() {
                    Ok(true) => {
                        if let Some((_, old)) = drag_loop.take() {
                            old.request_cancel();
                        }
                        drag_done = None;
                        drag_loop = Some((
                            transfer_id,
                            kvm_platform::ole_drop::spawn_do_drag_drop(paths),
                        ));
                        tracing::info!(transfer_id, "drag bridge: DoDragDrop loop started in helper");
                    }
                    other => {
                        tracing::debug!(
                            transfer_id,
                            owns_input = ?other,
                            "drag bridge: StartDragDrop ignored (desktop does not own input)"
                        );
                    }
                }
            }
            HelperMessage::CancelDragDrop { transfer_id } => {
                if let Some((id, handle)) = &drag_loop {
                    if *id == transfer_id {
                        handle.request_cancel();
                    }
                }
            }
            HelperMessage::TakeDragState => {
                if let Some((_, handle)) = &drag_loop {
                    if handle.is_finished() {
                        let snapshot = handle.source_snapshot();
                        let (id, handle) = drag_loop.take().expect("checked above");
                        let effect = handle.join();
                        drag_done = Some((id, effect, snapshot.feedbacks));
                    }
                }
                let state = if let Some((id, handle)) = &drag_loop {
                    let snapshot = handle.source_snapshot();
                    HelperMessage::DragState {
                        transfer_id: *id,
                        running: true,
                        effect: snapshot.effect as i32,
                        feedbacks: snapshot.feedbacks,
                    }
                } else if let Some((id, effect, feedbacks)) = drag_done {
                    HelperMessage::DragState {
                        transfer_id: id,
                        running: false,
                        effect,
                        feedbacks,
                    }
                } else {
                    HelperMessage::DragState {
                        transfer_id: 0,
                        running: false,
                        effect: 0,
                        feedbacks: 0,
                    }
                };
                if let Ok(reply) = serde_json::to_vec(&state) {
                    let _ = write_ipc_frame(&mut stream, &reply);
                }
            }
            HelperMessage::SetTargetSize { width, height } => {
                injector.set_absolute_target(width, height);
            }
            HelperMessage::TakePrimaryDims => {
                // The service (Session 0) cannot measure the interactive
                // desktop: answer from DPI-aware metrics + DPI scale so
                // the daemon maps warps and entries in truthful logical
                // pixels instead of its 1024x768 fantasy.
                let (phys_width, phys_height) =
                    kvm_platform::inject::display_physical_dims().unwrap_or((0, 0));
                let (logical_width, logical_height) =
                    kvm_platform::inject::display_logical_dims().unwrap_or((0, 0));
                let reply = serde_json::to_vec(&HelperMessage::PrimaryDims {
                    phys_width,
                    phys_height,
                    logical_width,
                    logical_height,
                    dpi: kvm_platform::inject::display_dpi(),
                });
                if let Ok(reply) = reply {
                    let _ = write_ipc_frame(&mut stream, &reply);
                }
            }
            HelperMessage::WarpCursor { x, y } => {
                // Only the desktop that currently owns input may move the
                // visible cursor. The idle helper (typically winlogon)
                // must REPORT its skip — a silent success here logs fake
                // placement upstream and entries land stale. A failed
                // SetCursorPos must not kill this helper either: the old
                // `?` ended the whole inbound session over one bad warp.
                // Placement is read back, not assumed: SetCursorPos can
                // report success while the cursor stays put.
                let (placed, detail) = match current_desktop_is_input() {
                    Ok(true) => match warp_cursor(x, y) {
                        Ok(()) => {
                            // Re-anchor the absolute accumulator to the
                            // entry both sides integrate from: without
                            // this the first absolute event jumps from a
                            // stale position.
                            injector.note_warp(x, y);
                            let expected = warp_readback_expectation(x, y);
                            match kvm_platform::capture::current_cursor_position() {
                                Ok(Some(actual))
                                    if (actual.0 as i32 - expected.0 as i32).abs() <= 2
                                        && (actual.1 as i32 - expected.1 as i32).abs() <= 2 =>
                                {
                                    (true, format!("warped on {desktop}"))
                                }
                                Ok(actual) => (
                                    false,
                                    format!("warp unverified on {desktop}: cursor at {actual:?}"),
                                ),
                                Err(error) => (
                                    false,
                                    format!("warp read-back failed on {desktop}: {error:?}"),
                                ),
                            }
                        }
                        Err(error) => (
                            false,
                            format!("SetCursorPos failed on {desktop}: {error:#}"),
                        ),
                    },
                    Ok(false) => (false, format!("skipped: {desktop} does not own input")),
                    Err(error) => (
                        false,
                        format!("cannot identify active Windows input desktop: {error:#}"),
                    ),
                };
                if let Ok(reply) = serde_json::to_vec(&HelperMessage::WarpDone {
                    placed,
                    detail,
                    absolute_placement: injector.absolute_placement_supported(),
                }) {
                    // Fire-and-forget: if the service is gone the next
                    // read ends this helper anyway.
                    let _ = write_ipc_frame(&mut stream, &reply);
                }
            }
            // Live absolute placement: put the visible cursor exactly where
            // the daemon tracks it. Absolute SendInput is immune to pointer
            // acceleration, so the receiver can never drift from the
            // tracked cursor. The desktop gate is the same one WarpCursor
            // uses: an idle helper must not steal the cursor from the
            // desktop that owns input.
            HelperMessage::PlaceAbsolute {
                x,
                y,
                width,
                height,
            } => {
                let placed = matches!(current_desktop_is_input(), Ok(true))
                    && injector.place_absolute(x, y, width, height);
                if placed {
                    receipt_absolute();
                } else {
                    receipt_skipped();
                }
            }
            // Service-to-helper only in reverse: never arrives here.
            HelperMessage::WarpDone { .. }
            | HelperMessage::ExclusiveDone { .. }
            | HelperMessage::ShowCursor
            | HelperMessage::ParkWarpCount { .. }
            | HelperMessage::InputReceipt { .. }
            | HelperMessage::PrimaryDims { .. }
            | HelperMessage::DragState { .. }
            | HelperMessage::EchoCount(_)
            | HelperMessage::ParkHint { .. }
            | HelperMessage::CaptureCensus { .. } => {}
            HelperMessage::SetExclusive(_) => {}
            HelperMessage::CursorPos { .. } => {}
            HelperMessage::EnableCursorPos { .. } => {}
        }
    }
}

/// Read physical (not DPI-scaled) metrics in this helper. A DPI-unaware
/// process reads SCALED GetSystemMetrics on zoomed displays, which can
/// never equal the drive target and silently pins motion to relative —
/// while cursor/hook APIs stay physical either way, so awareness
/// changes nothing else. Fail-open: without it the eligibility check
/// simply falls back to relative, today's behavior.
#[cfg(target_os = "windows")]
fn claim_physical_pixels() {
    use windows::Win32::UI::HiDpi::{
        SetProcessDpiAwarenessContext, DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2,
    };
    if let Err(error) =
        unsafe { SetProcessDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2) }
    {
        tracing::debug!(?error, "DPI awareness unavailable; metrics may be scaled");
    }
}

/// Whether a mid-drive flip of the system input desktop must release
/// suppression for native local control. Pure for tests.
///
/// `owner_at_drive_start` is whether THIS helper's desktop owned input
/// when suppression began (None = no drive in progress). The release
/// fires when ownership flips away from that start state: a drive that
/// started on the logged-in desktop releases when a secure desktop
/// (lock/UAC/shutdown page) takes input, and a greeter drive releases
/// when the logged-in desktop takes input back (the login handoff). A
/// drive whose desktop never flips is untouched — in particular a
/// greeter drive keeps working at the greeter, exactly like the normal
/// desktop.
fn secure_takeover_releases(
    exclusive: bool,
    owner_at_drive_start: Option<bool>,
    was_input_owner: bool,
    owns_now: bool,
) -> bool {
    exclusive
        && owner_at_drive_start.is_some()
        && was_input_owner != owns_now
        && Some(owns_now) != owner_at_drive_start
}

/// Entry point for a SYSTEM helper that captures the active desktop and sends
/// events to the service. The service can toggle local suppression over the
/// same authenticated loopback connection.
pub fn run_capture_helper(port: u16, token: &str, desktop: &str) -> Result<()> {
    if !matches!(desktop, "winsta0\\winlogon" | "winsta0\\default") {
        bail!("unsupported capture helper desktop");
    }

    attach_to_desktop(desktop).context("attach capture helper to target desktop")?;
    let mut stream = TcpStream::connect(("127.0.0.1", port))
        .context("connect to Windows service capture bridge")?;
    stream.set_nodelay(true)?;
    // Bounded writes (the freeze fix): a wedged service task stops
    // draining this pipe, and an unbounded write would park the helper
    // here forever with the hooks swallowing — local input dead until a
    // touchscreen Disconnect. 5s, then the loop below releases
    // suppression locally and keeps retrying.
    stream.set_write_timeout(Some(Duration::from_secs(5)))?;
    write_ipc_frame(&mut stream, token.as_bytes()).context("authenticate capture helper")?;

    let mut command_stream = stream.try_clone()?;
    command_stream.set_read_timeout(Some(Duration::from_millis(500)))?;
    // All writes on this socket are serialised through one mutex: the
    // capture loop writes Input/relay frames while the command thread
    // now writes ExclusiveDone acknowledgements on the same connection.
    let write_stream = std::sync::Arc::new(std::sync::Mutex::new(stream.try_clone()?));
    let ack_stream = write_stream.clone();
    let stop = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
    let exclusive = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
    let cursor_pos_enabled = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
    let release = std::sync::atomic::AtomicBool::new(false);
    let command_stop = stop.clone();
    let command_exclusive = exclusive.clone();
    let command_cursor_pos = cursor_pos_enabled.clone();
    let command_reader = std::thread::spawn(move || {
        // Park-warp witness relay state (see ParkWarpCount).
        let mut last_park_sent: u64 = 0;
        loop {
            if command_stop.load(std::sync::atomic::Ordering::Acquire) {
                break;
            }
            // Relay executed park warps home promptly (checked every loop
            // wake, incl. read timeouts ≤500ms, so a warp with no following
            // input still reaches the daemon journal).
            {
                let (pw_count, pw_block, pw_ms) = kvm_platform::capture::helper_park_warp_witness();
                if pw_count != last_park_sent {
                    last_park_sent = pw_count;
                    if let Ok(frame) = serde_json::to_vec(&HelperMessage::ParkWarpCount {
                        count: pw_count,
                        block_local_at_warp: pw_block,
                        warp_uptime_ms: pw_ms,
                    }) {
                        if let Ok(mut sink) = ack_stream.lock() {
                            let _ = write_ipc_frame(&mut sink, &frame);
                        }
                    }
                }
            }
            match read_ipc_frame_optional(&mut command_stream) {
                Ok(Some(frame)) => {
                    if let Ok(HelperMessage::ShowCursor) =
                        serde_json::from_slice::<HelperMessage>(&frame)
                    {
                        // Landing warp done upstream: show AT the landing.
                        kvm_platform::capture::show_cursor();
                    } else if let Ok(HelperMessage::WarpCursor { x, y }) =
                        serde_json::from_slice::<HelperMessage>(&frame)
                    {
                        // Homecoming landing (service controller edge
                        // return): same-thread order means a preceding
                        // SetExclusive(false) has already lifted the park
                        // glue in this process, so the warp sticks.
                        if let Err(error) = warp_cursor(x, y) {
                            tracing::debug!(%error, x, y, "capture helper landing warp failed");
                        }
                    } else if let Ok(HelperMessage::EnableCursorPos { enabled }) =
                        serde_json::from_slice::<HelperMessage>(&frame)
                    {
                        command_cursor_pos.store(enabled, std::sync::atomic::Ordering::Release);
                    } else if let Ok(HelperMessage::SetExclusive(enabled)) =
                        serde_json::from_slice::<HelperMessage>(&frame)
                    {
                        command_exclusive.store(enabled, std::sync::atomic::Ordering::Release);
                        kvm_platform::capture::set_exclusive(enabled);
                        // Acknowledge AFTER applying: the sender's homecoming
                        // warp waits on this before warping, so a warp issued
                        // in the release window cannot be glued back to the
                        // drive park by this helper's samplers.
                        if let Ok(done) =
                            serde_json::to_vec(&HelperMessage::ExclusiveDone { enabled })
                        {
                            if let Ok(mut sink) = ack_stream.lock() {
                                let _ = write_ipc_frame(&mut sink, &done);
                            }
                        }
                    }
                }
                Ok(None) => {
                    command_stop.store(true, std::sync::atomic::Ordering::Release);
                    kvm_platform::capture::set_exclusive(false);
                    break;
                }
                Err(error)
                    if matches!(
                        error.kind(),
                        std::io::ErrorKind::TimedOut | std::io::ErrorKind::WouldBlock
                    ) => {}
                Err(_) => {
                    command_stop.store(true, std::sync::atomic::Ordering::Release);
                    kvm_platform::capture::set_exclusive(false);
                    break;
                }
            }
        }
    });

    let mut capture = kvm_platform::capture::DefaultCapture::create()
        .context("create Windows capture helper hooks")?;
    // Consecutive stalled sends (service not draining) + last warn line:
    // the release below must fire every stall, the journal line must not
    // spam per event.
    let mut stalled_sends: u64 = 0;
    let mut last_stall_warn: Option<std::time::Instant> = None;
    // Relay poll state (see EchoCount/ParkHint/CaptureCensus): the router
    // process reads these signals from its own statics, so the helper
    // streams its truth home ahead of every forwarded Input. Park hints
    // are one-shot (polled with take_park_hint, consumed on send);
    // echo/census are cumulative snapshots sent on change / throttle.
    // A failed relay write loses nothing permanently except a park hint
    // (the resync then falls back to cursor truth, as it always could).
    let mut last_echo_sent: u64 = 0;
    let mut last_cursor_pos_sent: Option<(u32, u32)> = None;
    let mut last_cursor_pos_sent_at: Option<std::time::Instant> = None;
    let mut last_census_sent: Option<std::time::Instant> = None;
    // Secure-desktop takeover state (see secure_takeover_releases): the
    // input-owner at the moment suppression began, and the previous
    // iteration's ownership, so a flip of the input desktop mid-drive is
    // recognised exactly once.
    let mut owner_at_drive_start: Option<bool> = None;
    let mut was_input_owner = current_desktop_is_input().unwrap_or(false);
    let mut prev_exclusive = false;
    let mut takeover_released = false;
    let result = (|| -> Result<()> {
        while !stop.load(std::sync::atomic::Ordering::Acquire) {
            let event = capture
                .next_event(&stop, &exclusive, &release)
                .map_err(|error| anyhow::anyhow!(error.to_string()))?;
            // Secure-desktop takeover (lock screen, UAC prompt, or the
            // shutdown "anyway" page): the input desktop flipped away
            // from the desktop this drive started on. The physical human
            // is HERE now, and if suppression keeps swallowing their
            // input and forwarding it to the peer, the cursor is trapped
            // on the peer while this desktop waits for a click that can
            // never land (the untouchable Shut down anyway button).
            // Release suppression locally (latched, so the capture loop
            // cannot re-arm it) and stop forwarding: native local input
            // owns this desktop again. A drive that STARTED at the
            // greeter (owner_at_drive_start matches the flip back to the
            // logged-in desktop is also a release — that is the login
            // handoff, where the desktop controller takes over) is the
            // only unaffected case, and only while its desktop stays put.
            // A fresh SetExclusive(true) from the controller (a new drive)
            // clears the latch and re-arms everything.
            let owns_now = current_desktop_is_input().unwrap_or(false);
            let exclusive_now = exclusive.load(std::sync::atomic::Ordering::Acquire);
            if exclusive_now && !prev_exclusive {
                takeover_released = false;
                owner_at_drive_start = Some(owns_now);
            }
            if !exclusive_now {
                owner_at_drive_start = None;
            }
            if secure_takeover_releases(
                exclusive_now,
                owner_at_drive_start,
                was_input_owner,
                owns_now,
            ) {
                exclusive.store(false, std::sync::atomic::Ordering::Release);
                kvm_platform::capture::force_release_local_input();
                takeover_released = true;
                owner_at_drive_start = None;
                tracing::warn!(
                    desktop,
                    "secure desktop took input while driving; released suppression so native local input owns this desktop"
                );
            }
            prev_exclusive = exclusive.load(std::sync::atomic::Ordering::Acquire);
            was_input_owner = owns_now;
            if takeover_released {
                // Native input owns this desktop now. Exit and close the
                // stream instead of idling forever: the controller sees
                // HelpersClosed/disconnect, drops its cached exclusive
                // state, clears held controls and respawns helpers, which
                // also lets the next drive re-arm suppression cleanly.
                tracing::warn!(
                    desktop,
                    "capture helper exiting after secure desktop takeover"
                );
                break;
            }
            // Relay before the desktop gate and before the Input frame:
            // ordering on this one stream is what lets the consumer apply
            // a park hint / echo growth ahead of the input it describes.
            if let Some((park_x, park_y)) = kvm_platform::capture::take_park_hint() {
                if let Ok(frame) = serde_json::to_vec(&HelperMessage::ParkHint {
                    x: park_x,
                    y: park_y,
                }) {
                    if let Ok(mut sink) = write_stream.lock() {
                        let _ = write_ipc_frame(&mut sink, &frame);
                    }
                }
            }
            let echo_now = kvm_platform::capture::inbound_while_driving_count();
            if echo_now != last_echo_sent {
                last_echo_sent = echo_now;
                if let Ok(frame) = serde_json::to_vec(&HelperMessage::EchoCount(echo_now)) {
                    if let Ok(mut sink) = write_stream.lock() {
                        let _ = write_ipc_frame(&mut sink, &frame);
                    }
                }
            }
            if last_census_sent.is_none_or(|at| at.elapsed() >= Duration::from_secs(1)) {
                last_census_sent = Some(std::time::Instant::now());
                let (hook_key, hook_button, hook_move, hook_wheel, raw_move, raw_wheel, ptp_scroll) =
                    kvm_platform::capture::backend_census();
                if let Ok(frame) = serde_json::to_vec(&HelperMessage::CaptureCensus {
                    hook_key,
                    hook_button,
                    hook_move,
                    hook_wheel,
                    raw_move,
                    raw_wheel,
                    ptp_scroll,
                }) {
                    if let Ok(mut sink) = write_stream.lock() {
                        let _ = write_ipc_frame(&mut sink, &frame);
                    }
                }
            }
            // The helper's thread is attached to one desktop. Only the
            // desktop currently receiving system input may be forwarded; the
            // other helper remains hot but contributes no duplicate events.
            // (owns_now was measured above for the takeover check; a flip
            // between that read and here is caught next iteration.)
            if !owns_now {
                continue;
            }
            // Cursor truth relay (see HelperMessage::CursorPos): only
            // when the service controller opted in, only while NOT driving
            // (the controller ignores CursorPos during a drive), and at
            // most ~30Hz. Measure on THIS desktop (physical GetCursorPos,
            // scaled to the logical space the daemon's geometry uses) and
            // stream it ahead of the Input frame it describes, on change
            // only. The normal UI-child capture backend never opts in, so
            // its per-event path pays nothing.
            let send_cursor_pos = cursor_pos_enabled.load(std::sync::atomic::Ordering::Acquire)
                && !exclusive.load(std::sync::atomic::Ordering::Acquire)
                && last_cursor_pos_sent_at
                    .is_none_or(|at| at.elapsed() >= Duration::from_millis(33));
            if send_cursor_pos {
                if let Ok(Some((px, py))) = kvm_platform::capture::current_cursor_position() {
                    let dpi = kvm_platform::inject::display_dpi().max(1);
                    let logical = |v: u32| -> u32 {
                        if dpi <= 96 {
                            v
                        } else {
                            ((u64::from(v) * 96 + u64::from(dpi) / 2) / u64::from(dpi)) as u32
                        }
                    };
                    let pos = (logical(px), logical(py));
                    if last_cursor_pos_sent != Some(pos) {
                        last_cursor_pos_sent = Some(pos);
                        last_cursor_pos_sent_at = Some(std::time::Instant::now());
                        if let Ok(frame) = serde_json::to_vec(&HelperMessage::CursorPos {
                            x: pos.0,
                            y: pos.1,
                        }) {
                            if let Ok(mut sink) = write_stream.lock() {
                                let _ = write_ipc_frame(&mut sink, &frame);
                            }
                        }
                    }
                }
            }
            let frame = serde_json::to_vec(&HelperMessage::Input(event))?;
            let write_result = match write_stream.lock() {
                Ok(mut sink) => write_ipc_frame(&mut sink, &frame),
                Err(_) => Err(std::io::Error::new(
                    std::io::ErrorKind::Other,
                    "capture helper write lock poisoned",
                )),
            };
            match write_result {
                Ok(()) => {
                    stalled_sends = 0;
                }
                Err(error)
                    if matches!(
                        error.kind(),
                        std::io::ErrorKind::TimedOut | std::io::ErrorKind::WouldBlock
                    ) =>
                {
                    // The service stopped draining (wedged task): release
                    // suppression LOCALLY now — the hooks live in this
                    // process, and nobody upstream will ever tell us to.
                    // The helper stays alive: a recovered service
                    // re-engages on its next transition, and a dead one
                    // ends us via EOF on the command stream.
                    stalled_sends += 1;
                    exclusive.store(false, std::sync::atomic::Ordering::Release);
                    kvm_platform::capture::force_release_local_input();
                    let due = last_stall_warn
                        .map(|when| when.elapsed() > std::time::Duration::from_secs(30))
                        .unwrap_or(true);
                    if due {
                        last_stall_warn = Some(std::time::Instant::now());
                        tracing::warn!(
                            stalled_sends,
                            "service stopped draining capture pipe; released local suppression and closing helper so the controller re-arms cleanly"
                        );
                    }
                    // Close rather than retrying silently: the controller
                    // still believes SetExclusive(true) was applied, so
                    // staying alive would forward without local suppression
                    // (or, once the service drains, look exclusive while
                    // not). Closing makes the backend fail and rebuild.
                    return Err(error)
                        .context("service stopped draining capture pipe; closed capture helper");
                }
                Err(error) => {
                    return Err(error).context("send captured Windows input");
                }
            }
        }
        Ok(())
    })();
    stop.store(true, std::sync::atomic::Ordering::Release);
    kvm_platform::capture::set_exclusive(false);
    let _ = command_reader.join();
    result
}

#[cfg(target_os = "windows")]
fn warp_cursor(x: u32, y: u32) -> Result<()> {
    // The daemon speaks LOGICAL pixels; this helper runs DPI-aware, so
    // SetCursorPos speaks PHYSICAL. Scale here — an unscaled warp lands
    // up-left of the entry (1536-logical on a 1920-physical primary)
    // while read-back still "verifies", the silent-misplacement class.
    use kvm_platform::inject::{display_dpi, scale_warp_to_physical};
    use windows::Win32::UI::WindowsAndMessaging::SetCursorPos;

    let (physical_x, physical_y) = scale_warp_to_physical(x, y, display_dpi());
    unsafe { SetCursorPos(physical_x, physical_y) }
        .context("set cursor position on target Windows desktop")
}

/// The physical point a logical warp must read back at (see
/// warp_cursor): placement is verified in the helper's own pixel
/// space, never by comparing physical truth against logical intent.
#[cfg(target_os = "windows")]
fn warp_readback_expectation(x: u32, y: u32) -> (u32, u32) {
    use kvm_platform::inject::{display_dpi, scale_warp_to_physical};
    let (physical_x, physical_y) = scale_warp_to_physical(x, y, display_dpi());
    (physical_x.max(0) as u32, physical_y.max(0) as u32)
}

/// Desktop access rights the helpers open. SendInput (the entire
/// injection path: motion, buttons, keys, wheel) requires
/// DESKTOP_JOURNALPLAYBACK on the thread desktop — without it every
/// SendInput fails with ERROR_ACCESS_DENIED (5) while SetCursorPos
/// warps keep working, which reads as "entries land, cursor pinned,
/// clicks dead" with every upstream counter green (live-proven).
/// Extracted (not inline) so the requirement is unit-pinned, not lore.
#[cfg(target_os = "windows")]
fn helper_desktop_access() -> u32 {
    use windows::Win32::System::StationsAndDesktops::{
        DESKTOP_CREATEWINDOW, DESKTOP_HOOKCONTROL, DESKTOP_JOURNALPLAYBACK, DESKTOP_READOBJECTS,
        DESKTOP_WRITEOBJECTS,
    };
    DESKTOP_CREATEWINDOW.0
        | DESKTOP_HOOKCONTROL.0
        | DESKTOP_READOBJECTS.0
        | DESKTOP_WRITEOBJECTS.0
        | DESKTOP_JOURNALPLAYBACK.0
}

/// Whether the CALLING process's desktop currently receives input. Only
/// then does GetCursorPos describe the user's pointer: a Session-0
/// service reads its own headless desktop, whose (0,0)-ish answer would
/// veto every crossing. Errors fail safe (false = no truth).
#[cfg(target_os = "windows")]
pub(crate) fn desktop_receives_input() -> bool {
    current_desktop_is_input().unwrap_or(false)
}

#[cfg(target_os = "windows")]
fn current_desktop_is_input() -> Result<bool> {
    use windows::Win32::Foundation::{BOOL, HANDLE};
    use windows::Win32::System::StationsAndDesktops::{
        GetThreadDesktop, GetUserObjectInformationW, UOI_IO, UOI_NAME,
    };
    use windows::Win32::System::Threading::GetCurrentThreadId;

    let desktop =
        unsafe { GetThreadDesktop(GetCurrentThreadId()) }.context("get helper desktop")?;
    let mut receives_input = BOOL::default();
    unsafe {
        GetUserObjectInformationW(
            HANDLE(desktop.0),
            UOI_IO,
            Some((&mut receives_input as *mut BOOL).cast()),
            std::mem::size_of::<BOOL>() as u32,
            None,
        )
    }
    .context("query helper desktop input ownership")?;
    let owns = receives_input.as_bool();
    // Fast atomic transition check: avoids querying UOI_NAME + heap-allocating
    // a String + locking a Mutex on every 1000Hz mouse move event.
    // 0 = uninitialized, 1 = false, 2 = true.
    static LAST_OWNS: std::sync::atomic::AtomicU8 = std::sync::atomic::AtomicU8::new(0);
    let state_val = if owns { 2u8 } else { 1u8 };
    if LAST_OWNS.swap(state_val, std::sync::atomic::Ordering::Relaxed) != state_val {
        let mut name = [0u16; 128];
        let desktop_name = if unsafe {
            GetUserObjectInformationW(
                HANDLE(desktop.0),
                UOI_NAME,
                Some(name.as_mut_ptr().cast()),
                (name.len() * std::mem::size_of::<u16>()) as u32,
                None,
            )
        }
        .is_ok()
        {
            let len = name
                .iter()
                .position(|unit| *unit == 0)
                .unwrap_or(name.len());
            String::from_utf16_lossy(&name[..len])
        } else {
            "<unnamed>".to_owned()
        };
        tracing::info!(desktop = %desktop_name, owns_input = owns, "Windows helper desktop ownership");
    }
    Ok(owns)
}

#[cfg(target_os = "windows")]
fn attach_to_desktop(desktop: &str) -> Result<()> {
    use windows::core::PCWSTR;
    use windows::Win32::System::StationsAndDesktops::{
        CloseDesktop, OpenDesktopW, SetThreadDesktop,
    };

    let name = desktop
        .rsplit('\\')
        .next()
        .context("invalid Windows desktop name")?;
    let wide = name
        .encode_utf16()
        .chain(std::iter::once(0))
        .collect::<Vec<_>>();
    let handle = unsafe {
        OpenDesktopW(
            PCWSTR(wide.as_ptr()),
            Default::default(),
            false,
            helper_desktop_access(),
        )
    }
    .context("open target Windows desktop")?;
    let result = unsafe { SetThreadDesktop(handle) }.context("set helper thread desktop");
    let _ = unsafe { CloseDesktop(handle) };
    result
}

fn helper_token() -> Result<String> {
    let mut random = [0u8; 32];
    getrandom::fill(&mut random)
        .map_err(|error| anyhow::anyhow!("generate random Windows helper token: {error}"))?;
    Ok(random.iter().map(|byte| format!("{byte:02x}")).collect())
}

fn write_ipc_frame(stream: &mut TcpStream, payload: &[u8]) -> std::io::Result<()> {
    if payload.len() > MAX_IPC_FRAME {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "helper IPC frame exceeds limit",
        ));
    }
    let len_bytes = (payload.len() as u32).to_be_bytes();
    if payload.len() <= 252 {
        let mut stack_buf = [0u8; 256];
        stack_buf[..4].copy_from_slice(&len_bytes);
        stack_buf[4..4 + payload.len()].copy_from_slice(payload);
        stream.write_all(&stack_buf[..4 + payload.len()])?;
    } else {
        stream.write_all(&len_bytes)?;
        stream.write_all(payload)?;
    }
    stream.flush()
}

fn read_ipc_frame(stream: &mut TcpStream) -> std::io::Result<Vec<u8>> {
    let mut length = [0u8; 4];
    stream.read_exact(&mut length)?;
    let length = u32::from_be_bytes(length) as usize;
    if length > MAX_IPC_FRAME {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            "helper IPC frame exceeds limit",
        ));
    }
    let mut payload = vec![0u8; length];
    stream.read_exact(&mut payload)?;
    Ok(payload)
}

fn read_ipc_frame_optional(stream: &mut TcpStream) -> std::io::Result<Option<Vec<u8>>> {
    let mut length = [0u8; 4];
    match stream.read_exact(&mut length) {
        Ok(()) => {}
        Err(error)
            if matches!(
                error.kind(),
                std::io::ErrorKind::UnexpectedEof
                    | std::io::ErrorKind::ConnectionReset
                    | std::io::ErrorKind::ConnectionAborted
                    | std::io::ErrorKind::BrokenPipe
                    | std::io::ErrorKind::NotConnected
            ) =>
        {
            return Ok(None);
        }
        Err(error) => return Err(error),
    }
    let length = u32::from_be_bytes(length) as usize;
    if length > MAX_IPC_FRAME {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            "helper IPC frame exceeds limit",
        ));
    }
    let mut payload = vec![0u8; length];
    stream.read_exact(&mut payload)?;
    Ok(Some(payload))
}

fn spawn_helper(
    executable: &Path,
    port: u16,
    token: &str,
    desktop: &str,
    capture: bool,
) -> Result<()> {
    use windows::core::PWSTR;
    use windows::Win32::Foundation::{CloseHandle, HANDLE};
    use windows::Win32::Security::{
        DuplicateTokenEx, SecurityImpersonation, TokenPrimary, TOKEN_ADJUST_DEFAULT,
        TOKEN_ADJUST_SESSIONID, TOKEN_ASSIGN_PRIMARY, TOKEN_DUPLICATE, TOKEN_QUERY,
    };
    use windows::Win32::System::Diagnostics::ToolHelp::{
        CreateToolhelp32Snapshot, Process32FirstW, Process32NextW, PROCESSENTRY32W,
        TH32CS_SNAPPROCESS,
    };
    use windows::Win32::System::RemoteDesktop::ProcessIdToSessionId;
    use windows::Win32::System::Threading::{
        CreateProcessAsUserW, OpenProcess, OpenProcessToken, CREATE_NO_WINDOW,
        CREATE_UNICODE_ENVIRONMENT, PROCESS_INFORMATION, PROCESS_QUERY_INFORMATION,
        STARTF_USESHOWWINDOW, STARTUPINFOW,
    };

    let session_id = active_console_session_id()?;

    let snapshot = unsafe { CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0) }
        .context("enumerate Windows processes")?;
    let mut entry = PROCESSENTRY32W {
        dwSize: std::mem::size_of::<PROCESSENTRY32W>() as u32,
        ..Default::default()
    };
    let mut winlogon_pid = None;
    let mut has_entry = unsafe { Process32FirstW(snapshot, &mut entry).is_ok() };
    while has_entry {
        let name_end = entry
            .szExeFile
            .iter()
            .position(|character| *character == 0)
            .unwrap_or(entry.szExeFile.len());
        if String::from_utf16_lossy(&entry.szExeFile[..name_end])
            .eq_ignore_ascii_case("winlogon.exe")
        {
            let mut process_session = 0;
            if unsafe { ProcessIdToSessionId(entry.th32ProcessID, &mut process_session) }.is_ok()
                && process_session == session_id
            {
                winlogon_pid = Some(entry.th32ProcessID);
                break;
            }
        }
        has_entry = unsafe { Process32NextW(snapshot, &mut entry).is_ok() };
    }
    let _ = unsafe { CloseHandle(snapshot) };
    let winlogon_pid = winlogon_pid.context("find winlogon.exe in active console session")?;

    let process = unsafe { OpenProcess(PROCESS_QUERY_INFORMATION, false, winlogon_pid) }
        .context("open active-session winlogon process")?;
    let mut impersonation_token = HANDLE::default();
    let token_result = unsafe {
        OpenProcessToken(
            process,
            TOKEN_DUPLICATE | TOKEN_QUERY,
            &mut impersonation_token,
        )
    };
    let _ = unsafe { CloseHandle(process) };
    token_result.context("open winlogon process token")?;

    let mut primary_token = HANDLE::default();
    let duplicate_result = unsafe {
        DuplicateTokenEx(
            impersonation_token,
            TOKEN_ADJUST_DEFAULT
                | TOKEN_ADJUST_SESSIONID
                | TOKEN_ASSIGN_PRIMARY
                | TOKEN_DUPLICATE
                | TOKEN_QUERY,
            None,
            SecurityImpersonation,
            TokenPrimary,
            &mut primary_token,
        )
    };
    let _ = unsafe { CloseHandle(impersonation_token) };
    duplicate_result.context("duplicate winlogon token as primary token")?;

    let command_flag = if capture {
        "--capture-helper"
    } else {
        "--helper"
    };
    let command = format!(
        "{} {} {} {} {}",
        quote_windows_arg(executable),
        command_flag,
        port,
        token,
        desktop
    );
    let mut command_line = command
        .encode_utf16()
        .chain(std::iter::once(0))
        .collect::<Vec<_>>();
    let mut desktop_wide = desktop
        .encode_utf16()
        .chain(std::iter::once(0))
        .collect::<Vec<_>>();
    let startup = STARTUPINFOW {
        cb: std::mem::size_of::<STARTUPINFOW>() as u32,
        lpDesktop: PWSTR(desktop_wide.as_mut_ptr()),
        // The helper is a console-subsystem binary spawned onto the
        // interactive desktop: without an explicit hide it flashes a
        // terminal window on the user's screen every time it (re)spawns —
        // exactly the popup reported on every crossing. Belt and braces:
        // no console at creation AND a hidden show-state if one appears.
        dwFlags: STARTF_USESHOWWINDOW,
        wShowWindow: 0, // SW_HIDE
        ..Default::default()
    };
    let mut process_info = PROCESS_INFORMATION::default();
    let create_result = unsafe {
        CreateProcessAsUserW(
            primary_token,
            None,
            PWSTR(command_line.as_mut_ptr()),
            None,
            None,
            false,
            CREATE_UNICODE_ENVIRONMENT | CREATE_NO_WINDOW,
            None,
            None,
            &startup,
            &mut process_info,
        )
    };
    let _ = unsafe { CloseHandle(primary_token) };
    create_result.context("create interactive SYSTEM helper")?;
    let _ = unsafe { CloseHandle(process_info.hThread) };
    let _ = unsafe { CloseHandle(process_info.hProcess) };
    Ok(())
}

fn quote_windows_arg(path: &Path) -> String {
    let value = path.to_string_lossy();
    format!("\"{}\"", value.replace('"', "\\\""))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::Shutdown;

    fn loopback_pair() -> (TcpStream, TcpStream) {
        let listener = TcpListener::bind(("127.0.0.1", 0)).unwrap();
        let port = listener.local_addr().unwrap().port();
        let client = TcpStream::connect(("127.0.0.1", port)).unwrap();
        let (server, _) = listener.accept().unwrap();
        (client, server)
    }

    #[test]
    fn capture_spawn_request_validation_is_strict() {
        let token = "ab".repeat(32);
        // The one shape the router child sends.
        assert!(validate_capture_spawn_request(42199, &token, "winsta0\\default").is_ok());
        assert!(validate_capture_spawn_request(42199, &token, "WINSTA0\\DEFAULT").is_ok());
        // Everything else is refused before any process exists: the
        // winlogon desktop is the service controller's own path, never a
        // control-pipe caller's, and a weak token would let any local
        // listener harvest the helper's event stream.
        assert!(validate_capture_spawn_request(0, &token, "winsta0\\default").is_err());
        assert!(validate_capture_spawn_request(42199, "short", "winsta0\\default").is_err());
        assert!(
            validate_capture_spawn_request(42199, &"zz".repeat(32), "winsta0\\default").is_err()
        );
        assert!(validate_capture_spawn_request(42199, &token, "winsta0\\winlogon").is_err());
        assert!(validate_capture_spawn_request(42199, &token, "default").is_err());
    }

    #[test]
    fn fan_out_delivers_to_every_live_helper() {
        let (left_tx, mut left_rx) = loopback_pair();
        let (right_tx, mut right_rx) = loopback_pair();
        let mut streams = vec![left_tx, right_tx];
        let mut desktops = vec!["winlogon".to_owned(), "default".to_owned()];
        assert_eq!(
            fan_out(&mut streams, &mut desktops, "test", b"ping").unwrap(),
            2
        );
        assert_eq!(streams.len(), 2);
        assert_eq!(desktops, vec!["winlogon".to_owned(), "default".to_owned()]);
        assert_eq!(read_ipc_frame(&mut left_rx).unwrap(), b"ping");
        assert_eq!(read_ipc_frame(&mut right_rx).unwrap(), b"ping");
    }

    #[test]
    fn fan_out_drops_a_dead_helper_and_keeps_the_live_one() {
        let (dead_tx, _dead_rx) = loopback_pair();
        // A locally shut-down socket fails writes deterministically.
        dead_tx.shutdown(Shutdown::Both).unwrap();
        let (live_tx, mut live_rx) = loopback_pair();
        let mut streams = vec![dead_tx, live_tx];
        let mut desktops = vec!["winlogon".to_owned(), "default".to_owned()];
        assert_eq!(
            fan_out(&mut streams, &mut desktops, "test", b"ping").unwrap(),
            1
        );
        assert_eq!(streams.len(), 1);
        // Names stay index-aligned with the surviving streams.
        assert_eq!(desktops, vec!["default".to_owned()]);
        assert_eq!(read_ipc_frame(&mut live_rx).unwrap(), b"ping");
    }

    #[test]
    fn fan_out_fails_only_when_no_helper_remains() {
        let mut streams: Vec<TcpStream> = Vec::new();
        let mut desktops: Vec<String> = Vec::new();
        assert!(fan_out(&mut streams, &mut desktops, "test", b"ping").is_err());
    }

    /// Fake helper answering WarpDone: the proxy round-trip reports Ok.
    fn drive_fake_helper(helper_side: &mut TcpStream, placed: bool) {
        let frame = read_ipc_frame(helper_side).unwrap();
        let message: HelperMessage = serde_json::from_slice(&frame).unwrap();
        assert!(matches!(message, HelperMessage::WarpCursor { .. }));
        let reply = serde_json::to_vec(&HelperMessage::WarpDone {
            placed,
            detail: "test helper".to_owned(),
            absolute_placement: true,
        })
        .unwrap();
        write_ipc_frame(helper_side, &reply).unwrap();
    }

    #[test]
    fn warp_ack_placed_reports_success() {
        let (proxy_side, mut helper_side) = loopback_pair();
        std::thread::spawn(move || drive_fake_helper(&mut helper_side, true));
        let mut streams = vec![proxy_side];
        let message = serde_json::to_vec(&HelperMessage::WarpCursor { x: 10, y: 20 }).unwrap();
        let mut desktops = vec!["default".to_owned()];
        fan_out(&mut streams, &mut desktops, "test", &message).unwrap();
        collect_warp_acks(&mut streams, 10, 20).unwrap();
    }

    #[test]
    fn warp_ack_all_skipped_is_an_error() {
        let (proxy_side, mut helper_side) = loopback_pair();
        std::thread::spawn(move || drive_fake_helper(&mut helper_side, false));
        let mut streams = vec![proxy_side];
        let message = serde_json::to_vec(&HelperMessage::WarpCursor { x: 10, y: 20 }).unwrap();
        let mut desktops = vec!["default".to_owned()];
        fan_out(&mut streams, &mut desktops, "test", &message).unwrap();
        assert!(collect_warp_acks(&mut streams, 10, 20).is_err());
    }

    #[test]
    fn warp_ack_silent_helper_stays_compatible() {
        // No reply at all (legacy pre-ack helper): still Ok after the
        // bounded ack wait, never a hang.
        let (proxy_side, _silent) = loopback_pair();
        let mut streams = vec![proxy_side];
        collect_warp_acks(&mut streams, 1, 2).unwrap();
    }

    #[test]
    fn drag_helper_messages_roundtrip() {
        // StartDragDrop / CancelDragDrop / TakeDragState / DragState
        // survive serde_json with their payloads intact, and DragState
        // fields default (older consumers ignoring an unknown frame
        // must never be poisoned by a partial one).
        let start = HelperMessage::StartDragDrop {
            transfer_id: 7,
            paths: vec![PathBuf::from(r"C:\stage\a.txt")],
        };
        let wire = serde_json::to_vec(&start).unwrap();
        assert!(matches!(
            serde_json::from_slice::<HelperMessage>(&wire).unwrap(),
            HelperMessage::StartDragDrop { transfer_id: 7, .. }
        ));
        let cancel = HelperMessage::CancelDragDrop { transfer_id: 9 };
        let wire = serde_json::to_vec(&cancel).unwrap();
        assert!(matches!(
            serde_json::from_slice::<HelperMessage>(&wire).unwrap(),
            HelperMessage::CancelDragDrop { transfer_id: 9 }
        ));
        let take = HelperMessage::TakeDragState;
        let wire = serde_json::to_vec(&take).unwrap();
        assert!(matches!(
            serde_json::from_slice::<HelperMessage>(&wire).unwrap(),
            HelperMessage::TakeDragState
        ));
        let state = HelperMessage::DragState {
            transfer_id: 7,
            running: false,
            effect: 1,
            feedbacks: 3,
        };
        let wire = serde_json::to_vec(&state).unwrap();
        assert!(matches!(
            serde_json::from_slice::<HelperMessage>(&wire).unwrap(),
            HelperMessage::DragState {
                transfer_id: 7,
                running: false,
                effect: 1,
                feedbacks: 3
            }
        ));
    }

    #[test]
    fn drag_proxy_start_and_poll_target_default_helper() {
        let (proxy_side, mut helper_side) = loopback_pair();
        let mut proxy = ServiceInputProxy {
            streams: vec![proxy_side],
            desktops: vec!["winsta0\\default".to_owned()],
            session_id: 0,
        };
        let paths = vec![PathBuf::from(r"C:\stage\a.txt")];
        let helper = std::thread::spawn(move || {
            let frame = read_ipc_frame(&mut helper_side).unwrap();
            let message: HelperMessage = serde_json::from_slice(&frame).unwrap();
            assert!(matches!(
                message,
                HelperMessage::StartDragDrop { transfer_id: 7, .. }
            ));
            let frame = read_ipc_frame(&mut helper_side).unwrap();
            let message: HelperMessage = serde_json::from_slice(&frame).unwrap();
            assert!(matches!(message, HelperMessage::TakeDragState));
            let reply = serde_json::to_vec(&HelperMessage::DragState {
                transfer_id: 7,
                running: false,
                effect: 1,
                feedbacks: 3,
            })
            .unwrap();
            write_ipc_frame(&mut helper_side, &reply).unwrap();
        });
        assert!(proxy.drag_start(7, &paths));
        assert_eq!(proxy.drag_take_state(), Some((7, false, 1, 3)));
        helper.join().unwrap();
        // No default-desktop helper connected: start refuses cleanly.
        proxy.desktops = vec!["winsta0\\winlogon".to_owned()];
        assert!(!proxy.drag_start(8, &paths));
        assert_eq!(proxy.drag_take_state(), None);
    }

    /// Fake helper answering TakeReceipts with fixed counts.
    fn drive_receipt_helper(
        helper_side: &mut TcpStream,
        ok: u64,
        failed: u64,
        skipped: u64,
        absolute: u64,
        relative: u64,
    ) {
        let frame = read_ipc_frame(helper_side).unwrap();
        let message: HelperMessage = serde_json::from_slice(&frame).unwrap();
        assert!(matches!(message, HelperMessage::TakeReceipts));
        let reply = serde_json::to_vec(&HelperMessage::InputReceipt {
            ok,
            failed,
            skipped,
            last_error: if failed > 0 {
                "test injection failure".to_owned()
            } else {
                String::new()
            },
            absolute,
            relative,
            version: "9.9.9-test".to_owned(),
            absolute_detail: "test-detail".to_owned(),
        })
        .unwrap();
        write_ipc_frame(helper_side, &reply).unwrap();
    }

    #[test]
    fn receipts_sum_across_helpers() {
        let (left_proxy, mut left_helper) = loopback_pair();
        let (right_proxy, mut right_helper) = loopback_pair();
        std::thread::spawn(move || drive_receipt_helper(&mut left_helper, 120, 0, 3, 100, 20));
        std::thread::spawn(move || drive_receipt_helper(&mut right_helper, 0, 2, 40, 0, 0));
        let mut proxy = ServiceInputProxy {
            streams: vec![left_proxy, right_proxy],
            desktops: vec!["default".to_owned(), "winlogon".to_owned()],
            session_id: 1,
        };
        let receipts = proxy.take_receipts();
        assert_eq!(receipts.ok, 120);
        assert_eq!(receipts.failed, 2);
        assert_eq!(receipts.skipped, 43);
        assert_eq!(receipts.answered, 2);
        assert_eq!(receipts.last_error, "test injection failure");
        assert_eq!(receipts.absolute, 100);
        assert_eq!(receipts.relative, 20);
        assert_eq!(receipts.versions, vec!["9.9.9-test".to_owned()]);
        assert_eq!(receipts.absolute_detail, "test-detail");
    }

    #[test]
    fn receipts_silent_helper_stays_compatible() {
        // No reply at all (legacy pre-receipt helper): zeros, answered=0,
        // never a hang past the bounded wait.
        let (proxy_side, _silent) = loopback_pair();
        let mut proxy = ServiceInputProxy {
            streams: vec![proxy_side],
            desktops: vec!["default".to_owned()],
            session_id: 1,
        };
        let receipts = proxy.take_receipts();
        assert_eq!(receipts.answered, 0);
        assert_eq!(receipts.ok, 0);
        assert_eq!(receipts.failed, 0);
        assert_eq!(receipts.skipped, 0);
    }

    #[test]
    fn receipt_variants_round_trip() {
        let take = serde_json::to_vec(&HelperMessage::TakeReceipts).unwrap();
        assert!(matches!(
            serde_json::from_slice::<HelperMessage>(&take).unwrap(),
            HelperMessage::TakeReceipts
        ));
        let receipt = serde_json::to_vec(&HelperMessage::InputReceipt {
            ok: 7,
            failed: 1,
            skipped: 2,
            last_error: "e".to_owned(),
            absolute: 5,
            relative: 2,
            version: "v".to_owned(),
            absolute_detail: "d".to_owned(),
        })
        .unwrap();
        assert!(matches!(
            serde_json::from_slice::<HelperMessage>(&receipt).unwrap(),
            HelperMessage::InputReceipt { ok: 7, .. }
        ));
        // Pre-absolute helpers omit the newer fields: still decodable.
        let legacy = br#"{"InputReceipt":{"ok":7,"failed":0,"skipped":0,"last_error":""}}"#;
        assert!(matches!(
            serde_json::from_slice::<HelperMessage>(legacy).unwrap(),
            HelperMessage::InputReceipt {
                ok: 7,
                absolute: 0,
                ..
            }
        ));
    }

    #[test]
    fn target_size_announce_reaches_helper() {
        // The drive-target dims must survive the bridge intact: a wrong
        // size silently maps absolute motion onto the wrong pixels.
        let (mut proxy_side, mut helper_side) = loopback_pair();
        let message = serde_json::to_vec(&HelperMessage::SetTargetSize {
            width: 1536,
            height: 864,
        })
        .unwrap();
        write_ipc_frame(&mut proxy_side, &message).unwrap();
        let frame = read_ipc_frame(&mut helper_side).unwrap();
        assert!(matches!(
            serde_json::from_slice::<HelperMessage>(&frame).unwrap(),
            HelperMessage::SetTargetSize {
                width: 1536,
                height: 864
            }
        ));
    }

    /// Fake helper answering TakePrimaryDims with fixed dims.
    fn drive_dims_helper(helper_side: &mut TcpStream) {
        let frame = read_ipc_frame(helper_side).unwrap();
        let message: HelperMessage = serde_json::from_slice(&frame).unwrap();
        assert!(matches!(message, HelperMessage::TakePrimaryDims));
        let reply = serde_json::to_vec(&HelperMessage::PrimaryDims {
            phys_width: 1920,
            phys_height: 1200,
            logical_width: 1536,
            logical_height: 960,
            dpi: 120,
        })
        .unwrap();
        write_ipc_frame(helper_side, &reply).unwrap();
    }

    #[test]
    fn primary_dims_query_returns_helper_truth() {
        // Session-0 fantasy dies here: the first sane helper answer wins
        // and carries physical + logical + DPI for the daemon's maps.
        let (proxy_side, mut helper_side) = loopback_pair();
        std::thread::spawn(move || drive_dims_helper(&mut helper_side));
        let mut proxy = ServiceInputProxy {
            streams: vec![proxy_side],
            desktops: vec!["default".to_owned()],
            session_id: 1,
        };
        assert_eq!(proxy.primary_dims(), Some((1920, 1200, 1536, 960, 120)));
    }

    #[test]
    fn primary_dims_silent_helper_stays_compatible() {
        // No reply at all (pre-dims helper): None, never a hang past the
        // bounded wait — every consumer falls back exactly as before.
        let (proxy_side, _silent) = loopback_pair();
        let mut proxy = ServiceInputProxy {
            streams: vec![proxy_side],
            desktops: vec!["default".to_owned()],
            session_id: 1,
        };
        assert_eq!(proxy.primary_dims(), None);
    }

    #[test]
    fn dims_variants_round_trip() {
        let take = serde_json::to_vec(&HelperMessage::TakePrimaryDims).unwrap();
        assert!(matches!(
            serde_json::from_slice::<HelperMessage>(&take).unwrap(),
            HelperMessage::TakePrimaryDims
        ));
        let dims = serde_json::to_vec(&HelperMessage::PrimaryDims {
            phys_width: 1920,
            phys_height: 1200,
            logical_width: 1536,
            logical_height: 960,
            dpi: 120,
        })
        .unwrap();
        assert!(matches!(
            serde_json::from_slice::<HelperMessage>(&dims).unwrap(),
            HelperMessage::PrimaryDims {
                logical_width: 1536,
                ..
            }
        ));
    }

    /// The injection path lives or dies on this mask: SendInput demands
    /// DESKTOP_JOURNALPLAYBACK, and without it every injection fails
    /// with ERROR_ACCESS_DENIED while SetCursorPos warps keep working.
    #[test]
    fn secure_takeover_releases_only_on_flip_away_from_drive_start() {
        use super::secure_takeover_releases;
        // Attended drive (started owning input on the default desktop):
        // the secure desktop takes input -> release for native control
        // (lock screen / UAC / shutdown-anyway page stays clickable).
        assert!(secure_takeover_releases(true, Some(true), true, false));
        // The winlogon helper of the same drive: starts not owning,
        // becomes owner at the flip -> release.
        assert!(secure_takeover_releases(true, Some(false), false, true));
        // Greeter drive (started owning on winlogon): stable at the
        // greeter -> untouched; the logged-in desktop taking input
        // back (login) -> release into the desktop controller's hands.
        assert!(!secure_takeover_releases(true, Some(true), true, true));
        assert!(secure_takeover_releases(true, Some(true), true, false));
        // No flip, no drive, or no recorded start: never release.
        assert!(!secure_takeover_releases(true, Some(false), false, false));
        assert!(!secure_takeover_releases(false, Some(true), true, false));
        assert!(!secure_takeover_releases(true, None, true, false));
    }

    /// If anyone trims this mask, this test names the regression before
    /// a release does.
    #[cfg(target_os = "windows")]
    #[test]
    fn helper_desktop_access_covers_sendinput() {
        use windows::Win32::System::StationsAndDesktops::{
            DESKTOP_CREATEWINDOW, DESKTOP_HOOKCONTROL, DESKTOP_JOURNALPLAYBACK,
            DESKTOP_READOBJECTS, DESKTOP_WRITEOBJECTS,
        };
        let access = helper_desktop_access();
        assert_ne!(access & DESKTOP_JOURNALPLAYBACK.0, 0);
        assert_ne!(access & DESKTOP_CREATEWINDOW.0, 0);
        assert_ne!(access & DESKTOP_HOOKCONTROL.0, 0);
        assert_ne!(access & DESKTOP_READOBJECTS.0, 0);
        assert_ne!(access & DESKTOP_WRITEOBJECTS.0, 0);
    }
}
