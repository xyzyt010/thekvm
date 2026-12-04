//! Process/thread priority escalation for the latency-critical daemon.
//!
//! A KVM's input path is useless if the OS schedules it behind ordinary
//! work: the daemon is a small, mostly-sleeping process that must wake
//! immediately for every motion event. Raising its class costs nothing
//! when idle and keeps it ahead of background load (the user's reported
//! "slow cursor under memory pressure"). This is deliberately the simple
//! OS mechanism, not a scheduler of our own.

/// Raise the whole process to the OS's high-priority class. Called once
/// at daemon startup; failure is non-fatal (the OS may refuse in a
/// sandbox), so the daemon keeps running at normal priority.
#[cfg(target_os = "windows")]
pub fn raise_priority() {
    use windows::Win32::System::Threading::{
        GetCurrentProcess, SetPriorityClass, HIGH_PRIORITY_CLASS,
    };
    // SAFETY: the pseudo-handle is always valid for the current process.
    unsafe {
        let _ = SetPriorityClass(GetCurrentProcess(), HIGH_PRIORITY_CLASS);
    }
}

/// Raise the current thread (the input hook / capture hot path).
#[cfg(target_os = "windows")]
pub fn raise_current_thread_priority() {
    use windows::Win32::System::Threading::{
        GetCurrentThread, SetThreadPriority, THREAD_PRIORITY_HIGHEST,
    };
    // SAFETY: the pseudo-handle is always valid for the current thread.
    unsafe {
        let _ = SetThreadPriority(GetCurrentThread(), THREAD_PRIORITY_HIGHEST);
    }
}

/// systemd applies `Nice=`/`OOMScoreAdjust=` to the service; these direct
/// calls cover launches outside the unit (a root shell or the capture CLI)
/// and are best-effort: an unprivileged user simply keeps the inherited
/// priority.
#[cfg(target_os = "linux")]
pub fn raise_priority() {
    // SAFETY: setpriority is a plain syscall wrapper with no memory.
    unsafe {
        let _ = libc::setpriority(libc::PRIO_PROCESS, 0, -5);
    }
    if let Ok(mut file) = std::fs::OpenOptions::new()
        .write(true)
        .open("/proc/self/oom_score_adj")
    {
        use std::io::Write;
        let _ = file.write_all(b"-500");
    }
}

#[cfg(any(target_os = "linux", target_os = "freebsd"))]
pub fn raise_current_thread_priority() {}

#[cfg(target_os = "freebsd")]
pub fn raise_priority() {
    // SAFETY: setpriority is a plain syscall wrapper with no memory.
    unsafe {
        let _ = libc::setpriority(libc::PRIO_PROCESS, 0, -5);
    }
}

#[cfg(not(any(target_os = "windows", target_os = "linux", target_os = "freebsd")))]
pub fn raise_priority() {}

#[cfg(not(any(target_os = "windows", target_os = "linux", target_os = "freebsd")))]
pub fn raise_current_thread_priority() {}
