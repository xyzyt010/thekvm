//! Local control server for the logged-in UI.

use anyhow::{bail, Context, Result};
use kvm_core::Config;
use kvm_protocol::control::{
    read_request, write_response, ControlRequest, ControlResponse, DaemonStatus, PendingLink,
    PendingPairing,
};
use kvm_protocol::pairing::PeerBook;
use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::atomic::AtomicUsize;
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio::io::{AsyncRead, AsyncWrite};
use tokio::sync::{oneshot, RwLock};

pub type SharedConfig = Arc<RwLock<Config>>;
pub type SharedPeers = Arc<RwLock<PeerBook>>;

const MAX_PENDING_PAIRINGS: usize = 16;
// Approval window deliberately generous: pairing is a human rendezvous
// across two screens (find the window, compare digits, click twice), not a
// network handshake. A tight timeout turns slow humans into expired
// requests that look exactly like a broken network on the other side.
const PAIRING_APPROVAL_TIMEOUT: Duration = Duration::from_secs(1800);
// Denial freeze: after this many denials of the same device inside
// REJECT_WINDOW, new pairing requests from it are refused for
// REJECT_FREEZE. A denied initiator auto-retries otherwise, so without
// the freeze one restless peer can ring the station forever. Approving
// clears the count — only sustained denial freezes.
const MAX_PAIRING_REJECTS: u32 = 5;
const REJECT_WINDOW: Duration = Duration::from_secs(10 * 60);
const REJECT_FREEZE: Duration = Duration::from_secs(60);

/// In-memory approval queue owned by the running daemon. A pairing request is
/// not persisted or trusted until the local user approves it through the
/// control endpoint.
#[derive(Clone, Default)]
pub struct PairingApprovals {
    pending: Arc<tokio::sync::Mutex<BTreeMap<String, PendingEntry>>>,
    rejects: Arc<tokio::sync::Mutex<std::collections::HashMap<String, RejectRecord>>>,
}

#[derive(Debug, Clone)]
struct RejectRecord {
    count: u32,
    window_started: Instant,
    frozen_until: Option<Instant>,
}

struct PendingEntry {
    request: PendingPairing,
    decision: oneshot::Sender<bool>,
}

/// Handle for a registered pairing request. Registering (listing it for the
/// local approval UI) and waiting for the decision are separate steps so the
/// station can show the request while the initiator is still comparing
/// codes: whichever side approves first, its decision is held in the channel
/// until the other side arrives. Dropping the waiter without waiting leaves
/// the entry listed until it is decided, cancelled, or times out — callers
/// must cancel on early exit.
pub struct DecisionWaiter {
    approvals: PairingApprovals,
    fingerprint: String,
    receiver: Option<oneshot::Receiver<bool>>,
}

impl PairingApprovals {
    /// List the request for local approval immediately. A second request for
    /// the same fingerprint is refused so retries surface as guidance
    /// ("approve or deny it on the other computer") instead of silent
    /// duplicate rows.
    pub async fn register(&self, request: PendingPairing) -> Result<DecisionWaiter> {
        // Opt-in test/integration hook. With it set the request is approved
        // without ever being listed, exactly like the old combined call.
        if std::env::var("THEKVM_AUTO_CONFIRM").ok().as_deref() == Some("1") {
            return Ok(DecisionWaiter {
                approvals: self.clone(),
                fingerprint: request.fingerprint_hex.to_ascii_lowercase(),
                receiver: None,
            });
        }

        let fingerprint = request.fingerprint_hex.to_ascii_lowercase();
        let (decision_tx, decision_rx) = oneshot::channel();
        {
            let mut pending = self.pending.lock().await;
            if pending.len() >= MAX_PENDING_PAIRINGS {
                bail!("too many pending pairing requests");
            }
            if pending.contains_key(&fingerprint) {
                bail!("pairing is already awaiting local approval");
            }
            // Denial freeze (see MAX_PAIRING_REJECTS): a device denied 5
            // times recently must cool off for a minute instead of ringing
            // the station again immediately.
            {
                let mut rejects = self.rejects.lock().await;
                if let Some(record) = rejects.get(&fingerprint) {
                    if record
                        .frozen_until
                        .is_some_and(|until| Instant::now() < until)
                    {
                        bail!(
                            "pairing attempts from this device are paused for 1 minute after repeated denials"
                        );
                    }
                }
                // Opportunistic janitor: drop cooled-off records so the map
                // cannot grow over months of uptime.
                rejects.retain(|_, record| {
                    record
                        .frozen_until
                        .is_some_and(|until| Instant::now() < until)
                        || record.window_started.elapsed() < REJECT_WINDOW
                });
            }
            pending.insert(
                fingerprint.clone(),
                PendingEntry {
                    request,
                    decision: decision_tx,
                },
            );
        }
        Ok(DecisionWaiter {
            approvals: self.clone(),
            fingerprint,
            receiver: Some(decision_rx),
        })
    }

    pub async fn list(&self) -> Vec<PendingPairing> {
        self.pending
            .lock()
            .await
            .values()
            .map(|entry| entry.request.clone())
            .collect()
    }

    pub async fn decide(&self, fingerprint: &str, approved: bool) -> bool {
        let fingerprint = fingerprint.to_ascii_lowercase();
        let removed = self
            .pending
            .lock()
            .await
            .remove(&fingerprint)
            .map(|entry| entry.decision.send(approved).is_ok())
            .unwrap_or(false);
        if removed {
            // Denial accounting (see MAX_PAIRING_REJECTS): approvals clear
            // the count, denials grow it toward the 1-minute freeze.
            let mut rejects = self.rejects.lock().await;
            if approved {
                rejects.remove(&fingerprint);
            } else {
                let now = Instant::now();
                let record = rejects.entry(fingerprint).or_insert(RejectRecord {
                    count: 0,
                    window_started: now,
                    frozen_until: None,
                });
                if record.window_started.elapsed() >= REJECT_WINDOW {
                    record.count = 0;
                    record.window_started = now;
                    record.frozen_until = None;
                }
                record.count += 1;
                if record.count >= MAX_PAIRING_REJECTS {
                    record.frozen_until = Some(now + REJECT_FREEZE);
                }
            }
        }
        removed
    }

    pub async fn cancel(&self, fingerprint: &str) {
        self.pending
            .lock()
            .await
            .remove(&fingerprint.to_ascii_lowercase());
    }
}

/// How long one inbound link waits for the local human: a link is a tap,
/// not a code ceremony, so this is far shorter than pairing — but long
/// enough that a user who stepped away hears "no answer" instead of the
/// initiator hanging forever. Expiry denies loudly.
const LINK_APPROVAL_TIMEOUT: Duration = Duration::from_secs(150);
/// A pairing IS a link approval for the link born right after it: the
/// human approved this exact device seconds ago, so the first link epoch
/// inside this window passes silently instead of popping a second
/// approval for the same decision.
const PAIRING_LINK_GRACE: Duration = Duration::from_secs(120);
/// Approved epochs are remembered (retries and the dial-back on the same
/// epoch never prompt again) but not forever: entries older than a day
/// are pruned, and the set is capped so months of uptime cannot grow it.
const APPROVED_LINK_TTL: Duration = Duration::from_secs(24 * 60 * 60);
const APPROVED_LINK_CAP: usize = 512;

/// In-memory link-approval queue owned by the running daemon. Pairing
/// trust alone never opens a link: every fresh link epoch from a paired
/// peer waits here until the local user allows or denies it, and no
/// input flows before that decision.
#[derive(Clone, Default)]
pub struct LinkApprovals {
    pending: Arc<tokio::sync::Mutex<BTreeMap<(String, u64), PendingLinkEntry>>>,
    approved: Arc<tokio::sync::Mutex<std::collections::HashMap<(String, u64), Instant>>>,
    rejects: Arc<tokio::sync::Mutex<std::collections::HashMap<String, RejectRecord>>>,
    paired_at: Arc<tokio::sync::Mutex<std::collections::HashMap<String, Instant>>>,
}

/// Bound on queued link prompts. A paired device can mint a new epoch per
/// dial, so without a cap it could park unbounded approval state (and a
/// wall of cards) in the desktop app; real links never need more than a
/// handful of simultaneous halves.
const MAX_PENDING_LINKS: usize = 16;

struct PendingLinkEntry {
    request: PendingLink,
    decision: oneshot::Sender<bool>,
}

/// Process-global link approvals (see [`LinkApprovals`]): the network
/// session task and the local control server must share one queue without
/// re-plumbing every server signature — the same shape as the daemon's
/// other cross-cutting registries.
pub fn link_approvals() -> LinkApprovals {
    static LINKS: std::sync::OnceLock<LinkApprovals> = std::sync::OnceLock::new();
    LINKS.get_or_init(LinkApprovals::default).clone()
}

impl LinkApprovals {
    /// Queue one inbound link for local approval. Epoch-less sessions
    /// never queue (fixed/admin paths carry no epoch to approve).
    /// A repeated denial freezes the device for a minute (same rule as
    /// pairing denials), and a second request for a queued epoch is
    /// refused so retries surface as guidance instead of silent rows.
    pub async fn register(&self, request: PendingLink) -> Result<LinkDecisionWaiter> {
        let fingerprint = request.fingerprint_hex.to_ascii_lowercase();
        let Some(link_id) = request.link_id else {
            bail!("epoch-less links never queue for approval");
        };
        let key = (fingerprint, link_id);
        let (decision_tx, decision_rx) = oneshot::channel();
        {
            let mut pending = self.pending.lock().await;
            if pending.len() >= MAX_PENDING_LINKS {
                bail!("too many pending link approvals");
            }
            if pending.contains_key(&key) {
                bail!("link is already awaiting local approval");
            }
            {
                let mut rejects = self.rejects.lock().await;
                if let Some(record) = rejects.get(&key.0) {
                    if record
                        .frozen_until
                        .is_some_and(|until| Instant::now() < until)
                    {
                        bail!(
                            "link attempts from this device are paused for 1 minute after repeated denials"
                        );
                    }
                }
                rejects.retain(|_, record| {
                    record
                        .frozen_until
                        .is_some_and(|until| Instant::now() < until)
                        || record.window_started.elapsed() < REJECT_WINDOW
                });
            }
            pending.insert(
                key.clone(),
                PendingLinkEntry {
                    request,
                    decision: decision_tx,
                },
            );
        }
        Ok(LinkDecisionWaiter {
            approvals: self.clone(),
            key,
            receiver: Some(decision_rx),
        })
    }

