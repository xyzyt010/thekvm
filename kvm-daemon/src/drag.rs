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
