//! Drag-and-drop bridge control-plane state machine (phase 1).
//!
//! Pure logic — no OS calls, no I/O. The episode loop (phase 2) feeds
//! `WireMessage::Drag*` frames in and acts on the outcomes returned
//! here (forward feedback, arm/disarm the local drop target,
//! force-release held buttons). Safety invariant: a drag can never
//! wedge the pointer or the button state — every exit from `Active`
//! (drop, cancel, timeout, link loss) is an explicit cleanup the
//! caller must perform, and a second drag cannot begin until the
//! first has ended through one of those paths.

use std::time::{Duration, Instant};

/// Silence window after which an active drag is declared timed out:
/// the peer sends no DragCancel for a dead driver, so the receiver
/// must be able to end the drag (and release the held button) itself.
pub const DEFAULT_DRAG_TIMEOUT: Duration = Duration::from_secs(2);

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DragError {
    /// `begin` while a drag is already active.
    AlreadyActive { current: u64 },
    /// A drag-scoped message arrived with no active drag.
    NotActive,
    /// Message carries a different transfer id than the active drag
    /// (stale traffic from a previous drag; the session is untouched).
    TransferMismatch { expected: u64, got: u64 },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DragOutcome {
    /// Driver released over an armed target: perform the drop.
    Dropped { transfer_id: u64 },
    /// Either side aborted (Escape, peer cancel). Local OS drag
    /// targets must be disarmed; no drop occurs.
    Cancelled { transfer_id: u64 },
    /// No activity within the timeout. The driver side should send
    /// `DragCancel`; the receiver side must disarm its target and
    /// force-release the held button locally.
    TimedOut { transfer_id: u64 },
}

#[derive(Debug, Clone)]
struct ActiveDrag {
    transfer_id: u64,
    #[allow(dead_code)] // surfaced to the OS bridge in phase 2
    formats: Vec<String>,
    /// Last receiver verdict: a target under the pointer accepts.
    target_armed: bool,
    last_activity: Instant,
}

/// One drag at a time per session (the pointer can only drag once).
#[derive(Debug, Clone)]
pub struct DragSession {
    active: Option<ActiveDrag>,
    timeout: Duration,
}

impl Default for DragSession {
    fn default() -> Self {
        Self::new(DEFAULT_DRAG_TIMEOUT)
    }
}

impl DragSession {
    pub fn new(timeout: Duration) -> Self {
        Self {
            active: None,
            timeout,
        }
    }

    pub fn is_active(&self) -> bool {
        self.active.is_some()
    }

    pub fn transfer_id(&self) -> Option<u64> {
        self.active.as_ref().map(|a| a.transfer_id)
    }

    /// Whether the receiver's last feedback armed a drop target.
    pub fn target_armed(&self) -> bool {
        self.active.as_ref().is_some_and(|a| a.target_armed)
    }

    /// Start a drag. Fails while another drag is active.
    pub fn begin(
        &mut self,
        transfer_id: u64,
        formats: Vec<String>,
        now: Instant,
    ) -> Result<(), DragError> {
        if let Some(a) = &self.active {
            return Err(DragError::AlreadyActive {
                current: a.transfer_id,
            });
        }
        self.active = Some(ActiveDrag {
            transfer_id,
            formats,
            target_armed: false,
            last_activity: now,
        });
        Ok(())
    }

    fn check(&mut self, transfer_id: u64, now: Instant) -> Result<(), DragError> {
        let Some(a) = self.active.as_mut() else {
            return Err(DragError::NotActive);
        };
        if a.transfer_id != transfer_id {
            return Err(DragError::TransferMismatch {
                expected: a.transfer_id,
                got: transfer_id,
            });
        }
        a.last_activity = now;
        Ok(())
    }

    /// Driver pointer moved over the receiver (also the driver's own
    /// send-side activity heartbeat). Refreshes the timeout.
    pub fn position(&mut self, transfer_id: u64, now: Instant) -> Result<(), DragError> {
        self.check(transfer_id, now)
    }

    /// Receiver verdict for the last position. Refreshes the timeout
    /// on both sides (it is traffic in both directions).
    pub fn feedback(
        &mut self,
        transfer_id: u64,
        accepted: bool,
        now: Instant,
    ) -> Result<(), DragError> {
        self.check(transfer_id, now)?;
        if let Some(a) = self.active.as_mut() {
            a.target_armed = accepted;
        }
        Ok(())
    }

    /// Driver pointer left the receiver's screen: the remote target
    /// disarms, but the drag (and its timeout) continues driver-side.
    pub fn leave(&mut self, transfer_id: u64, now: Instant) -> Result<(), DragError> {
        self.check(transfer_id, now)?;
        if let Some(a) = self.active.as_mut() {
            a.target_armed = false;
        }
        Ok(())
    }

    fn take(&mut self, transfer_id: u64) -> Result<ActiveDrag, DragError> {
        let Some(a) = self.active.as_ref() else {
            return Err(DragError::NotActive);
        };
        if a.transfer_id != transfer_id {
            return Err(DragError::TransferMismatch {
                expected: a.transfer_id,
                got: transfer_id,
            });
        }
        Ok(self.active.take().expect("checked above"))
    }

    /// Driver released: end the drag as a drop.
    pub fn drop(&mut self, transfer_id: u64) -> Result<DragOutcome, DragError> {
        let a = self.take(transfer_id)?;
        Ok(DragOutcome::Dropped {
            transfer_id: a.transfer_id,
        })
    }

    /// Either side aborted: end the drag without a drop.
    pub fn cancel(&mut self, transfer_id: u64) -> Result<DragOutcome, DragError> {
        let a = self.take(transfer_id)?;
        Ok(DragOutcome::Cancelled {
            transfer_id: a.transfer_id,
        })
    }

    /// Link loss while active: end locally (nobody to notify).
    pub fn connection_lost(&mut self) -> Option<DragOutcome> {
        self.active.take().map(|a| DragOutcome::Cancelled {
            transfer_id: a.transfer_id,
        })
    }

    /// Timeout check; call on the episode loop's regular cadence.
    /// Returns `TimedOut` exactly once (the session is Idle after).
    pub fn tick(&mut self, now: Instant) -> Option<DragOutcome> {
        let expired = self
            .active
            .as_ref()
            .is_some_and(|a| now.duration_since(a.last_activity) >= self.timeout);
        if expired {
            let a = self.active.take().expect("checked above");
            Some(DragOutcome::TimedOut {
                transfer_id: a.transfer_id,
            })
        } else {
            None
        }
    }
}

/// Errors from the drag file staging assembler.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DragStageError {
    /// File name is not a bare basename (path separators, `..`, …).
    BadName,
    /// Chunk/end for a file that was never begun (or already ended).
    UnknownFile,
    /// Second begin for the same name in one drag.
    DuplicateFile,
    /// Chunk arrived out of sequence.
    ChunkOutOfOrder { expected: u32, got: u32 },
    /// Declared or written bytes exceed the aggregate cap.
    OverCap,
    /// FilesEnd count disagrees with what was staged.
    CountMismatch { expected: u32, got: u32 },
    /// File ended short (chunk count or byte count mismatch).
    Incomplete,
    /// Filesystem failure (message preserved for logs).
    Io(String),
}