    pub async fn list(&self) -> Vec<PendingLink> {
        self.pending
            .lock()
            .await
            .values()
            .map(|entry| entry.request.clone())
            .collect()
    }

    /// Decide one queued link. Approvals remember the epoch (retries and
    /// the dial-back pass silently) and clear the denial count; denials
    /// grow it toward the 1-minute freeze.
    pub async fn decide(&self, fingerprint: &str, link_id: u64, approved: bool) -> bool {
        let key = (fingerprint.to_ascii_lowercase(), link_id);
        let removed = self
            .pending
            .lock()
            .await
            .remove(&key)
            .map(|entry| entry.decision.send(approved).is_ok())
            .unwrap_or(false);
        if removed {
            if approved {
                self.approved
                    .lock()
                    .await
                    .insert(key.clone(), Instant::now());
                self.prune_approved().await;
                self.rejects.lock().await.remove(&key.0);
            } else {
                let mut rejects = self.rejects.lock().await;
                let now = Instant::now();
                let record = rejects.entry(key.0).or_insert(RejectRecord {
                    count: 0,
                    window_started: now,
                    frozen_until: None,
                });
                if record.window_started.elapsed() >= REJECT_WINDOW {
                    record.count = 0;
                    record.window_started = now;
                    record.frozen_until = None;
                }
                record.count += 1;
                if record.count >= MAX_PAIRING_REJECTS {
                    record.frozen_until = Some(now + REJECT_FREEZE);
                }
            }
        }
        removed
    }

    /// True when this exact epoch was approved (or auto-passed) before.
    /// Prunes day-old entries on the way so the set stays bounded.
    pub async fn is_approved(&self, fingerprint: &str, link_id: u64) -> bool {
        self.prune_approved().await;
        self.approved
            .lock()
            .await
            .contains_key(&(fingerprint.to_ascii_lowercase(), link_id))
    }

    async fn prune_approved(&self) {
        let mut approved = self.approved.lock().await;
        approved.retain(|_, when| when.elapsed() < APPROVED_LINK_TTL);
        if approved.len() > APPROVED_LINK_CAP {
            approved.clear();
        }
    }

    /// Record a completed pairing: the link born from it inside
    /// PAIRING_LINK_GRACE passes silently (the human approved this exact
    /// device seconds ago — no second popup for the same decision).
    pub async fn note_paired(&self, fingerprint: &str) {
        let mut paired = self.paired_at.lock().await;
        paired.insert(fingerprint.to_ascii_lowercase(), Instant::now());
        paired.retain(|_, when| when.elapsed() < PAIRING_LINK_GRACE);
    }

    pub async fn recently_paired(&self, fingerprint: &str) -> bool {
        self.paired_at
            .lock()
            .await
            .get(&fingerprint.to_ascii_lowercase())
            .is_some_and(|when| when.elapsed() < PAIRING_LINK_GRACE)
    }

    /// Forget every approval for one epoch (Disconnect bans it) or one
    /// device (hang-up / unpair): the next dial prompts again.
    pub async fn revoke_epoch(&self, link_id: u64) {
        self.approved
            .lock()
            .await
            .retain(|(_, epoch), _| *epoch != link_id);
        self.pending
            .lock()
            .await
            .retain(|(_, epoch), _| *epoch != link_id);
    }

    pub async fn revoke_peer(&self, fingerprint: &str) {
        let fingerprint = fingerprint.to_ascii_lowercase();
        self.approved
            .lock()
            .await
            .retain(|(fp, _), _| *fp != fingerprint);
        self.pending
            .lock()
            .await
            .retain(|(fp, _), _| *fp != fingerprint);
    }

    pub async fn cancel(&self, fingerprint: &str, link_id: u64) {
        self.pending
            .lock()
            .await
            .remove(&(fingerprint.to_ascii_lowercase(), link_id));
    }
}

/// Handle for one queued link approval. Registering (listing it for the
/// local approval UI) and waiting for the decision are separate steps so
/// the station can show the request while the initiator still dials.
pub struct LinkDecisionWaiter {
    approvals: LinkApprovals,
    key: (String, u64),
    receiver: Option<oneshot::Receiver<bool>>,
}

impl LinkDecisionWaiter {
    /// Wait for the local decision (up to LINK_APPROVAL_TIMEOUT).
    /// Expiry denies: the initiator hears "no answer" and its child
    /// exits instead of hanging on a silent stream.
    pub async fn wait(mut self) -> Result<bool> {
        let Some(receiver) = self.receiver.take() else {
            return Ok(true);
        };
        let key = std::mem::take(&mut self.key);
        let decision = match tokio::time::timeout(LINK_APPROVAL_TIMEOUT, receiver).await {
            Ok(Ok(approved)) => approved,
            Ok(Err(_)) => false,
            Err(_) => false,
        };
        self.approvals.pending.lock().await.remove(&key);
        Ok(decision)
    }
}

impl DecisionWaiter {
    /// Wait for the local decision (up to the approval timeout). Works no
    /// matter which side approved first: an early local decision is already
    /// sitting in the channel when this runs.
    pub async fn wait(mut self) -> Result<bool> {
        let Some(receiver) = self.receiver.take() else {
            return Ok(true);
        };
        let fingerprint = std::mem::take(&mut self.fingerprint);
        let decision = match tokio::time::timeout(PAIRING_APPROVAL_TIMEOUT, receiver).await {
            Ok(Ok(approved)) => approved,
            Ok(Err(_)) | Err(_) => false,
        };
        self.approvals.pending.lock().await.remove(&fingerprint);
        Ok(decision)
    }

    /// Drop a request that will never complete (initiator vanished, protocol
    /// error) so it stops occupying the approval list.
    pub async fn cancel(&self) {
        self.approvals.cancel(&self.fingerprint).await;
    }
}

pub async fn request(_data_dir: PathBuf, request: ControlRequest) -> Result<ControlResponse> {
    #[cfg(unix)]
    let mut stream = tokio::net::UnixStream::connect(unix_socket_path(&_data_dir))
        .await
        .context("connect daemon control socket")?;

    #[cfg(target_os = "windows")]
    let pipe = kvm_protocol::control::windows_control_pipe();
    #[cfg(target_os = "windows")]
    let mut stream = {
        const ERROR_PIPE_BUSY: i32 = 231;
        let deadline = std::time::Instant::now() + std::time::Duration::from_millis(1_000);
        loop {
            // The open itself is bounded in blocking time: when the daemon's
            // accept pool is wedged every instance is busy and a bare
            // `ClientOptions::open` parks the caller forever (that was the
            // `kvm-daemon status` / `configure` hang). Fail loudly instead.
            let attempt = tokio::task::spawn_blocking({
                let pipe = pipe.clone();
                move || tokio::net::windows::named_pipe::ClientOptions::new().open(&pipe)
            });
            let outcome = match tokio::time::timeout(
                std::time::Duration::from_millis(750),
                attempt,
            )
            .await
            {
                Ok(joined) => match joined {
                    Ok(outcome) => outcome,
                    Err(join_error) => {
                        Err(std::io::Error::other(format!(
                            "control pipe opener failed: {join_error}"
                        )))
                    }
                },
                Err(_) => {
                    Err(std::io::Error::new(
                        std::io::ErrorKind::TimedOut,
                        "control pipe open timed out; the daemon control endpoint is not accepting (restart the TheKVM service)",
                    ))
                }
            };
            match outcome {
                Err(error)
                    if error.raw_os_error() == Some(ERROR_PIPE_BUSY)
                        && std::time::Instant::now() < deadline =>
                {
                    tokio::time::sleep(std::time::Duration::from_millis(20)).await;
                }
                outcome => break outcome.context("connect daemon control pipe")?,
            }
        }
    };

    #[cfg(not(any(unix, target_os = "windows")))]
    {
        let _ = (data_dir, request);
        anyhow::bail!("local daemon control is not available on this operating system");
    }

    kvm_protocol::control::write_request(&mut stream, &request).await?;
    kvm_protocol::control::read_response(&mut stream)
        .await?
        .context("daemon closed control connection")
}

#[allow(clippy::too_many_arguments)]
pub async fn run_server(
    data_dir: PathBuf,
    config: SharedConfig,
    peers: SharedPeers,
    active_sessions: Arc<AtomicUsize>,
    fingerprint: String,
    started: Arc<Instant>,
    revoked_peers: tokio::sync::broadcast::Sender<String>,
    pairing_approvals: PairingApprovals,
) -> Result<()> {
    #[cfg(unix)]
    {
        run_unix_server(
            data_dir,
            config,
            peers,
            active_sessions,
            fingerprint,
            started,
            revoked_peers.clone(),
            pairing_approvals,
        )
        .await
    }
    #[cfg(target_os = "windows")]
    {
        run_windows_server(
            data_dir,
            config,
            peers,
            active_sessions,
            fingerprint,
            started,
            revoked_peers.clone(),
            pairing_approvals,
        )
        .await
    }
    #[cfg(not(any(unix, target_os = "windows")))]
    {
        let _ = (
            data_dir,
            config,
            peers,
            active_sessions,
            fingerprint,
            started,
            revoked_peers,
            pairing_approvals,
        );
        tracing::warn!("local daemon control is not available on this operating system");
        crate::service::shutdown_notifier().notified().await;
        Ok(())
    }
}

