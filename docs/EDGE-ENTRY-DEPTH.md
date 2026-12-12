# Edge entry/exit depth: overshoot entries, live truth veto, invisible park

Date: 2026-12-12. Follows docs/EDGE-CENTRE-ACK-HOTPATH.md.

User reports after that round: (1) exit still fires before the visible
cursor touches the edge, worse on back-and-forth same-edge cycles;
(2) Windows visibly hides the cursor, takes it to the middle of the
screen, then conceals it; (3) small movements feel uncontrolled vs
Deskflow. Three parallel audits (premature-exit math, park hide/show
timeline, Deskflow source mechanisms) pinned each one structurally.

## 1. Why exits fired before the edge (the 96px deletion)

Design intent (layout.rs): entry inset 96px so the peer needs ~100px of
sustained outward pressure before considering a hop home. But every
receiver snaps the entry onto the edge pixel (`snap_entry_to_edge`),
deleting the buffer while the sender's virtual cursor stays 96px
inside. Receiver hop then needs only 8px of overflow from x=0 —
a ~96px head start toward premature exit, every crossing, both ways.
Steady state after one cycle collapses further: return landing is 8px
inside, clamp ratchet pins at the border, refractory lifts on 64px
inward travel or 250ms expiry — re-exit cost ~16px.

Compounding it, the Mint receiver truth veto almost never ran: it
queried X11 via the daemon process's (empty) $DISPLAY instead of the
session sidecar display the entry warp uses, failing open on
effectively every hop, with 32px slack when it did run.

### Fixes (Deskflow model, internal only)

- **Overshoot entry** (negotiated capability `overshoot_entry`):
  landing inset = clamp(overflow-1, 0, 96) — gentle touch lands ON the
  edge pixel, fling lands deeper, momentum preserved. Wirepoint is
  always the edge pixel; remainder (capped at the landing inset)
  carries the receiver tracked cursor there. Sender-virtual ==
  receiver-tracked exactly. No receiver snap for negotiated peers
  (snapping a 0-distance wirepoint could even pick the wrong axis near
  corners).
- **Legacy peers**: snap stays, plus a hop-accumulator floor of -96
  (the deleted buffer restored as debit) so the two racers agree
  again. Inside-motion resets restore the floor instead of zeroing.
- **Hop state resets at every PointerHandoff** (no banked credit across
  park/re-entry).
- **Receiver phantom credit cap**: overflow events starting >64px
  inside credit at most EDGE_PUSH_PX-1 (mirrors the sender router) —
  one giant pull-back packet can no longer hop from mid-screen.
- **Receiver truth veto runs for real**: queried on the sidecar display
  (seeded X cookie, same contract as the entry warp), slack 32px -> 4px.
- **map_coordinate** adopts Deskflow's pixel-centre fraction
  ((v+0.5)/span): exact identity for equal spans, exact round-trips
  (540 -> 432 -> 540 across 1080<->864), <=1px corrections elsewhere.
- **park_inside deleted as a step-in**: refused crossings now pin the
  cursor ON the border pixel (Deskflow denial semantics) instead of
  stepping 8px inside — no invisible dead zone to re-travel.

Kept deliberately: EDGE_PUSH_PX=8 sustained credit and RETURN_INSET_PX=8
(user-required sustained pressure; with truth gating at commit on the
sender and a live veto on the receiver, credit can no longer accrue
while the visible cursor is short of the edge).

## 2. Why Windows showed the cursor at the centre (park ordering)

Two structural ordering flaws, verbatim the user's description:

- **Drive start**: `scroll_guard_pixel(true)` warped the cursor to the
  centre BEFORE creating the concealment shield. The hook thread —
  the only thread that can force the transparent shape — was busy
  executing that very function, so the normal arrow was drawn at
  centre for at least a frame on EVERY crossing (worse under load).
  Fix: shield first, `SetCursor(transparent)` forced, THEN the warp.