#[derive(Debug, Clone)]
struct StageFile {
    path: std::path::PathBuf,
    chunks_expected: u32,
    chunks_received: u32,
    total_bytes: u64,
    written: u64,
    ended: bool,
}

/// Receiver-side assembly of one drag's file payload into a staging
/// directory. Fail-closed like the clipboard file path: a name that
/// is not a bare basename, an out-of-order chunk, an over-cap total
/// or a count mismatch rejects that piece/whole drag — a partial
/// file is never offered to a drop target.
#[derive(Debug, Clone)]
pub struct DragStaging {
    transfer_id: u64,
    dir: std::path::PathBuf,
    files: std::collections::HashMap<String, StageFile>,
    order: Vec<String>,
    declared_total: u64,
    max_total: u64,
    complete: bool,
}

impl DragStaging {
    pub fn new(
        transfer_id: u64,
        dir: std::path::PathBuf,
        max_total: u64,
    ) -> Self {
        Self {
            transfer_id,
            dir,
            files: std::collections::HashMap::new(),
            order: Vec::new(),
            declared_total: 0,
            max_total,
            complete: false,
        }
    }

    pub fn transfer_id(&self) -> u64 {
        self.transfer_id
    }

    pub fn is_complete(&self) -> bool {
        self.complete
    }