#[allow(clippy::too_many_arguments)]
async fn handle_connection<S>(
    mut stream: S,
    data_dir: PathBuf,
    config: SharedConfig,
    peers: SharedPeers,
    active_sessions: Arc<AtomicUsize>,
    fingerprint: String,
    started: Arc<Instant>,
    revoked_peers: tokio::sync::broadcast::Sender<String>,
    pairing_approvals: PairingApprovals,
    instance_lease: Arc<std::sync::atomic::AtomicBool>,
    // PID of the control-socket client (Unix SO_PEERCRED), when known.
    // The login handoff uses it to tell the app's dial-back child from
    // the pre-login child's own reconnects.
    peer_pid: Option<i32>,
) -> Result<()>
where
    S: AsyncRead + AsyncWrite + Unpin,
{
    // Bound the wait for the first frame: a client that connects and never
    // writes pins its pipe instance forever, and once the daemon exhausted
    // its instance pool the whole control endpoint went silent (this was
    // the root of the "daemon not accepting" disease). Ten seconds is far
    // longer than any legit frame write and short enough to reclaim the
    // instance. Parse errors still propagate; a silent client just gets
    // dropped and the pool recovers.
    // Windows pipes are the scarce resource (64 instances machine-wide):
    // a legit first frame is written immediately after connect, so 4s is
    // generous there and reclaims a silent client's instance four times
    // faster than the Unix default — a wedged client retrying every
    // couple of seconds could otherwise stack enough silent instances
    // to busy out the whole endpoint (the long-uptime 231 storm).
    #[cfg(target_os = "windows")]
    const FIRST_FRAME_TIMEOUT: Duration = Duration::from_secs(4);
    #[cfg(not(target_os = "windows"))]
    const FIRST_FRAME_TIMEOUT: Duration = Duration::from_secs(10);
    let request = match tokio::time::timeout(FIRST_FRAME_TIMEOUT, read_request(&mut stream)).await {
        Ok(result) => result?,
        Err(_) => return Ok(()),
    };
    let Some(request) = request else {
        return Ok(());
    };
    // Presence and link leases legitimately hold their pipe instance for
    // the whole life of the app or of a supervised link child, so the
    // instance watchdog (see `watch_control_handler`) never reaps them.
    // Everything else must answer inside the hard limit below.
    if matches!(
        request,
        ControlRequest::PresenceLease | ControlRequest::LinkLease { .. }
    ) {
        instance_lease.store(true, std::sync::atomic::Ordering::Relaxed);
    }
    // Presence fallback for apps that predate the presence lease: they
    // poll the device lists every second, and that poll is valid evidence
    // an app is running on this machine (see service::note_ui_contact).
    // Status is deliberately excluded — the daemon itself polls Status
    // while a link runs, and that must never pass for a running app.
    if matches!(
        request,
        ControlRequest::ListPeers
            | ControlRequest::ListPendingPairings
            | ControlRequest::ListPendingLinks
    ) {
        crate::service::note_ui_contact();
    }
    let response = match request {
        // Persistent presence lease (see the lifecycle section in
        // service.rs): the desktop app holds this connection for its
        // whole life; EOF or silence means it is gone, and everything it
        // was holding is hung up. Handled inline because it answers many
        // frames on one connection, unlike every other request.
        ControlRequest::PresenceLease => {
            let id = crate::service::presence_begin();
            // Resume controllers only on genuine first app launch per
            // PROCESS lifetime — not on every reconnect/wake. Every
            // presence-lease re-acquisition used to re-arm every peer,
            // which resurrected explicitly Disconnected/quit links on any
            // transient lease flap.
            static PRESENCE_ONCE: std::sync::Once = std::sync::Once::new();
            PRESENCE_ONCE.call_once(|| {
                crate::service::resume_all_controllers();
            });
            write_response(
                &mut stream,
                &ControlResponse::Applied {
                    restart_required: false,
                },
            )
            .await?;
            let silence_limit = crate::service::lease_silence_limit();
            // Any other frame, EOF, read error, or silence ends the lease:
            // the while-let condition is exactly that test.
            while let Ok(Ok(Some(ControlRequest::PresencePing))) =
                tokio::time::timeout(silence_limit, read_request(&mut stream)).await
            {
                if !crate::service::presence_touch(id) {
                    break;
                }
                if write_response(
                    &mut stream,
                    &ControlResponse::Applied {
                        restart_required: false,
                    },
                )
                .await
                .is_err()
                {
                    break;
                }
            }
            if crate::service::presence_end(id) {
                tracing::info!("desktop app presence lease ended (logout, restart, or close)");
            }
            return Ok(());
        }
        // Persistent outbound-link lease: tracks whether a supervised
        // `connect` child currently owns the outbound link. Explicit user
        // Disconnects and Tray Quit call `DisconnectLink` directly; EOF
        // here (reboot, shutdown, logout, or epoch tie-break replacement)
        // simply releases the lease slot without banning the link or
        // sending `LinkEnded` to the peer.
        ControlRequest::LinkLease {
            fingerprint_hex,
            address,
            link_id,
        } => {
            if !is_fingerprint(&fingerprint_hex) {
                write_response(
                    &mut stream,
                    &ControlResponse::Error {
                        message: "peer fingerprint must contain 64 hexadecimal characters".into(),
                    },
                )
                .await?;
                return Ok(());
            }
            let fingerprint_hex = fingerprint_hex.to_ascii_lowercase();
            let id = crate::service::lease_begin(&fingerprint_hex, &address, link_id, peer_pid);
            write_response(
                &mut stream,
                &ControlResponse::Applied {
                    restart_required: false,
                },
            )
            .await?;
            let silence_limit = crate::service::lease_silence_limit();
            while let Ok(Ok(Some(ControlRequest::LinkLeasePing))) =
                tokio::time::timeout(silence_limit, read_request(&mut stream)).await
            {
                if !crate::service::lease_touch(&fingerprint_hex, link_id, id) {
                    break;
                }
                if write_response(
                    &mut stream,
                    &ControlResponse::Applied {
                        restart_required: false,
                    },
                )
                .await
                .is_err()
                {
                    break;
                }
            }
            if let Some(lease) = crate::service::lease_end(&fingerprint_hex, link_id, id) {
                tracing::info!(
                    peer = %lease.fingerprint_hex,
                    link_id = ?lease.link_id,
                    "supervised link child exited; hanging the whole link up on both sides"
                );
                // The supervised child IS the link: it died because the app
                // was quit or killed (or the peer already ended it), so ban
                // the epoch, drop the peer's inbound sessions here, tell the
                // peer, and stand this daemon's controller down — a killed
                // app must never leave a live link, and nothing may
                // resurrect it until a fresh explicit Connect.
                // Already-ended epochs (an earlier teardown, or a stale
                // lease row finally reaping) are skipped: re-running the
                // teardown only spams the journal.
                let already_ended = lease.link_id.is_some_and(crate::service::link_ended);
                if !already_ended {
                    crate::service::teardown_link(
                        &data_dir,
                        Some(&lease.fingerprint_hex),
                        Some(&lease.address),
                        lease.link_id,
                        "link-child-exit",
                    )
                    .await;
                    // No local controller pause here: this daemon's own
                    // controller is already gated on "nobody logged in and
                    // no app", and the peer stands down via the LinkEnded
                    // above. Pausing locally would fight a legitimate
                    // relaunch, whose fresh presence lease lands before the
                    // dead child's trailing EOF.
                }
            }
            return Ok(());
        }
        ControlRequest::LinkLeasePing => ControlResponse::Error {
            message: "link lease ping outside an open lease".into(),
        },
        // Spawn one SYSTEM capture helper for a supervised connect
        // child's sender capture (see the request docs): foreground
        // integrity (UIPI) otherwise blinds the child's own hooks
        // whenever an elevated window is focused. spawn_helper itself
        // is the authority — from a Session-0 SYSTEM service it creates
        // the winlogon-token helper; from a portable user daemon it
        // fails fast and the caller falls back to in-process capture.
        // Blocking process creation rides spawn_blocking so the
        // control loop never parks on it.
        ControlRequest::SpawnCaptureHelper {
            port,
            token,
            desktop,
        } => {
            #[cfg(target_os = "windows")]
            {
                match tokio::task::spawn_blocking(move || {
                    crate::windows_helper::spawn_capture_helper_on_behalf(port, &token, &desktop)
                        .map_err(|error| format!("{error:#}"))
                })
                .await
                {
                    Ok(Ok(())) => ControlResponse::Applied {
                        restart_required: false,
                    },
                    Ok(Err(message)) => ControlResponse::Error { message },
                    Err(join_error) => ControlResponse::Error {
                        message: format!("capture helper spawn task failed: {join_error}"),
                    },
                }
            }
            #[cfg(not(target_os = "windows"))]
            {
                let _ = (port, token, desktop);
                ControlResponse::Error {
                    message: "SYSTEM capture helpers are Windows-only".into(),
                }
            }
        }
        ControlRequest::PresencePing => ControlResponse::Error {
            message: "presence ping outside an open presence lease".into(),
        },
        ControlRequest::DisconnectLink {
            fingerprint_hex,
            address,
            link_id,
        } => {
            // Verified facts from the child's lease first: it carries the
            // peer fingerprint the handshake proved (never a book guess),
            // and removing it here makes the child's later EOF a no-op
            // instead of a second teardown.
            let lease = crate::service::take_lease(link_id, address.as_deref());
            let fingerprint_hex = fingerprint_hex
                .filter(|fingerprint| is_fingerprint(fingerprint))
                .map(|fingerprint| fingerprint.to_ascii_lowercase())
                .or_else(|| lease.as_ref().map(|lease| lease.fingerprint_hex.clone()));
            let address = address.or_else(|| lease.as_ref().map(|lease| lease.address.clone()));
            let link_id = link_id.or_else(|| lease.as_ref().and_then(|lease| lease.link_id));
            if fingerprint_hex.is_none() && address.is_none() && link_id.is_none() {
                ControlResponse::Error {
                    message: "disconnect needs a peer fingerprint, address, or link epoch".into(),
                }
            } else {
                crate::service::teardown_link(
                    &data_dir,
                    fingerprint_hex.as_deref(),
                    address.as_deref(),
                    link_id,
                    "disconnect",
                )
                .await;
                // A deliberate local Disconnect also stands this daemon's
                // controller down for that peer: nothing re-dials them until
                // a fresh explicit Connect (which clears the pause).
                if let Some(fingerprint) = fingerprint_hex.as_deref() {
                    crate::service::pause_peer_controller(fingerprint);
                    crate::service::mark_disconnected(fingerprint);
                }
                ControlResponse::Disconnected {
                    fingerprint_hex,
                    link_id,
                }
            }
        }
        ControlRequest::StopService => {
            // "Quit TheKVM": full teardown. End every link this machine
            // could carry (ban epochs, drop inbound sessions, notify the
            // peers), stand this machine's controller down, then stop and
            // disable the background service so nothing on this computer can
            // drive or be driven until the service is started again. The
            // reply is written before the service stops so the caller never
            // blocks on a dying daemon.
            let inbound = crate::service::list_inbound_links();
            for session in &inbound {
                crate::service::teardown_link(
                    &data_dir,
                    Some(&session.fingerprint_hex),
                    Some(&session.address),
                    session.link_id,
                    "stop-service",
                )
                .await;
                let _ = crate::service::drop_inbound_link(&session.fingerprint_hex);
            }
            // Stand every pinned controller down so nothing re-dials between
            // the teardown and the service going away.
            {
                let book = peers.read().await;
                for peer in &book.peers {
                    crate::service::pause_peer_controller(&peer.fingerprint_hex);
                }
            }
            crate::service::audit_event(
                &data_dir,
                "stop-service requested by local app; service will disable and stop itself",
            );
            // Reply first; the service disables and stops right after.
            let dir = data_dir.clone();
            tokio::spawn(async move {
                tokio::time::sleep(Duration::from_millis(250)).await;
                if let Err(error) = stop_and_disable_service(&dir).await {
                    tracing::warn!(
                        ?error,
                        "stop-service: could not disable the background service"
                    );
                }
                // The service is on its way out; wake the main loop.
                crate::service::shutdown_notifier().notify_one();
            });
            ControlResponse::Applied {
                restart_required: true,
            }
        }
        ControlRequest::Status => {
            let current = config.read().await.clone();
            let peer_count = peers.read().await.peers.len();
            let prelogin = crate::service::prelogin_link();
            let now_secs = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap_or_default()
                .as_secs();
            ControlResponse::Status(DaemonStatus {
                node_name: current.device_name,
                pairing_code: kvm_protocol::pairing::station_pairing_code(&fingerprint, now_secs),
                fingerprint_hex: fingerprint,
                listen_port: current.listen_port,
                mode: current.mode,
                allow_lock_screen_control: current.allow_lock_screen_control,
                allow_prelogin_auto_connect: current.allow_prelogin_auto_connect,
                // Advertise the epoch even when the child's lease has not
                // (or no longer) registered: the desktop app only needs the
                // epoch to arm on it, and a missing fingerprint just means
                // the caller trusts the inbound peer instead.
                prelogin_link_id: crate::service::prelogin_link_id(),
                prelogin_peer_fingerprint: prelogin.map(|(_, fingerprint)| fingerprint),
                auto_connect_address: current.auto_connect_address,
                auto_connect_enabled: current.auto_connect_enabled,
                controller_paused_peers: crate::service::paused_peer_list(),
                clipboard_enabled: current.clipboard_enabled,
                clipboard_max_mb: current.clipboard_max_mb,
                edge_mode: current.edge_mode,
                transport: current.transport,
                reverse_scroll: current.reverse_scroll,
                idle_home_secs: current.idle_home_secs,
                auto_discover: current.auto_discover,
                double_edge_style: current.double_edge_style,
                manual_control_enabled: current.manual_control_enabled,
                hotkey_switch_enabled: current.hotkey_switch_enabled,
                peer_count,
                active_session_count: active_sessions.load(std::sync::atomic::Ordering::Relaxed),
                sessions: crate::service::list_inbound_links(),
                peer_ended_links: crate::service::peer_ended_links(),
                recent_inbound: crate::service::recent_inbound_links(),
                uptime_seconds: started.elapsed().as_secs(),
            })
        }
        ControlRequest::GetConfig => ControlResponse::Config(config.read().await.clone()),
        ControlRequest::ClipboardPoll {
            last_seen_revision,
            next_index,
            wait_ms,
        } => {
            let clipboard_enabled = config.read().await.clipboard_enabled;
            crate::service::await_inbound_clipboard(
                last_seen_revision,
                next_index,
                wait_ms,
                clipboard_enabled,
            )
            .await
        }
        ControlRequest::ClipboardOffer {
            generation,
            kind,
            total_chunks,
            index,
            data,
            width,
            height,
        } => crate::service::submit_local_clipboard_chunk(
            generation,
            kind,
            total_chunks,
            index,
            data,
            width,
            height,
        ),
        ControlRequest::ClipboardStash {
            generation,
            kind,
            total_chunks,
            index,
            data,
            width,
            height,
        } => crate::service::submit_inbound_clipboard_stash_chunk(
            generation,
            kind,
            total_chunks,
            index,
            data,
            width,
            height,
        ),
        ControlRequest::Pair {
            address,
            expected_fingerprint_hex,
        } => match crate::service::pair_for_daemon(
            &address,
            &expected_fingerprint_hex,
            peers.clone(),
        )
        .await
        {
            Ok(fingerprint_hex) => ControlResponse::Paired { fingerprint_hex },
            Err(error) => ControlResponse::Error {
                message: format!("pairing failed: {error}"),
            },
        },
        ControlRequest::ListPeers => ControlResponse::Peers(peers.read().await.peers.clone()),
        ControlRequest::ListPendingPairings => {
            ControlResponse::PendingPairings(pairing_approvals.list().await)
        }
        ControlRequest::ApprovePairing { fingerprint_hex } => {
            if !is_fingerprint(&fingerprint_hex) {
                ControlResponse::Error {
                    message: "peer fingerprint must contain 64 hexadecimal characters".into(),
                }
            } else {
                let fingerprint_hex = fingerprint_hex.to_ascii_lowercase();
                if pairing_approvals.decide(&fingerprint_hex, true).await {
                    crate::service::audit_event(
                        &data_dir,
                        &format!("pairing-approved fingerprint={fingerprint_hex}"),
                    );
                    ControlResponse::PairingApproved { fingerprint_hex }
                } else {
                    ControlResponse::Error {
                        message: "pending pairing request was not found".into(),
                    }
                }
            }
        }
        ControlRequest::RejectPairing { fingerprint_hex } => {
            if !is_fingerprint(&fingerprint_hex) {
                ControlResponse::Error {
                    message: "peer fingerprint must contain 64 hexadecimal characters".into(),
                }
            } else {
                let fingerprint_hex = fingerprint_hex.to_ascii_lowercase();
                if pairing_approvals.decide(&fingerprint_hex, false).await {
                    crate::service::audit_event(
                        &data_dir,
                        &format!("pairing-rejected fingerprint={fingerprint_hex}"),
                    );
                    ControlResponse::PairingRejected { fingerprint_hex }
                } else {
                    ControlResponse::Error {
                        message: "pending pairing request was not found".into(),
                    }
                }
            }
        }
        ControlRequest::ListPendingLinks => {
            ControlResponse::PendingLinks(link_approvals().list().await)
        }
        ControlRequest::ApproveLink {
            fingerprint_hex,
            link_id,
        } => {
            if !is_fingerprint(&fingerprint_hex) {
                ControlResponse::Error {
                    message: "peer fingerprint must contain 64 hexadecimal characters".into(),
                }
            } else if link_id.is_none() {
                ControlResponse::Error {
                    message: "epoch-less links never queue for approval".into(),
                }
            } else {
                let fingerprint_hex = fingerprint_hex.to_ascii_lowercase();
                let link_id = link_id.unwrap_or(0);
                // One minted epoch names exactly one peer. The UI's own
                // dial-back shortcut matches on the epoch alone, so an
                // approval carrying an epoch this machine minted for a
                // DIFFERENT computer must never pass — otherwise any paired
                // device that learned the epoch could ride our initiation.
                let foreign_epoch = crate::service::outbound_epoch_owner(link_id)
                    .is_some_and(|owner| owner != fingerprint_hex);
                if foreign_epoch {
                    crate::service::audit_event(
                        &data_dir,
                        &format!(
                            "link-approve-refused fingerprint={fingerprint_hex} link_id={link_id} reason=epoch_owned_by_other_peer"
                        ),
                    );
                    ControlResponse::Error {
                        message: "that link epoch belongs to a different computer".into(),
                    }
                } else if link_approvals()
                    .decide(&fingerprint_hex, link_id, true)
                    .await
                {
                    crate::service::audit_event(
                        &data_dir,
                        &format!("link-approved fingerprint={fingerprint_hex} link_id={link_id}"),
                    );
                    ControlResponse::LinkApproved {
                        fingerprint_hex,
                        link_id: Some(link_id),
                    }
                } else {
                    ControlResponse::Error {
                        message: "pending link request was not found".into(),
                    }
                }
            }
        }
        ControlRequest::RejectLink {
            fingerprint_hex,
            link_id,
        } => {
            if !is_fingerprint(&fingerprint_hex) {
                ControlResponse::Error {
                    message: "peer fingerprint must contain 64 hexadecimal characters".into(),
                }
            } else if link_id.is_none() {
                ControlResponse::Error {
                    message: "epoch-less links never queue for approval".into(),
                }
            } else {
                let fingerprint_hex = fingerprint_hex.to_ascii_lowercase();
                let link_id = link_id.unwrap_or(0);
                if link_approvals()
                    .decide(&fingerprint_hex, link_id, false)
                    .await
                {
                    crate::service::audit_event(
                        &data_dir,
                        &format!("link-rejected fingerprint={fingerprint_hex} link_id={link_id}"),
                    );
                    ControlResponse::LinkRejected {
                        fingerprint_hex,
                        link_id: Some(link_id),
                    }
                } else {
                    ControlResponse::Error {
                        message: "pending link request was not found".into(),
                    }
                }
            }
        }
        ControlRequest::Unpair { fingerprint_hex } => {
            if !is_fingerprint(&fingerprint_hex) {
                ControlResponse::Error {
                    message: "peer fingerprint must contain 64 hexadecimal characters".into(),
                }
            } else {
                let fingerprint_hex = fingerprint_hex.to_ascii_lowercase();
                match peers.write().await.unpin(&fingerprint_hex) {
                    Ok(true) => {
                        let _ = revoked_peers.send(fingerprint_hex.clone());
                        // Trust gone means approvals gone too: a revoked
                        // device must prompt again even on a live epoch.
                        link_approvals().revoke_peer(&fingerprint_hex).await;
                        crate::service::audit_event(
                            &data_dir,
                            &format!("peer-revoked fingerprint={fingerprint_hex}"),
                        );
                        ControlResponse::Unpaired { fingerprint_hex }
                    }
                    Ok(false) => ControlResponse::Error {
                        message: "peer fingerprint was not paired".into(),
                    },
                    Err(error) => ControlResponse::Error {
                        message: format!("revoking peer failed: {error}"),
                    },
                }
            }
        }
        ControlRequest::DropSession { fingerprint_hex } => {
            if !is_fingerprint(&fingerprint_hex) {
                ControlResponse::Error {
                    message: "peer fingerprint must contain 64 hexadecimal characters".into(),
                }
            } else {
                let fingerprint_hex = fingerprint_hex.to_ascii_lowercase();
                // Dropping the episode alone was not enough: the driver's
                // child stayed alive at edge-ready and re-drove on the very
                // next mouse push. End the whole link instead — ban the epoch,
                // drop every inbound session from this peer, forget its
                // approvals, and tell the peer — so both sides go down
                // together, exactly like Disconnect.
                let target = crate::service::list_inbound_links()
                    .into_iter()
                    .find(|session| session.fingerprint_hex == fingerprint_hex);
                crate::service::teardown_link(
                    &data_dir,
                    Some(&fingerprint_hex),
                    target.as_ref().map(|session| session.address.as_str()),
                    target.as_ref().and_then(|session| session.link_id),
                    "station-drop",
                )
                .await;
                let _ = crate::service::drop_inbound_link(&fingerprint_hex);
                link_approvals().revoke_peer(&fingerprint_hex).await;
                // The user just kicked this peer off: our controller must not
                // auto-dial them again until a fresh explicit Connect.
                crate::service::pause_peer_controller(&fingerprint_hex);
                crate::service::mark_disconnected(&fingerprint_hex);
                crate::service::audit_event(
                    &data_dir,
                    &format!("session-dropped-and-link-ended fingerprint={fingerprint_hex}"),
                );
                ControlResponse::SessionDropped { fingerprint_hex }
            }
        }
        // Soft reclaim (see the request docs): signal ONLY the inbound
        // session loop to end. No epoch ban, no approval revoke, no
        // controller pause, no peer notification beyond the session
        // closing under the dialer — a following edge push from the
        // peer simply opens a fresh episode on the same link.
        ControlRequest::DropInboundSession { fingerprint_hex } => {
            if !is_fingerprint(&fingerprint_hex) {
                ControlResponse::Error {
                    message: "peer fingerprint must contain 64 hexadecimal characters".into(),
                }
            } else if crate::service::drop_inbound_link(&fingerprint_hex.to_ascii_lowercase()) {
                tracing::info!(
                    peer = %fingerprint_hex,
                    "inbound session dropped by native reclaim (link kept)"
                );
                ControlResponse::Applied {
                    restart_required: false,
                }
            } else {
                ControlResponse::Error {
                    message: "no live inbound session for this peer".into(),
                }
            }
        }
        ControlRequest::EndLink { link_id } => {
            crate::service::end_link(link_id);
            // A banned epoch must never ride a stale approval back in.
            link_approvals().revoke_epoch(link_id).await;
            crate::service::persist_ended_links(&data_dir);
            crate::service::audit_event(&data_dir, &format!("link-ended link_id={link_id}"));
            ControlResponse::LinkEnded { link_id }
        }
        ControlRequest::NotifyPeerEnded {
            fingerprint_hex,
            link_id,
            address,
        } => {
            if !is_fingerprint(&fingerprint_hex) {
                ControlResponse::Error {
                    message: "peer fingerprint must contain 64 hexadecimal characters".into(),
                }
            } else {
                let fingerprint_hex = fingerprint_hex.to_ascii_lowercase();
                let book = peers.read().await;
                let notified = match address {
                    Some(address) => {
                        crate::service::notify_peer_ended_at(&address, link_id, &data_dir).await
                    }
                    None => {
                        crate::service::notify_peer_ended(
                            &book,
                            &fingerprint_hex,
                            link_id,
                            &data_dir,
                        )
                        .await
                    }
                };
                match notified {
                    Ok(()) => {
                        crate::service::audit_event(
                            &data_dir,
                            &format!(
                                "link-end-notified peer={fingerprint_hex} link_id={link_id:?}"
                            ),
                        );
                        ControlResponse::PeerNotified { fingerprint_hex }
                    }
                    Err(error) => {
                        crate::service::audit_event(
                            &data_dir,
                            &format!(
                                "link-end-notify-failed peer={fingerprint_hex} link_id={link_id:?} error={error:#}"
                            ),
                        );
                        ControlResponse::Error {
                            message: format!("peer notify failed: {error:#}"),
                        }
                    }
                }
            }
        }
        ControlRequest::ExportIdentity => {
            match kvm_protocol::pairing::Identity::load_or_create(&data_dir) {
                Ok(identity) => {
                    // Audited: the supervised child needs the daemon identity
                    // to present the machine's one fingerprint, but handing a
                    // private key to a local client is exactly the kind of
                    // event a security review must be able to see afterwards.
                    crate::service::audit_event(&data_dir, "identity-exported");
                    ControlResponse::Identity {
                        cert_der_hex: kvm_protocol::pairing::hex_encode(&identity.cert_der),
                        key_der_hex: kvm_protocol::pairing::hex_encode(&identity.key_der),
                    }
                }
                Err(error) => ControlResponse::Error {
                    message: format!("reading daemon identity failed: {error}"),
                },
            }
        }
        ControlRequest::PausePeerController { fingerprint_hex } => {
            if !is_fingerprint(&fingerprint_hex) {
                ControlResponse::Error {
                    message: "peer fingerprint must contain 64 hexadecimal characters".into(),
                }
            } else {
                crate::service::pause_peer_controller(&fingerprint_hex);
                ControlResponse::Applied {
                    restart_required: false,
                }
            }
        }
        ControlRequest::ClearDisconnect { fingerprint_hex } => {
            if !is_fingerprint(&fingerprint_hex) {
                ControlResponse::Error {
                    message: "peer fingerprint must contain 64 hexadecimal characters".into(),
                }
            } else {
                crate::service::clear_disconnect(&fingerprint_hex);
                ControlResponse::Applied {
                    restart_required: false,
                }
            }
        }
        ControlRequest::ResumeControllers => {
            crate::service::resume_all_controllers();
            // A fresh app launch is explicit intent to use the links again.
            crate::service::clear_all_disconnects();
            ControlResponse::Applied {
                restart_required: false,
            }
        }
        ControlRequest::PushMesh { mesh } => {
            // Apply to OURSELVES first: the pusher's own receiver routing
            // must use the new grid immediately, not the stale layout it
            // happened to boot with (until now only peers got it).
            if let Err(error) = crate::service::apply_mesh_config(&mesh, &config).await {
                tracing::warn!(%error, "mesh self-apply failed; peers still pushed");
            }
            // Deliver the shared 5x3 arrangement to every pinned peer that
            // has a dialable address. Best-effort per peer: a peer that is
            // off, unapproved, or link-approval-gated simply misses this
            // push — it applies the same grid on its own when its user
            // opens the grid (identical peer book ⇒ identical cells).
            let targets: Vec<String> = peers
                .read()
                .await
                .peers
                .iter()
                .filter(|peer| peer.address.is_some())
                .map(|peer| peer.fingerprint_hex.clone())
                .collect();
            let mut applied = 0usize;
            let target_count = targets.len();
            for fingerprint in targets {
                let result = {
                    let book = peers.read().await;
                    crate::service::push_mesh_to_peer(&book, &fingerprint, &mesh, &data_dir).await
                };
                match result {
                    Ok(()) => {
                        applied += 1;
                        crate::service::audit_event(
                            &data_dir,
                            &format!(
                                "mesh-config-pushed peer={fingerprint} nodes={}",
                                mesh.screens.len()
                            ),
                        );
                    }
                    Err(error) => {
                        tracing::warn!(%error, peer = %fingerprint, "mesh push to peer failed");
                    }
                }
            }
            tracing::info!(applied, "mesh arrangement push complete");
            if target_count != 0 && applied == 0 {
                // MN-10: never claim success before every node
                // acknowledges. Nodes that are off-line or gated simply
                // re-apply this grid when their user opens it, but the
                // pusher must say so honestly instead of reporting done.
                ControlResponse::Error {
                    message: format!(
                        "Grid saved locally, but 0 of {} computers acknowledged. They will apply it when they next open the grid.",
                        target_count
                    ),
                }
            } else {
                ControlResponse::Applied {
                    restart_required: false,
                }
            }
        }
        ControlRequest::PinPeer {
            fingerprint_hex,
            node_name,
            address,
        } => {
            if !is_fingerprint(&fingerprint_hex) {
                ControlResponse::Error {
                    message: "peer fingerprint must contain 64 hexadecimal characters".into(),
                }
            } else {
                let fingerprint_hex = fingerprint_hex.to_ascii_lowercase();
                let name = node_name
                    .filter(|name| !name.trim().is_empty())
                    .unwrap_or_else(|| format!("peer-{}", &fingerprint_hex[..8]));
                let clean_addr = address
                    .as_deref()
                    .map(str::trim)
                    .filter(|a| !a.is_empty())
                    .map(str::to_owned);
                match peers.write().await.pin_with_address(
                    name,
                    fingerprint_hex.clone(),
                    clean_addr.clone(),
                ) {
                    Ok(()) => {
                        if let Some(addr) = clean_addr {
                            let mut cfg = config.write().await;
                            if cfg.auto_connect_enabled
                                && cfg.mode != kvm_core::Mode::ClientOnly
                                && cfg.auto_connect_address.as_deref() != Some(addr.as_str())
                            {
                                cfg.auto_connect_address = Some(addr);
                                let _ = cfg.save(&data_dir.join("config.json"));
                            }
                        }
                        crate::service::audit_event(
                            &data_dir,
                            &format!("peer-pinned fingerprint={fingerprint_hex}"),
                        );
                        ControlResponse::Pinned { fingerprint_hex }
                    }
                    Err(error) => ControlResponse::Error {
                        message: format!("pinning peer failed: {error}"),
                    },
                }
            }
        }
        ControlRequest::SetPeerSpeeds {
            fingerprint_hex,
            pointer,
            scroll,
            pointer_fine,
            scroll_fine,
            revision,
        } => {
            if !is_fingerprint(&fingerprint_hex) {
                ControlResponse::Error {
                    message: "peer fingerprint must contain 64 hexadecimal characters".into(),
                }
            } else {
                let fingerprint_hex = fingerprint_hex.to_ascii_lowercase();
                let mut book = peers.write().await;
                let (cur_pointer_fine, cur_scroll_fine, cur_revision) =
                    book.peer_speeds_fine(&fingerprint_hex).unwrap_or((
                        kvm_protocol::pairing::SPEED_FINE_NEUTRAL,
                        kvm_protocol::pairing::SPEED_FINE_NEUTRAL,
                        0,
                    ));
                let pointer_fine = pointer_fine
                    .or_else(|| pointer.map(kvm_protocol::pairing::speed_fine_from_step))
                    .unwrap_or(cur_pointer_fine);
                let scroll_fine = scroll_fine
                    .or_else(|| scroll.map(kvm_protocol::pairing::speed_fine_from_step))
                    .unwrap_or(cur_scroll_fine);
                let effective_revision = revision
                    .unwrap_or_else(|| crate::service::speeds_now_revision().max(cur_revision + 1));
                match book.set_peer_speeds_fine(
                    &fingerprint_hex,
                    pointer_fine,
                    scroll_fine,
                    effective_revision,
                ) {
                    Ok(applied) => {
                        if applied {
                            crate::service::bump_speeds_global();
                            crate::service::audit_event(
                                &data_dir,
                                &format!(
                                    "peer-speeds fingerprint={fingerprint_hex} pointer={} scroll={} revision={effective_revision}",
                                    pointer_fine,
                                    scroll_fine,
                                ),
                            );
                        }
                        ControlResponse::Peers(book.peers.clone())
                    }
                    Err(error) => ControlResponse::Error {
                        message: format!("setting peer speeds failed: {error}"),
                    },
                }
            }
        }
        ControlRequest::SetConfig {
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
        } => {
            if listen_port == Some(0) {
                ControlResponse::Error {
                    message: "listen port must be non-zero".into(),
                }
            } else if clear_auto_connect && auto_connect_address.is_some() {
                ControlResponse::Error {
                    message: "auto-connect address cannot be set and cleared together".into(),
                }
            } else {
                let mut current = config.write().await;
                if listen_port.is_some_and(|port| port != current.listen_port) {
                    ControlResponse::Error {
                        message: "changing the listener port requires restarting the daemon".into(),
                    }
                } else {
                    // Persist the candidate before publishing it to the running
                    // daemon. That prevents an I/O failure from leaving the live
                    // policy different from the configuration on disk.
                    let mut updated = current.clone();
                    if let Some(device_name) = device_name {
                        updated.device_name = device_name.trim().to_owned();
                    }
                    if let Some(mode) = mode {
                        updated.mode = mode;
                        if mode == kvm_core::Mode::ClientOnly {
                            updated.auto_connect_address = None;
                        }
                    }
                    if let Some(allow_lock_screen_control) = allow_lock_screen_control {
                        updated.allow_lock_screen_control = allow_lock_screen_control;
                    }
                    if let Some(allow_prelogin_auto_connect) = allow_prelogin_auto_connect {
                        updated.allow_prelogin_auto_connect = allow_prelogin_auto_connect;
                    }
                    if let Some(auto_enabled) = auto_connect_enabled {
                        updated.auto_connect_enabled = auto_enabled;
                    }
                    if let Some(hotkey_enabled) = hotkey_switch_enabled {
                        updated.hotkey_switch_enabled = hotkey_enabled;
                    }
                    if clear_auto_connect {
                        updated.auto_connect_address = None;
                    } else if let Some(address) = auto_connect_address {
                        if address.trim().is_empty() {
                            return write_response(
                                &mut stream,
                                &ControlResponse::Error {
                                    message: "auto-connect address cannot be empty".into(),
                                },
                            )
                            .await
                            .map_err(Into::into);
                        }
                        if updated.mode != kvm_core::Mode::ClientOnly {
                            updated.auto_connect_address = Some(address.trim().to_owned());
                        }
                    }
                    if let Some(enabled) = clipboard_enabled {
                        updated.clipboard_enabled = enabled;
                    }
                    if let Some(max_mb) = clipboard_max_mb {
                        if max_mb == 0 || max_mb > kvm_core::config::MAX_CLIPBOARD_MAX_MB {
                            return write_response(
                                &mut stream,
                                &ControlResponse::Error {
                                    message: format!(
                                        "clipboard limit must be 1..={} MB",
                                        kvm_core::config::MAX_CLIPBOARD_MAX_MB
                                    ),
                                },
                            )
                            .await
                            .map_err(Into::into);
                        }
                        updated.clipboard_max_mb = max_mb;
                    }
                    if let Some(edge_mode) = edge_mode {
                        updated.edge_mode = edge_mode;
                    }
                    if let Some(reverse) = reverse_scroll {
                        updated.reverse_scroll = reverse;
                    }
                    if let Some(discover) = auto_discover {
                        updated.auto_discover = discover;
                    }
                    if let Some(style) = double_edge_style {
                        updated.double_edge_style = style;
                    }
                    if let Some(manual) = manual_control_enabled {
                        updated.manual_control_enabled = manual;
                    }
                    if transport.is_some() {
                        // Transport is cemented to UDP: a stale client asking
                        // for QUIC is acknowledged but never honored.
                        updated.transport = kvm_core::TransportProtocol::Udp;
                    }
                    if let Some(layout) = layout {
                        if let Err(error) = layout.validate() {
                            return write_response(
                                &mut stream,
                                &ControlResponse::Error {
                                    message: format!("invalid screen layout: {error}"),
                                },
                            )
                            .await
                            .map_err(Into::into);
                        }
                        updated.layout = layout;
                    }
                    match updated.save(&data_dir.join("config.json")) {
                        Ok(()) => {
                            let restart_required = false;
                            // Audit every applied change with its provenance:
                            // if a mode ever "reverts by itself", this trail
                            // names exactly which writer did it and when.
                            if updated.mode != current.mode {
                                crate::service::audit_event(
                                    &data_dir,
                                    &format!(
                                        "mode {:?} -> {:?} via local control",
                                        current.mode, updated.mode
                                    ),
                                );
                            }
                            if updated.device_name != current.device_name {
                                crate::service::audit_event(
                                    &data_dir,
                                    &format!(
                                        "device renamed {:?} -> {:?} via local control",
                                        current.device_name, updated.device_name
                                    ),
                                );
                            }
                            *current = updated;
                            // Wake live episodes: edge mode/style and the
                            // arrangement apply to running sessions without
                            // a relink (identity fields stay frozen).
                            crate::service::bump_config_revision();
                            ControlResponse::Applied { restart_required }
                        }
                        Err(error) => ControlResponse::Error {
                            message: format!("saving configuration: {error}"),
                        },
                    }
                }
            }
        }
    };
    write_response(&mut stream, &response).await?;
    Ok(())
}

