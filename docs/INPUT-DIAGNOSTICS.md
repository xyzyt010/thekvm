# Input diagnostics & rapid-prototyping logs

TheKVM keeps a compact, always-on input trace in the existing logs so a
single test run is enough to reconstruct click / double-click / drag /
scroll / handoff problems on both machines.

## Where the logs live

| Role | Process | Log location |
|---|---|---|
| Driver (sender) capture, routing, wire send, handoff StateSync | `kvm-ui` child `kvm-daemon connect` | `~/.config/thekvm/link-<peer>.log` (latest by mtime) |
| Receiver (station) StateSync, accepted input, injection | `kvm-daemon serve` (systemd) | `journalctl -u thekvmd` |
| UI / clipboard relay / discovery | `kvm-ui` | `~/.config/thekvm/ui.log` |

Always-on lines (default; disable with `THEKVM_INPUT_DIAG=0`):

- `input capture button` — a physical button transition was recorded by the
  capture thread; includes the full held-button set after the event.
- `input route local` / `input route forward` — router decision for a
  button/key.
- `input send` / `input recv accept` — accepted wire click/key with sequence.
- `input recv dropped duplicate` — receiver dedup rejected a replay.
- `input statesync send` / `input statesync recv` — the exact pressed buttons
  and keys carried across a handoff. A held `Left` here with no physical
  button down is caught by the X11 stale-Left guard (`XQueryPointer`; it logs
  `input statesync: cleared stale Left button`).

The normal teardown lines remain useful summaries: `topology episode ended`
on the sender (motion/wheel/smooth/coalesced counters) and
`input session ended` on the receiver (`applied_*`, `buttons`, `keys`,
`wheel`, `smooth`, drop counters, end reason).

## Verbose per-event tracing

Set `THEKVM_TRACE_INPUT=1` (also accepts `true`/`on`/`all`) in the process
environment to add raw event-level lines:

- X11: raw key/button press+release with source device id and grab mode,
  dropped master duplicates, ignored own-injector events, smooth-scroll
  derivation, raw motion deltas.
- Daemon: capture key/wheel events, wheel send/receive events, skipped
  duplicate records.
- StateSync/wheel/route lines across all backends.

For the user-session controller (sender side), relaunch the UI with the env
var, for example:

```sh
DISPLAY=:0 XAUTHORITY=$HOME/.Xauthority THEKVM_TRACE_INPUT=1 setsid -f /usr/bin/kvm-ui
```

For a systemd service, add a temporary drop-in and restart:

```sh
sudo systemctl edit thekvmd
# [Service]
# Environment=THEKVM_TRACE_INPUT=1
sudo systemctl restart thekvmd
```

Verbose motion lines can be noisy; turn it back off once the trace is
captured.

## One-shot collection from one or two machines

`tools/collect-input-diagnostics.sh` gathers the environment/backend
selection, `kvm-daemon doctor` + `status`, systemd status, latest link log,
UI log, and input-device list into one output directory. It never reads
identity keys or prints secrets.

```sh
# both machines (SSH key optional; use the address/key already trusted for ssh)
sh tools/collect-input-diagnostics.sh \
    --remote ys01@192.168.1.12 \
    --key ~/.ssh/id_ed25519
```

The output directory defaults to `/tmp/opencode/thekvm-diag-<timestamp>` and
contains `local-bundle.txt`, `remote-bundle.txt` (when `--remote` is given),
and a copy of the daemon/UI logs when available.

## Quick triage

```sh
# Sender: did the click arrive from the OS and get forwarded?
grep -aE 'input (capture|route|send|statesync)' ~/.config/thekvm/link-*.log | tail -80

# Receiver: did StateSync carry any held controls, and did clicks arrive?
journalctl -u thekvmd --since '10 minutes ago' --no-pager \
  | grep -E 'input (statesync|recv)|input session ended' | tail -120

# Did the receiver clear a stale Left at entry?
journalctl -u thekvmd --since '10 minutes ago' --no-pager \
  | grep -E 'stale Left|statesync'
```

For X11 specifically, verify the backend line says
`using XInput2 raw capture backend` and that `capture backend census` shows
`hook_button` increasing when physical clicks are made. On Wayland the
startup line names the portal or `evdev kernel capture backend for Wayland
session`; `kvm-daemon doctor` reports the environment and `/dev/uinput`
availability.