- **Drive end**: suppression release destroyed the shield
  asynchronously (arrow appears at centre), then the return arms
  awaited ReleaseAll (<=300ms) before warping to the landing. Fix:
  (a) warps moved BEFORE those awaits in ReturnHome / yield / idle
  arms; (b) a shield hold: release keeps the cursor concealed at the
  park (input still free immediately — only the visual shield lingers,
  600ms max) until the daemon's landing warp signals `show_cursor()`
  (new `HelperMessage::ShowCursor` for the SYSTEM-helper path; direct
  platform call in-process). Warp-while-hidden, then show AT the
  landing. The hold timer guarantees destruction on crash paths;
  force-release (watchdog/takeover) skips the hold.
- `resync_home_to_truth`'s warp now goes through CaptureGuard
  (ack-wait + show sequencing) instead of a direct platform warp that
  could dance centre->edge->centre->edge under the helper glue.

## 3. Small-movement control (Deskflow mapping)

Already Deskflow-parity and confirmed by audit: post-acceleration
sampled deltas (Windows park sampler; Mint X11 Core positions),
absolute receiver placement (no second acceleration), overflow
accumulation instead of drops. Added this round: exact entry
composition (above) removes the systematic small-distance offset after
every crossing; pixel-centre mapping removes <=1px along-axis drift;
the receiver phantom cap + live veto remove mid-screen hop-throughs
that read as uncontrolled jumps near edges. Known remaining divergence
(documented, chosen): chained multi-node hops still use the legacy
96px wirepoint (handoff_for_motion unchanged), and the sender-side
ReturnHome fallback remains when the receiver link is dead — normal
two-machine returns are receiver-hop driven, Deskflow-secondary style.

## Fast-fling round (same day, user-reported centre re-entry at speed)

The user reported the centre re-entry persisted on SUPER-FAST flings
from the Windows left edge and back, and asked for proper scaffolding
logs instead of slow synthetic pokes. Instrumentation added first,
evidence second, fixes third:

**Scaffolding (permanent).** Every homecoming warp now leaves a
`crossing record: homecoming warp` line (target, ack wait, verified
verdict). Every executed helper park warp is relayed home
(`helper PARK WARP relayed count=N block_local_at_warp=B`) with the
BLOCK_LOCAL state captured AT warp execution. A post-warp probe
samples the OS cursor at +60/+180/+400ms after ack-gated warps and
warns on park relapse (gated to not-driving samples). Crossing commits
log wire target + router virtual + remainder; receiver entries log
negotiated mode + hop floor; receiver hop decisions log the truth gap
(debug). Grep `crossing record` in
`%APPDATA%\TheKVM\link-192_168_1_12_42110.log` (Windows sender) —
a relapse shows as `POST-WARP PARK RELAPSE` or a park warp with
`block_local_at_warp=false`.

**Evidence at fling speed.** Most homecoming warps reported
`verified_ok=false`: the ±8px readback cannot pass while the hand is
still moving (cursor legitimately travels between retries), and one
probe caught the cursor back at exact park after a verified warp.

**Fixes from the evidence.**
- Verified-warp acceptance is now two-tier: exact (±8px) OR
  park-relative (far from park >64px and closer to target than park =
  landed-and-carried). A relapse (cursor AT park) fails both tiers and
  keeps retrying — the anti-relapse guarantee is what verification
  actually needed; still-hand precision is tier 1 when it applies.
- Post-pin delta clamp: after an OS-truth pin, the routed delta is
  clamped to ±96px from truth, killing synthetic park-relative
  mega-deltas (queued fling-tail events sampled against the park,
  recorded after the homecoming barrier) that phantom-crossed
  instantly from the landing (~50µs after return in live records).
- Probe gating fixed (discard samples taken while a new drive is
  legitimately parked), dead glue path BLOCK_LOCAL-gated.

**Verification.** Fast-fling harness (scripted ±48px bursts at 6ms):
8/8 cycles clean — all park warps `block_local_at_warp=true` (drive
starts only), all homecomings `verified_ok=true`, zero relapses,
landings exact modulo hand-travel tail. Final physical verification
at real hand speed remains the user's, now with one-line diagnosis
available from the records if anything recurs.

## Tests

kvm-core 82 (3 new overshoot tests + mapping updates), kvm-daemon 112,
kvm-platform 54, kvm-protocol 54 — all passing. Linux-only paths
(sidecar query, ungated snap) compile-verified via the Mint build.
Live synthetic verification (settled landings, Mint entry positions,
back-and-forth costs, fast-fling harness) recorded in the session report.
