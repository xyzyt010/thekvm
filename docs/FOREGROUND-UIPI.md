# Elevated foreground blinds capture (UIPI) — root cause and fix

Date: 2026-12-10
Builds: Windows daemon `cff31bce353fe086…` (fix), commit `1c9055f`.

## Symptom

"Sometimes when the app window is not active or not in the foreground,
especially when a UAC admin terminal is running, it refuses to go to the
other machine via cursor without the app window being in foreground."

## Root cause

Windows **UIPI** (User Interface Privilege Isolation): a process at medium
integrity cannot observe input destined for a higher-integrity window.
Low-level hooks (`WH_MOUSE_LL`) and RawInput sinks (`WM_INPUT` +
`RIDEV_INPUTSINK`) are both filtered when the foreground window belongs to
a higher-integrity process (elevated terminal, Task Manager, Device
Manager, an elevated OpenCode, …).

The logged-in sender — the UI-supervised `connect` child — runs at medium
integrity, so while an elevated window is foreground it receives **no**
mouse/keyboard events at all: no motion, no edge push, no crossing. Focus
a medium window (e.g. TheKVM's own UI) and events resume instantly, which
reads exactly as "needs the app in foreground".

## Evidence (live, this machine)

- Foreground OpenCode was high integrity (`TokenIntegrityLevel` refused a
  medium process's query with access-denied; explorer/daemon/UI read
  medium `S-1-16-8192` normally).
- Scripted crossing (injected `mouse_event` deltas) with that foreground:
  **zero** router lines, zero census movement — the capture child saw
  nothing. The identical script with a medium foreground crosses cleanly
  (2026-12-09 06:55 UTC journal).
- Public documentation confirms the mechanism (AutoHotkey/UIAccess
  literature, `WM_INPUT` blocked by Device Manager, LL-hook stop in
  Task Manager).

## Fix

Capture for the logged-in sender now runs in a **SYSTEM capture helper**
(system integrity, observes every window regardless of foreground):

- The connect child asks the service over the local control pipe
  (`ControlRequest::SpawnCaptureHelper`, new) to spawn one
  `--capture-helper` on `winsta0\default`, dialing back to the child's
  loopback listener with a caller-minted token (the existing helper
  bridge, previously only used by the unattended service controller).
- Events stream home over the existing authenticated loopback pipe;
  `EchoCount` / `ParkHint` / `CaptureCensus` relay frames keep the
  auto-yield signal, homecoming park hint and census journal truthful
  when the hooks live in the helper (`kvm_platform::note_inbound_echo` /
  `note_park_hint` / `note_backend_census`).
- Suppression syncs from the child's exclusive flag (gated by the
  force-release latch, so the watchdog still disarms the helper within
  one poll). Dropping the backend closes the stream: the helper sees
  EOF, releases locally, exits — no orphan hooks after a kill.
- Failure to spawn (portable installs with no SYSTEM service) falls back
  to the previous in-process capture, retried at most once a minute.
  `THEKVM_SYSTEM_CAPTURE=0` forces in-process capture (rollback/A-B).

No UAC prompt and no code signing are introduced: the service already
spawns SYSTEM helpers for lock-screen control, and the control pipe is
already a full-trust local boundary (it can export the machine identity).

## Verified live

Journal after deploy: `sender capture via SYSTEM helper connected`,
crossing with exact deltas (`dx=-78 dy=0` …), legitimate edge return.
Receiver placement on Mint unchanged (`placed cursor at entry x=1439`).

## Scope

Windows sender capture only. Mint's receiver and the Windows receiver
(service-side SYSTEM injection helpers) were already integrity-proof.
Portable Windows installs (UI-spawned user daemon, no service) keep the
medium-integrity limitation — there is no SYSTEM process to borrow.