/// Stop and disable the machine's background service. The daemon normally
/// runs as the privileged service account (SYSTEM on Windows, root on
/// Linux), which is exactly what is allowed to stop/disable the service
/// itself. Best effort: failures are logged, not propagated — the caller
/// has already been told `Applied`, and a user-run foreground daemon must
/// never change the service it doesn't own (the commands simply refuse).
async fn stop_and_disable_service(
    #[cfg_attr(target_os = "windows", allow(unused_variables))] data_dir: &std::path::Path,
) -> Result<()> {
    #[cfg(target_os = "windows")]
    {
        // Neutralize the SCM failure actions (restart on failure) first so
        // the stop below is final, then stop the service. From inside the
        // service this is an orderly request; SCM handles a service that
        // stops itself.
        let disable = std::process::Command::new("sc.exe")
            .args(["config", "TheKVM", "start=", "disabled"])
            .output();
        match disable {
            Ok(output) if output.status.success() => {}
            Ok(output) => {
                tracing::warn!(
                    stderr = %String::from_utf8_lossy(&output.stderr).trim(),
                    "sc.exe config TheKVM start= disabled did not succeed"
                );
            }
            Err(error) => {
                tracing::warn!(%error, "sc.exe not runnable; cannot disable the TheKVM service");
            }
        }
        let stop = std::process::Command::new("sc.exe")
            .args(["stop", "TheKVM"])
            .output();
        match stop {
            Ok(output) if output.status.success() => {}
            // 1062 = the service has not been started (nothing to stop).
            Ok(output) if output.status.code() == Some(1062) => {}
            Ok(output) => {
                tracing::warn!(
                    stderr = %String::from_utf8_lossy(&output.stderr).trim(),
                    "sc.exe stop TheKVM did not succeed"
                );
            }
            Err(error) => {
                tracing::warn!(%error, "sc.exe not runnable; cannot stop the TheKVM service");
            }
        }
        Ok(())
    }
    #[cfg(not(target_os = "windows"))]
    {
        let output = std::process::Command::new("systemctl")
            .args(["disable", "--now", "thekvmd.service"])
            .output();
        match output {
            Ok(output) if output.status.success() => Ok(()),
            Ok(output) => {
                anyhow::bail!(
                    "systemctl disable --now thekvmd.service: {}",
                    String::from_utf8_lossy(&output.stderr).trim()
                )
            }
            Err(error) => anyhow::bail!("systemctl not runnable: {error}"),
        }
    }
}