    fn sanitize(name: &str) -> Result<(), DragStageError> {
        if name.is_empty()
            || name.contains('/')
            || name.contains('\\')
            || name == "."
            || name == ".."
        {
            return Err(DragStageError::BadName);
        }
        match std::path::Path::new(name).file_name().and_then(|n| n.to_str()) {
            Some(base) if base == name => Ok(()),
            _ => Err(DragStageError::BadName),
        }
    }

    pub fn begin_file(
        &mut self,
        name: &str,
        total_bytes: u64,
        chunks: u32,
    ) -> Result<(), DragStageError> {
        Self::sanitize(name)?;
        if self.files.contains_key(name) {
            return Err(DragStageError::DuplicateFile);
        }
        self.declared_total = self
            .declared_total
            .checked_add(total_bytes)
            .ok_or(DragStageError::OverCap)?;
        if self.declared_total > self.max_total {
            return Err(DragStageError::OverCap);
        }
        let io_err = |e: std::io::Error| DragStageError::Io(e.to_string());
        std::fs::create_dir_all(&self.dir).map_err(io_err)?;
        let path = self.dir.join(name);
        std::fs::write(&path, []).map_err(io_err)?;
        self.files.insert(
            name.to_owned(),
            StageFile {
                path,
                chunks_expected: chunks,
                chunks_received: 0,
                total_bytes,
                written: 0,
                ended: false,
            },
        );
        self.order.push(name.to_owned());
        Ok(())
    }

    pub fn chunk(&mut self, name: &str, index: u32, data: &[u8]) -> Result<(), DragStageError> {
        let io_err = |e: std::io::Error| DragStageError::Io(e.to_string());
        let f = self.files.get_mut(name).ok_or(DragStageError::UnknownFile)?;
        if f.ended {
            return Err(DragStageError::UnknownFile);
        }
        if index != f.chunks_received {
            return Err(DragStageError::ChunkOutOfOrder {
                expected: f.chunks_received,
                got: index,
            });
        }
        if f.written + data.len() as u64 > f.total_bytes {
            return Err(DragStageError::OverCap);
        }
        use std::io::Write as _;
        let mut fh = std::fs::OpenOptions::new()
            .append(true)
            .open(&f.path)
            .map_err(io_err)?;
        fh.write_all(data).map_err(io_err)?;
        f.written += data.len() as u64;
        f.chunks_received += 1;
        Ok(())
    }

    pub fn end_file(&mut self, name: &str) -> Result<(), DragStageError> {
        let f = self.files.get_mut(name).ok_or(DragStageError::UnknownFile)?;
        if f.chunks_received != f.chunks_expected || f.written != f.total_bytes {
            return Err(DragStageError::Incomplete);
        }
        f.ended = true;
        Ok(())
    }

    /// Validate the whole payload. Returns true when staging is
    /// complete (every announced file byte-exact).
    pub fn files_end(&mut self, files: u32) -> Result<bool, DragStageError> {
        if self.files.len() as u32 != files {
            return Err(DragStageError::CountMismatch {
                expected: files,
                got: self.files.len() as u32,
            });
        }
        if !self.files.values().all(|f| f.ended) {
            return Err(DragStageError::Incomplete);
        }
        self.complete = true;
        Ok(true)
    }

