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
    // 1 ms multimedia timer for the process lifetime: without it every
    // Sleep/timeout in the input path (warp settle, veto poll, capture
    // glue) quantizes to the default ~15.6 ms tick, adding up to a
    // frame of jitter per sleep — the "smooth on an idle machine, rigid
    // under load" signature. Never paired with timeEndPeriod: the
    // setting is process-wide and dies with the process.
    #[link(name = "winmm")]
    extern "system" {
        fn timeBeginPeriod(period_ms: u32) -> u32;
    }
    // SAFETY: a plain registration call with a value argument.
    unsafe {
        let _ = timeBeginPeriod(1);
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
/// calls cover launches outside the unit (a root shell, the capture CLI,
/// or the desktop UI/agent launched from their user session with the
/// shipped `cap_sys_nice` file capability) and are best-effort: an
/// unprivileged user whose binary was not installed with the capability
/// simply keeps the inherited priority. The values match the shipped
/// units (maximum user-space nice -20, oom -900) so launches outside
/// systemd are exactly as urgent under load as the service.
#[cfg(target_os = "linux")]
pub fn raise_priority() {
    // SAFETY: setpriority is a plain syscall wrapper with no memory.
    unsafe {
        let _ = libc::setpriority(libc::PRIO_PROCESS, 0, -20);
    }
    if let Ok(mut file) = std::fs::OpenOptions::new()
        .write(true)
        .open("/proc/self/oom_score_adj")
    {
        use std::io::Write;
        let _ = file.write_all(b"-900");
    }
}

/// Raise the calling thread — the capture reader, which blocks in
/// poll/read while idle, so a real-time slot can never spin-starve the
/// machine. SCHED_FIFO priority 1 needs CAP_SYS_NICE (the shipped system
/// units grant it via AmbientCapabilities, and the installers also set a
/// cap_sys_nice file capability for user-session launches); anywhere that
/// fails we keep the maximum per-thread nice (-20), and finally inherit
/// the process priority. This was previously a no-op on Linux, so the
/// sender path competed at ambient priority while the receiver sat at
/// nice -5 — exactly the "smooth until the machine gets busy" failure.
#[cfg(target_os = "linux")]
pub fn raise_current_thread_priority() {
    // SAFETY: sched_setscheduler with pid 0 targets the calling thread;
    // sched_param is a plain C struct. setpriority likewise.
    unsafe {
        let param = libc::sched_param { sched_priority: 1 };
        if libc::sched_setscheduler(0, libc::SCHED_FIFO, &param as *const libc::sched_param) == 0 {
            return;
        }
        let tid = libc::syscall(libc::SYS_gettid);
        if tid > 0 {
            // libc::id_t is u32 on Linux; tid > 0 was just checked.
            // Keep the process maximum (-20); never lower it as a fallback.
            let _ = libc::setpriority(libc::PRIO_PROCESS, tid as u32, -20);
        }
    }
}

#[cfg(target_os = "freebsd")]
pub fn raise_current_thread_priority() {}

#[cfg(target_os = "freebsd")]
pub fn raise_priority() {
    // SAFETY: setpriority is a plain syscall wrapper with no memory.
    unsafe {
        let _ = libc::setpriority(libc::PRIO_PROCESS, 0, -20);
    }
}

#[cfg(not(any(target_os = "windows", target_os = "linux", target_os = "freebsd")))]
pub fn raise_priority() {}

#[cfg(not(any(target_os = "windows", target_os = "linux", target_os = "freebsd")))]
pub fn raise_current_thread_priority() {}
