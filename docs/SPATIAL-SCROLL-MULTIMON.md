# Spatial multi-edge, scroll pipeline overhaul, multi-monitor phase 1, logs polish

## Spatial multi-edge mode (2D grid crossings)

The grid editor was already truly 2D (5×3) and the core router already
knew Top/Bottom neighbours — what was missing was everything around it.
Now implemented end-to-end, GUI otherwise untouched:

- **Axis toggles** (Settings → Devices, multi-node on): *Horizontal edges
  (left/right)*, *Vertical edges (top/bottom)*, both default ON, plus
  *Wrap around outer edges* (default ON). Persisted in `mesh-grid.json`,
  carried in `MeshConfig` (serde-defaulted ON for old peers), applied to
  every machine's `Layout` (`horizontal_edges`/`vertical_edges`/
  `wrap_edges`, serde-defaulted ON). Toggling re-pushes the grid live.
- **Wrap on all outer edges**: pushing off the far right of 2 or 4
  re-enters the left edge of 1 or 3 (same row); bottom of the last row
  wraps to the top of the first row in its column (same on columns).
  Wrap OFF = bare clamp. Still gated to 3+-screen arrangements (a plain
  pair never wraps).
- **Sender link guard relaxed** (the main 2×2 blocker): a linked child
  may now cross directly to any *placed, pinned* neighbour, not only its
  linked peer (TLS pinning still verifies). Geometry adoption now uses
  the actual target screen's fingerprint at all three sites.
- **Vertical facing return fixed**: exiting the peer above's bottom edge
  now lands on this screen's TOP (facing) edge with the refractory armed
  there — non-facing vertical reports keep their pinned mapping.
- **Mesh distribution holes closed**: apply resolves real device
  names + addresses from the peer book (no fingerprint-prefix names);
  self is identified by fingerprint everywhere; the receiver overwrites
  its self-screen name with its real `device_name`; startup repair no
  longer collapses a saved spatial mesh to a pair; `PushMesh` now also
  self-applies on the pusher; a mesh push now pins neighbours whose
  address rode along (`MeshScreen.address`, additive); the UI poll
  mirrors a *received* grid into the user config the sender child reads
  (split daemon/user-dir deployments).

Verified by new core tests: 2×2 neighbours in all four directions, axis
gates, row+column wrap on/off, facing vertical return landing.

## Guide pages 5–6 + contrast

- Page 5 ("Spatial mode: several computers in a grid") now draws the
  real 2×2: 1 top-left, 2 top-right, 3 = THIS PC bottom-left (lit top +
  right edges), 4 bottom-right, arrows on all internal edges, the three
  real toggles, and wrap/clamp explained. Ideal = 4; 3 in an L works.
- Page 6 relabelled to what it covers: "Clipboard, lock screens &
  everyday tips".
- `MonitorCard` gained top/bottom edge bars + chevrons (same visual
  language as left/right).
- Contrast: guide step circles are now accent-panel fill + accent-text
  (was bright green + white). Primary button text is near-black on the
  dark theme's bright green, white on the light theme's deep green.

## Settings gear

Reverted to the **original minimal gear outline** (my teeth/ring
replacement is gone). It rotates **+20° on hover only** (the whole
button highlights as before), springing back counter-clockwise on
hover-out; clicking never rotates it; reduced-motion keeps it still.
Rotation is baked (11 pre-rotated literal paths, 2° steps) because the
software renderer ignores transforms and per-point expressions
overflowed the Slint compiler.

## Logs viewer polish

- Proper overlay scrollbar (hairline at rest, draggable thumb on
  hover/drag) matching the page scrollers.
- Bigger text (14px) in a taller canvas (280px).
- **Concise feed (Deskflow-style)**: routine chatter is stripped —
  clipboard-relay offers, poll ticks, presence leases, repaint guards,
  scan summaries — leaving connection/session/crossing/pairing lines
  and all WARN/ERROR. Caps reduced (daemon 80 / ui 60 / link 120).