    /// Staged paths in announcement order (only meaningful once
    /// `is_complete`).
    pub fn paths(&self) -> Vec<std::path::PathBuf> {
        self.order
            .iter()
            .filter_map(|n| self.files.get(n))
            .map(|f| f.path.clone())
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn t0() -> Instant {
        Instant::now()
    }

    fn begin(s: &mut DragSession, now: Instant) -> u64 {
        s.begin(7, vec!["text/uri-list".into()], now).unwrap();
        7
    }

    #[test]
    fn happy_path_begin_position_feedback_drop() {
        let mut s = DragSession::default();
        let now = t0();
        let id = begin(&mut s, now);
        assert!(s.is_active());
        assert!(!s.target_armed());
        s.position(id, now + Duration::from_millis(100)).unwrap();
        s.feedback(id, true, now + Duration::from_millis(120))
            .unwrap();
        assert!(s.target_armed());
        let out = s.drop(id).unwrap();
        assert_eq!(out, DragOutcome::Dropped { transfer_id: 7 });
        assert!(!s.is_active());
    }

    #[test]
    fn leave_disarms_but_drag_continues() {
        let mut s = DragSession::default();
        let now = t0();
        let id = begin(&mut s, now);
        s.feedback(id, true, now).unwrap();
        assert!(s.target_armed());
        s.leave(id, now + Duration::from_millis(50)).unwrap();
        assert!(s.is_active());
        assert!(!s.target_armed());
        // Re-entering re-arms via a fresh feedback.
        s.position(id, now + Duration::from_millis(80)).unwrap();
        s.feedback(id, true, now + Duration::from_millis(90))
            .unwrap();
        assert!(s.target_armed());
        assert_eq!(
            s.drop(id).unwrap(),
            DragOutcome::Dropped { transfer_id: id }
        );
    }

    #[test]
    fn timeout_fires_once_after_silence() {
        let mut s = DragSession::default();
        let now = t0();
        let id = begin(&mut s, now);
        assert_eq!(s.tick(now + Duration::from_millis(1900)), None);
        assert_eq!(
            s.tick(now + Duration::from_millis(2100)),
            Some(DragOutcome::TimedOut { transfer_id: id })
        );
        assert!(!s.is_active());
        assert_eq!(s.tick(now + Duration::from_secs(10)), None);
    }

    #[test]
    fn activity_refreshes_the_timeout() {
        let mut s = DragSession::default();
        let now = t0();
        let id = begin(&mut s, now);
        s.position(id, now + Duration::from_millis(1500)).unwrap();
        assert_eq!(s.tick(now + Duration::from_millis(3400)), None);
        assert_eq!(
            s.tick(now + Duration::from_millis(3600)),
            Some(DragOutcome::TimedOut { transfer_id: id })
        );
    }

    #[test]
    fn feedback_refreshes_the_timeout() {
        let mut s = DragSession::default();
        let now = t0();
        let id = begin(&mut s, now);
        s.feedback(id, false, now + Duration::from_millis(1800))
            .unwrap();
        assert_eq!(s.tick(now + Duration::from_millis(3700)), None);
        assert!(s.tick(now + Duration::from_millis(3900)).is_some());
    }

    #[test]
    fn cancel_ends_without_drop() {
        let mut s = DragSession::default();
        let now = t0();
        let id = begin(&mut s, now);
        assert_eq!(
            s.cancel(id).unwrap(),
            DragOutcome::Cancelled { transfer_id: id }
        );
        assert!(!s.is_active());
        assert_eq!(s.cancel(id), Err(DragError::NotActive));
    }

    #[test]
    fn double_begin_is_rejected() {
        let mut s = DragSession::default();
        let now = t0();
        begin(&mut s, now);
        assert_eq!(
            s.begin(8, vec![], now),
            Err(DragError::AlreadyActive { current: 7 })
        );
        assert_eq!(s.transfer_id(), Some(7));
    }

    #[test]
    fn mismatched_transfer_is_ignored_not_fatal() {
        let mut s = DragSession::default();
        let now = t0();
        let id = begin(&mut s, now);
        assert_eq!(
            s.position(99, now),
            Err(DragError::TransferMismatch {
                expected: 7,
                got: 99
            })
        );
        assert_eq!(
            s.drop(99),
            Err(DragError::TransferMismatch {
                expected: 7,
                got: 99
            })
        );
        // The real drag is untouched and can still complete.
        assert!(s.is_active());
        assert_eq!(
            s.drop(id).unwrap(),
            DragOutcome::Dropped { transfer_id: id }
        );
    }

    #[test]
    fn idle_messages_are_rejected() {
        let mut s = DragSession::default();
        let now = t0();
        assert_eq!(s.position(1, now), Err(DragError::NotActive));
        assert_eq!(s.feedback(1, true, now), Err(DragError::NotActive));
        assert_eq!(s.leave(1, now), Err(DragError::NotActive));
        assert_eq!(s.drop(1), Err(DragError::NotActive));
        assert_eq!(s.cancel(1), Err(DragError::NotActive));
        assert_eq!(s.connection_lost(), None);
        assert_eq!(s.tick(now + Duration::from_secs(60)), None);
    }

    #[test]
    fn connection_lost_cancels_active_drag() {
        let mut s = DragSession::default();
        let now = t0();
        let id = begin(&mut s, now);
        assert_eq!(
            s.connection_lost(),
            Some(DragOutcome::Cancelled { transfer_id: id })
        );
        assert!(!s.is_active());
        // A fresh drag may begin immediately after.
        begin(&mut s, now);
        assert!(s.is_active());
    }

    fn staging_dir(tag: &str) -> std::path::PathBuf {
        let nonce = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir = std::env::temp_dir().join(format!("thekvm-dragstage-{tag}-{nonce}"));
        let _ = std::fs::remove_dir_all(&dir);
        dir
    }

    #[test]
    fn staging_assembles_files_byte_exact() {
        let dir = staging_dir("happy");
        let mut st = DragStaging::new(7, dir.clone(), 1 << 20);
        st.begin_file("a.txt", 5, 2).unwrap();
        st.chunk("a.txt", 0, b"he").unwrap();
        st.chunk("a.txt", 1, b"llo").unwrap();
        st.end_file("a.txt").unwrap();
        st.begin_file("b.bin", 0, 0).unwrap();
        st.end_file("b.bin").unwrap();
        assert!(st.files_end(2).unwrap());
        assert!(st.is_complete());
        let paths = st.paths();
        assert_eq!(paths.len(), 2);
        assert_eq!(std::fs::read(&paths[0]).unwrap(), b"hello");
        assert_eq!(std::fs::read(&paths[1]).unwrap(), b"");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn staging_rejects_path_like_names() {
        let mut st = DragStaging::new(7, staging_dir("names"), 1 << 20);
        for bad in ["../evil", "sub/dir.txt", "sub\\win.txt", "..", ".", "", "/abs.txt"] {
            assert_eq!(
                st.begin_file(bad, 0, 0),
                Err(DragStageError::BadName),
                "name {bad:?} must be refused"
            );
        }
    }

    #[test]
    fn staging_rejects_out_of_order_overcap_and_short_files() {
        let dir = staging_dir("strict");
        let mut st = DragStaging::new(7, dir.clone(), 10);
        st.begin_file("a.txt", 5, 2).unwrap();
        assert_eq!(
            st.chunk("a.txt", 1, b"x"),
            Err(DragStageError::ChunkOutOfOrder {
                expected: 0,
                got: 1
            })
        );
        assert_eq!(st.chunk("a.txt", 0, b"toolong!"), Err(DragStageError::OverCap));
        st.chunk("a.txt", 0, b"he").unwrap();
        assert_eq!(st.end_file("a.txt"), Err(DragStageError::Incomplete));
        // Declared aggregate beyond cap refuses at begin.
        assert_eq!(st.begin_file("big.bin", 100, 1), Err(DragStageError::OverCap));
        // Count mismatch at FilesEnd.
        st.chunk("a.txt", 1, b"llo").unwrap();
        st.end_file("a.txt").unwrap();
        assert_eq!(
            st.files_end(2),
            Err(DragStageError::CountMismatch {
                expected: 2,
                got: 1
            })
        );
        assert!(st.files_end(1).unwrap());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn staging_unknown_and_duplicate_files() {
        let mut st = DragStaging::new(7, staging_dir("unk"), 1 << 20);
        assert_eq!(st.chunk("nope", 0, b"x"), Err(DragStageError::UnknownFile));
        assert_eq!(st.end_file("nope"), Err(DragStageError::UnknownFile));
        st.begin_file("a.txt", 0, 0).unwrap();
        assert_eq!(st.begin_file("a.txt", 0, 0), Err(DragStageError::DuplicateFile));
    }

    #[test]
    fn new_drag_after_drop_is_accepted() {
        let mut s = DragSession::default();
        let now = t0();
        begin(&mut s, now);
        s.drop(7).unwrap();
        s.begin(8, vec!["text/uri-list".into()], now).unwrap();
        assert_eq!(s.transfer_id(), Some(8));
    }
}