fn is_fingerprint(value: &str) -> bool {
    value.len() == 64 && value.bytes().all(|byte| byte.is_ascii_hexdigit())
}

#[allow(clippy::items_after_test_module)]
#[cfg(test)]
mod tests {
    use super::*;
    use kvm_protocol::control::{read_response, write_request};
    use kvm_protocol::pairing::PeerBook;

    #[tokio::test]
    async fn revoking_peer_persists_and_broadcasts_cancellation() {
        let nonce = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let data_dir = std::env::temp_dir().join(format!("thekvm-control-test-{nonce}"));
        let mut peer_book = PeerBook::load_or_create(&data_dir).unwrap();
        let fingerprint = "ab".repeat(32);
        peer_book
            .pin_with_address(
                "test-peer",
                fingerprint.clone(),
                Some("127.0.0.1:42110".into()),
            )
            .unwrap();

        let config = Arc::new(RwLock::new(Config::default()));
        let peers = Arc::new(RwLock::new(peer_book));
        let (revoked_tx, mut revoked_rx) = tokio::sync::broadcast::channel(4);
        let (mut client, server) = tokio::io::duplex(4096);
        let instance_lease = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let server_task = tokio::spawn(handle_connection(
            server,
            data_dir.clone(),
            config,
            peers.clone(),
            Arc::new(AtomicUsize::new(0)),
            "cd".repeat(32),
            Arc::new(Instant::now()),
            revoked_tx,
            PairingApprovals::default(),
            instance_lease.clone(),
            None,
        ));

        write_request(
            &mut client,
            &ControlRequest::Unpair {
                fingerprint_hex: fingerprint.to_ascii_uppercase(),
            },
        )
        .await
        .unwrap();
        let response = read_response(&mut client).await.unwrap().unwrap();
        assert!(matches!(
            response,
            ControlResponse::Unpaired { fingerprint_hex } if fingerprint_hex == fingerprint
        ));
        assert_eq!(revoked_rx.recv().await.unwrap(), fingerprint);
        assert!(peers.read().await.peers.is_empty());
        server_task.await.unwrap().unwrap();
        let _ = std::fs::remove_dir_all(data_dir);
    }

