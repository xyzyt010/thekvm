# Centre re-entry residual race + drive-loop hot-path slimming

Date: 2026-12-12. Follows docs/STRICT-EDGE-ENTRY-EXIT.md (previous round).

User report: deployed build still re-enters Windows from the middle
many times, fast crossings are not perfectly edge-based, and feel
degrades under CPU/RAM pressure. Verification requested this time.

## Residual centre race (why verified warp was not enough)

`warp_cursor_verified` readback can pass *before* the SYSTEM capture
helper's glue fires: daemon warps to the edge, readback (microseconds
later) sees the edge and returns OK, then the helper — still exclusive
because its command thread hasn't processed the release frame (5ms
poll + thread lag, worse under load) — processes the warp's own
generated hook event and glues the cursor back to the park centre.

Fix: **release acknowledgement protocol**. The helper's command thread
now replies `ExclusiveDone{enabled}` after actually applying
SetExclusive (writes serialised through a mutex with the capture
loop's frame writes). The sender daemon's backend reader mirrors the
applied state into a shared atomic exposed via
`CaptureBackend::exclusive_applied_flag()`; `CaptureGuard::warp_cursor`
waits (bounded 300ms) for a pending release to flip that flag before
warping. A warp issued after the ack cannot be glued — the helper's
samplers observe suppression already released. Older helpers never ack:
the wait is skipped and the verified-warp retry remains the fallback.
Older daemons ignore the new frame (wildcard arm).

## Drive-loop hot-path slimming (under-load smoothness)

Audit of the topology drive task found work proportional to clipboard
payload running at motion rate:

- **Per-event payload clones**: both select arms cloned the full
  latest text/image/files into every event's context. Now a loop-owned
  snapshot is rebuilt only when a latest-* slot is replaced
  (pointer-keyed; snapshot keeps old payloads alive so address reuse
  cannot fool the key), and the context borrows it.
- **Whole-payload hash per crossing**: `send_initial_clipboard`
  SipHashes multi-MB payloads before the unchanged-check. Signature is
  now memoized keyed by allocation identity, cache holding a clone
  (same no-reuse argument); regression test added.
- **Per-motion mutex snapshot for hotkeys**: gated to Key events
  (the probe early-returns for everything else anyway).
- **Per-motion Forward snapshot**: gated to wheel/pinch events (the
  only consumers of pressed-key state); the release-stall reconcile
  fetches fresh state on its rare path.
- **Windows near-edge truth resync**: every near-edge motion event
  (GetCursorPos is a local syscall) instead of 20ms — fast flicks no
  longer cross with a stale virtual position/fraction. X11 keeps 20ms.
- **Receiver native entry warp** now verified-with-readback like the
  sender side (service-proxy path was already acked).

Deliberately unchanged: clipboard transfer machinery inline in the
drive task (peer-paste/file triggers only; restructuring the
assembly/relay flow is higher-risk than the per-event wins above),
QUIC stream-lane timeouts (abandoning a timed-out frame write would
desync stream framing), and Linux sender-child privileges (systemd-run
scoping would break UI child supervision semantics — pid tracking and
orphan scopes; the shipped system agent units remain the privileged
path).

## Tests

kvm-core 79, kvm-daemon 112 (incl. signature-cache regression),
kvm-platform 54 — passing. Linux-only code verified via Mint build.
Functional verification (physical crossings, incl. under load) is the
user's, per standing instruction — except where noted in the session
report from live log evidence.
