//! Lightweight runtime diagnostics switches shared by platform + daemon.
//!
//! `THEKVM_TRACE_INPUT=1` (or true/on/all) turns on verbose per-event input
//! tracing through the normal `tracing` sinks (UI link log / system journal).
//! The hot path only pays an atomic/bool check when disabled.

use std::sync::OnceLock;

/// Whether verbose input-event tracing is enabled for this process.
pub fn input_trace_enabled() -> bool {
    static ENABLED: OnceLock<bool> = OnceLock::new();
    *ENABLED.get_or_init(|| {
        std::env::var("THEKVM_TRACE_INPUT")
            .map(|value| {
                matches!(
                    value.trim().to_ascii_lowercase().as_str(),
                    "1" | "true" | "yes" | "on" | "all"
                )
            })
            .unwrap_or(false)
    })
}

/// Whether always-on compact input state diagnostics are enabled (default on).
pub fn input_diag_enabled() -> bool {
    static ENABLED: OnceLock<bool> = OnceLock::new();
    *ENABLED.get_or_init(|| {
        !matches!(
            std::env::var("THEKVM_INPUT_DIAG")
                .unwrap_or_default()
                .trim()
                .to_ascii_lowercase()
                .as_str(),
            "0" | "false" | "no" | "off"
        )
    })
}