    #[tokio::test]
    async fn pending_pairing_can_be_listed_and_decided() {
        let approvals = PairingApprovals::default();
        let pending = PendingPairing {
            node_name: "incoming".into(),
            fingerprint_hex: "ab".repeat(32),
            address: "127.0.0.1:42110".into(),
            verification_code: "123456".into(),
        };
        // Registration alone must list the request (the station UI shows it
        // while the initiator compares codes); the waiter resolves later no
        // matter which side approved first.
        let waiter = approvals.register(pending.clone()).await.unwrap();
        assert_eq!(approvals.list().await.len(), 1);
        assert!(approvals.decide(&pending.fingerprint_hex, true).await);
        assert!(waiter.wait().await.unwrap());
        assert!(approvals.list().await.is_empty());
    }

    #[tokio::test]
    async fn early_local_decision_is_held_for_a_late_waiter() {
        // The station user Allows before the initiator confirms: decide()
        // removes the row but the decision must still reach wait().
        let approvals = PairingApprovals::default();
        let pending = PendingPairing {
            node_name: "early".into(),
            fingerprint_hex: "cd".repeat(32),
            address: "127.0.0.1:42110".into(),
            verification_code: "654321".into(),
        };
        let waiter = approvals.register(pending.clone()).await.unwrap();
        assert_eq!(approvals.list().await.len(), 1);
        assert!(approvals.decide(&pending.fingerprint_hex, true).await);
        assert!(approvals.list().await.is_empty());
        assert!(waiter.wait().await.unwrap());
    }