- Dropdown text bumped to 16px (device + role, closed and popup).

## Scroll pipeline (1:1 native feel preserved, losses fixed)

Audited end-to-end; fixes landed:

1. **Windows dedup (critical)** — signum-only matching ate genuine
   ticks at trackpad report rates. Now subtractive/magnitude-aware:
   each channel records unmatched travel; counterparts consume up to
   that magnitude and forward only the residual. Own-echo suppression
   is the same magnitude-bucket mechanism (was: drop everything raw
   for 30ms after any own wheel).
2. **Stall debt** — a best-effort wheel send that stalls no longer
   loses the scroll distance: it is banked per session and merged
   into the next wheel send (detents re-quantized with remainder kept).
3. **X11 Core-grab fallback** — smooth-scroll valuators now derive
   BEFORE the core early-out, so Mint-class servers that refuse XI
   grabs keep smooth resolution while driving instead of detent clicks.
4. **Wayland axis** — continuous values are pixel units (scaled ×8 into
   120ths, banked) and vertical is negated (libei positive = down);
   `AxisDiscrete120` vertical negated too. Scale constant needs
   on-device calibration (no Wayland machine in the fleet).
5. **evdev touchpad** — two-finger pan is span-normalized from the
   device's real ABS range (16 detents/full span, PTP parity) with
   fractional banking; the 300-unit discard gates are gone (fast flicks
   no longer lose their first chunk); SYN flush is per-axis (a detent
   on one axis is no longer eaten by hi-res on the other).
6. **PTP** — horizontal now follows `ScrollDirection` too (was:
   vertical matched local feel, horizontal ran opposite); pan travel
   during an engaged pinch is banked and emitted on release instead
   of being consumed-and-lost.
7. **Fold cap 8→3** packets (timing preserved, displacement identical).
8. **Windows receiver** — >100-notch deltas bank the overflow as debt
   for the next call instead of clamping it away; cleared on release.
9. **Legacy priority arm** now applies the smooth→detent downgrade
   (overflow wheels parked there could previously cross raw to an old
   peer and kill its stream decode).
10. **Capture thread** — `pending_wheel` flushes on any other event and
    at thread exit (glide tails no longer strand).
11. Small: raw-wheel both-flags anomaly resolves to vertical only;
    Linux MT pinch accumulates pending zoom across a poll flurry;
    Android JNI pinch banks sub-detent remainders.
12. Left alone deliberately: channel reordering by `event_id` (biased
    select still prioritises keys — ordering keys ahead of queued
    wheel is usually what users want during Ctrl+wheel), capture-side
    flick inertia (needs on-device tuning), and the stream
    partial-frame hazard on timeout-cancel (frames are ~60 B and
    complete in one write in practice; debt banking covers the loss).

## Multi-monitor recognition — phase 1 (detection)

Per the phased plan (full per-monitor routing is phase 2+, needs a real
2-monitor machine to verify):

- `kvm-platform::display`: Windows `EnumDisplayMonitors` +
  `GetMonitorInfoW` + per-monitor DPI (logical rects, signed origins,
  OS keys); Linux `xrandr` parse (signed offsets); signed cursor
  position helper.
- Daemon logs the enumerated set at startup; the session child
  publishes `displays[]` in `local-geometry.json` next to the dims.
- `kvm-core::MonitorRect` pure math (contains/local/virtual mapping,
  negative origins) with tests. No routing change this phase.

## Tests

core 87 (4 new spatial + 1 monitor-rect), daemon 112, protocol 54,
platform 56+2 (dedup/monitor tests; 1 pre-existing environment-bound
shield-stacking test fails while another app is topmost at the cursor
— unrelated to these changes), android-jni 2, ui 17 (log rank/noise).

## Physical verification still yours

2×2 spatial crossing feel (all four directions + wrap), axis/wrap
toggle behaviour live, scroll feel on trackpad + wheel (both OSes),
gear hover-only rotation, logs readability, guide page 5 diagram.
Wayland scroll scale and multi-monitor phase 2 need hardware.