    #[tokio::test]
    async fn duplicate_pairing_request_is_refused_while_listed() {
        let approvals = PairingApprovals::default();
        let pending = PendingPairing {
            node_name: "dup".into(),
            fingerprint_hex: "ef".repeat(32),
            address: "127.0.0.1:42110".into(),
            verification_code: "111111".into(),
        };
        let _first = approvals.register(pending.clone()).await.unwrap();
        assert!(approvals.register(pending.clone()).await.is_err());
        approvals.cancel(&pending.fingerprint_hex).await;
        assert!(approvals.list().await.is_empty());
    }

    #[tokio::test]
    async fn five_denials_freeze_new_requests_for_a_minute() {
        let approvals = PairingApprovals::default();
        let pending = PendingPairing {
            node_name: "restless".into(),
            fingerprint_hex: "aa".repeat(32),
            address: "127.0.0.1:42110".into(),
            verification_code: "222222".into(),
        };
        for _ in 0..5 {
            let _waiter = approvals.register(pending.clone()).await.unwrap();
            assert!(approvals.decide(&pending.fingerprint_hex, false).await);
        }
        // Fifth denial freezes: the next request is refused with the
        // cool-off reason instead of listing.
        let frozen = approvals
            .register(pending.clone())
            .await
            .err()
            .expect("frozen request must fail");
        assert!(
            frozen.to_string().contains("paused for 1 minute"),
            "unexpected freeze error: {frozen:#}"
        );
    }

    #[tokio::test]
    async fn approval_clears_the_denial_count() {
        let approvals = PairingApprovals::default();
        let pending = PendingPairing {
            node_name: "flip".into(),
            fingerprint_hex: "bb".repeat(32),
            address: "127.0.0.1:42110".into(),
            verification_code: "333333".into(),
        };
        for _ in 0..4 {
            let _waiter = approvals.register(pending.clone()).await.unwrap();
            assert!(approvals.decide(&pending.fingerprint_hex, false).await);
        }
        // An approval resets the streak: four more denials still list.
        let _waiter = approvals.register(pending.clone()).await.unwrap();
        assert!(approvals.decide(&pending.fingerprint_hex, true).await);
        let _waiter = approvals.register(pending.clone()).await.unwrap();
        assert!(approvals.decide(&pending.fingerprint_hex, false).await);
        assert!(approvals.register(pending.clone()).await.is_ok());
    }

    fn pending_link(fingerprint: &str, link_id: u64) -> PendingLink {
        PendingLink {
            node_name: "peer".into(),
            fingerprint_hex: fingerprint.to_owned(),
            address: "192.168.1.8:42110".into(),
            link_id: Some(link_id),
        }
    }

    #[tokio::test]
    async fn link_approval_gates_each_fresh_epoch() {
        let approvals = LinkApprovals::default();
        let fp = "cc".repeat(32);
        // Unknown epoch is not approved and nothing is pending.
        assert!(!approvals.is_approved(&fp, 7).await);
        assert!(approvals.list().await.is_empty());
        // Queue + approve: the epoch passes from here on.
        let _waiter = approvals.register(pending_link(&fp, 7)).await.unwrap();
        assert_eq!(approvals.list().await.len(), 1);
        assert!(approvals.decide(&fp, 7, true).await);
        assert!(approvals.is_approved(&fp, 7).await);
        assert!(approvals.list().await.is_empty());
        // A different epoch still prompts.
        assert!(!approvals.is_approved(&fp, 8).await);
    }

    #[tokio::test]
    async fn link_denial_freezes_like_pairing_denial() {
        let approvals = LinkApprovals::default();
        let fp = "dd".repeat(32);
        for epoch in 1..=5 {
            let _waiter = approvals.register(pending_link(&fp, epoch)).await.unwrap();
            assert!(approvals.decide(&fp, epoch, false).await);
        }
        let frozen = approvals
            .register(pending_link(&fp, 6))
            .await
            .err()
            .expect("frozen link must fail");
        assert!(frozen.to_string().contains("paused for 1 minute"));
    }

    #[tokio::test]
    async fn pairing_grace_passes_the_first_link_silently() {
        let approvals = LinkApprovals::default();
        let fp = "ee".repeat(32);
        assert!(!approvals.recently_paired(&fp).await);
        approvals.note_paired(&fp).await;
        assert!(approvals.recently_paired(&fp).await);
    }

    #[tokio::test]
    async fn revoke_forgets_epochs_and_peers() {
        let approvals = LinkApprovals::default();
        let fp = "ff".repeat(32);
        let _waiter = approvals.register(pending_link(&fp, 9)).await.unwrap();
        assert!(approvals.decide(&fp, 9, true).await);
        approvals.revoke_epoch(9).await;
        assert!(!approvals.is_approved(&fp, 9).await);
        let _waiter = approvals.register(pending_link(&fp, 10)).await.unwrap();
        assert!(approvals.decide(&fp, 10, true).await);
        approvals.revoke_peer(&fp).await;
        assert!(!approvals.is_approved(&fp, 10).await);
    }
}

#[cfg(unix)]
pub fn unix_socket_path(data_dir: &std::path::Path) -> PathBuf {
    data_dir.join("control.sock")
}

#[cfg(unix)]
#[allow(clippy::too_many_arguments)]
async fn run_unix_server(
    data_dir: PathBuf,
    config: SharedConfig,
    peers: SharedPeers,
    active_sessions: Arc<AtomicUsize>,
    fingerprint: String,
    started: Arc<Instant>,
    revoked_peers: tokio::sync::broadcast::Sender<String>,
    pairing_approvals: PairingApprovals,
) -> Result<()> {
    use std::os::unix::fs::PermissionsExt;
    use tokio::net::UnixListener;

    let path = unix_socket_path(&data_dir);
    if path.exists() {
        std::fs::remove_file(&path).with_context(|| format!("remove stale {}", path.display()))?;
    }
    let listener = UnixListener::bind(&path)
        .with_context(|| format!("bind daemon control socket {}", path.display()))?;
    // The deployment can place the desktop user in the service's group. In
    // development, the daemon and UI normally share THEKVM_DATA_DIR and user.
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o660))?;
    tracing::info!(path = %path.display(), "local daemon control ready");

    loop {
        tokio::select! {
            _ = crate::service::shutdown_notifier().notified() => break,
            accepted = listener.accept() => {
                let (stream, _) = accepted?;
                let peer_pid = stream.peer_cred().ok().and_then(|cred| cred.pid());
                let config = config.clone();
                let peers = peers.clone();
                let active_sessions = active_sessions.clone();
                let fingerprint = fingerprint.clone();
                let started = started.clone();
                let revoked_peers = revoked_peers.clone();
                let pairing_approvals = pairing_approvals.clone();
                let data_dir = data_dir.clone();
                let instance_lease = Arc::new(std::sync::atomic::AtomicBool::new(false));
                tokio::spawn(watch_control_handler(
                    tokio::spawn(handle_connection(
                        stream,
                        data_dir,
                        config,
                        peers,
                        active_sessions,
                        fingerprint,
                        started,
                        revoked_peers,
                        pairing_approvals,
                        instance_lease.clone(),
                        peer_pid,
                    )),
                    instance_lease,
                ));
            }
        }
    }
    let _ = std::fs::remove_file(path);
    Ok(())
}

#[cfg(target_os = "windows")]
#[allow(clippy::too_many_arguments)]
async fn run_windows_server(
    data_dir: PathBuf,
    config: SharedConfig,
    peers: SharedPeers,
    active_sessions: Arc<AtomicUsize>,
    fingerprint: String,
    started: Arc<Instant>,
    revoked_peers: tokio::sync::broadcast::Sender<String>,
    pairing_approvals: PairingApprovals,
) -> Result<()> {
    let pipe = kvm_protocol::control::windows_control_pipe();
    tracing::info!(pipe = %pipe, "local daemon control ready");
    // Waiting instances. A single instance leaves the client with
    // ERROR_PIPE_BUSY (os error 231) whenever a clipboard long-poll holds
    // it — and a dropped Disconnect request is a link that will not hang
    // up. The OS cap is 64; the concurrent clients are the app's presence
    // lease, one lease per supervised link child, the clipboard long-poll,
    // the poll thread and ad-hoc CLI queries. Eight leaves real headroom
    // so no single wedged handler can starve the endpoint.
    const WORKERS: usize = 8;
    // Hard cap on concurrent handlers, shared by every worker generation
    // for the life of the server. The accept loop used to spawn a handler
    // per connection with no bound: a wedged-handler pile-up (each pinning
    // a pipe instance until the 60s watchdog) could drain all 64 machine
    // instances over a long uptime, after which every client — UI poll,
    // presence lease, CLI status — failed with ERROR_PIPE_BUSY (231) while
    // the service process stayed alive: the "daemon turned itself off
    // after inactivity" report. Excess connections are now refused at
    // accept time (their instance closes at once) instead of queueing
    // into the pile-up; legit callers retry within a second or two.
    let handler_slots = Arc::new(tokio::sync::Semaphore::new(24));
    // Supervisor: every worker is immortal (it retries its own failures),
    // and a worker that somehow still exits is respawned here. A control
    // endpoint that quietly disappears makes the UI spawn a second daemon
    // and makes every CLI call hang, so the pool is never left empty.
    loop {
        let mut workers = Vec::with_capacity(WORKERS);
        for _ in 0..WORKERS {
            workers.push(tokio::spawn(windows_accept_worker(
                data_dir.clone(),
                config.clone(),
                peers.clone(),
                active_sessions.clone(),
                fingerprint.clone(),
                started.clone(),
                revoked_peers.clone(),
                pairing_approvals.clone(),
                handler_slots.clone(),
            )));
        }
        for worker in workers {
            match worker.await {
                Ok(Ok(())) => {}
                Ok(Err(error)) => {
                    tracing::warn!(%error, "control pipe worker stopped; supervisor will respawn it");
                }
                Err(join_error) => {
                    tracing::warn!(%join_error, "control pipe worker task failed; supervisor will respawn it");
                }
            }
        }
        tokio::select! {
            _ = crate::service::shutdown_notifier().notified() => return Ok(()),
            _ = tokio::time::sleep(std::time::Duration::from_millis(250)) => {}
        }
    }
}

/// Hard ceiling for one non-lease control exchange. A handler that exceeds
/// it is aborted so its named-pipe instance is released instead of being
/// pinned for the daemon's whole life: with only four instances a single
/// wedged handler eventually silenced the entire control endpoint, and the
/// UI could only recover it by restarting the service.
const CONTROL_HANDLER_LIMIT: Duration = Duration::from_secs(60);

/// Keep the control instance pool from draining. Leases (`instance_lease`)
/// live as long as the app or the supervised link child does and are never
/// reaped; every other handler must finish inside
/// [`CONTROL_HANDLER_LIMIT`], and a straggler is aborted so its instance
/// goes back to the pool.
async fn watch_control_handler(
    mut task: tokio::task::JoinHandle<Result<()>>,
    instance_lease: Arc<std::sync::atomic::AtomicBool>,
) {
    tokio::select! {
        result = &mut task => {
            let _ = result;
        }
        _ = tokio::time::sleep(CONTROL_HANDLER_LIMIT) => {
            if instance_lease.load(std::sync::atomic::Ordering::Relaxed) {
                // A presence or link lease: legitimately long-lived.
                return;
            }
            task.abort();
            tracing::warn!(
                limit_secs = CONTROL_HANDLER_LIMIT.as_secs(),
                "aborted a wedged control handler; its pipe instance is released"
            );
        }
    }
}

/// One accept loop owning one waiting pipe instance at a time. After a
/// client connects, the handler is spawned and this loop immediately
/// creates the next instance, so the pool never has a gap.
#[cfg(target_os = "windows")]
#[allow(clippy::too_many_arguments)]
async fn windows_accept_worker(
    data_dir: PathBuf,
    config: SharedConfig,
    peers: SharedPeers,
    active_sessions: Arc<AtomicUsize>,
    fingerprint: String,
    started: Arc<Instant>,
    revoked_peers: tokio::sync::broadcast::Sender<String>,
    pairing_approvals: PairingApprovals,
    handler_slots: Arc<tokio::sync::Semaphore>,
) -> Result<()> {
    use tokio::net::windows::named_pipe::ServerOptions;

    let pipe = kvm_protocol::control::windows_control_pipe();
    loop {
        let mut server_options = ServerOptions::new();
        // 64, not 16: the UI poll, clipboard long-polls, lease connections
        // and ad-hoc CLI queries can overlap, and a starved pool makes the
        // client see ERROR_PIPE_BUSY (os error 231) until a retry lands.
        server_options.max_instances(64);
        server_options.reject_remote_clients(true);
        server_options.write_dac(true);
        // A failure here is transient (instance churn, ACL hiccup): log it
        // and retry. Dying instead left the machine with no control
        // endpoint at all, which is how the UI ended up starting a second
        // daemon and the CLI hung.
        let server = match server_options.create(&pipe) {
            Ok(server) => server,
            Err(error) => {
                tracing::warn!(%error, "cannot create control pipe instance; retrying");
                tokio::select! {
                    _ = crate::service::shutdown_notifier().notified() => return Ok(()),
                    _ = tokio::time::sleep(std::time::Duration::from_millis(250)) => continue,
                }
            }
        };
        if let Err(error) = apply_control_pipe_acl(&server) {
            tracing::warn!(%error, "cannot apply control pipe ACL; retrying");
            tokio::select! {
                _ = crate::service::shutdown_notifier().notified() => return Ok(()),
                _ = tokio::time::sleep(std::time::Duration::from_millis(250)) => continue,
            }
        }
        tokio::select! {
            _ = crate::service::shutdown_notifier().notified() => return Ok(()),
            connected = server.connect() => {
                if let Err(error) = connected {
                    tracing::debug!(%error, "control pipe connect attempt failed; retrying");
                    tokio::time::sleep(std::time::Duration::from_millis(50)).await;
                    continue;
                }
                let data_dir = data_dir.clone();
                let config = config.clone();
                let peers = peers.clone();
                let active_sessions = active_sessions.clone();
                let fingerprint = fingerprint.clone();
                let started = started.clone();
                let revoked_peers = revoked_peers.clone();
                let pairing_approvals = pairing_approvals.clone();
                // Bound concurrent handlers (see handler_slots): past the
                // cap the instance closes immediately — the client sees a
                // dropped connection and retries — instead of spawning
                // another task that pins a pipe instance into the 231
                // pile-up. The permit lives in the watcher wrapper, so it
                // is held for exactly the handler's watched lifetime.
                let Ok(permit) = handler_slots.clone().try_acquire_owned() else {
                    tracing::warn!(
                        "control handler cap reached; refusing connection (instance released)"
                    );
                    drop(server);
                    continue;
                };
                let instance_lease = Arc::new(std::sync::atomic::AtomicBool::new(false));
                tokio::spawn(async move {
                    let _permit = permit;
                    watch_control_handler(
                        tokio::spawn(handle_connection(
                            server,
                            data_dir,
                            config,
                            peers,
                            active_sessions,
                            fingerprint,
                            started,
                            revoked_peers,
                            pairing_approvals,
                            instance_lease.clone(),
                            None,
                        )),
                        instance_lease,
                    )
                    .await;
                });
            }
        }
    }
}

#[cfg(target_os = "windows")]
fn apply_control_pipe_acl(server: &tokio::net::windows::named_pipe::NamedPipeServer) -> Result<()> {
    use std::os::windows::io::AsRawHandle;
    use windows::core::PCWSTR;
    use windows::Win32::Foundation::{LocalFree, BOOL, HANDLE, HLOCAL};
    use windows::Win32::Security::Authorization::{SetSecurityInfo, SE_KERNEL_OBJECT};
    use windows::Win32::Security::{
        GetSecurityDescriptorDacl, ACL, DACL_SECURITY_INFORMATION, PSECURITY_DESCRIPTOR,
    };

    // SYSTEM, local administrators, and users in an interactive logon may
    // operate the UI control endpoint. Remote clients are separately rejected
    // by PIPE_REJECT_REMOTE_CLIENTS. Keep this ACL explicit instead of
    // inheriting an account-dependent default pipe descriptor.
    let sddl = "D:P(A;;GA;;;SY)(A;;GA;;;BA)(A;;GA;;;IU)\0";
    let wide = sddl.encode_utf16().collect::<Vec<_>>();
    let mut descriptor = PSECURITY_DESCRIPTOR::default();
    unsafe {
        windows::Win32::Security::Authorization::ConvertStringSecurityDescriptorToSecurityDescriptorW(
            PCWSTR(wide.as_ptr()),
            1,
            &mut descriptor,
            None,
        )
        .context("convert control pipe SDDL")?;
    }

    let mut dacl_present = BOOL::default();
    let mut dacl: *mut ACL = std::ptr::null_mut();
    let mut dacl_defaulted = BOOL::default();
    unsafe {
        GetSecurityDescriptorDacl(
            descriptor,
            &mut dacl_present,
            &mut dacl,
            &mut dacl_defaulted,
        )
    }
    .context("read control pipe SDDL")?;
    if dacl_present.0 == 0 || dacl.is_null() {
        anyhow::bail!("control pipe SDDL did not contain a DACL");
    }
    let result = unsafe {
        SetSecurityInfo(
            HANDLE(server.as_raw_handle()),
            SE_KERNEL_OBJECT,
            DACL_SECURITY_INFORMATION,
            None,
            None,
            Some(dacl as *const ACL),
            None,
        )
    };
    let security_result = if result.0 == 0 {
        Ok(())
    } else {
        anyhow::bail!("SetSecurityInfo failed with Win32 error {}", result.0)
    };
    unsafe {
        let _ = LocalFree(HLOCAL(descriptor.0));
    }
    security_result
}
