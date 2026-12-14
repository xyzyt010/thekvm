# Smoothness / clipboard / Android round (0.9.99 refresh)

Evidence-based fixes from three deep audits (Deskflow+MWB research,
motion/scroll path audit, clipboard trace, Android text + trackpad +
mapping audits). Tests: core 89 · daemon 114 · platform 58 (+2 ignored)
· protocol 58 · UI 17 · android-jni 2 — all green. Linux platform
compile-checked (`--cfg libei`, gnu target); Mint native build deployed.

## Smoothness (native feel, Deskflow/MWB parity)

- Windows park sampling: banked fixed-point physical→logical delta
  conversion — sub-pixel progress is carried across events instead of
  truncated/erased by the re-park warp at 125% DPI (the "rigid, must
  wiggle" slow-motion killer).
- `timeBeginPeriod(1)` at daemon priority raise: sleeps no longer
  quantize to 15.6 ms under load.
- Edge budgets retuned toward touch-crossing: push 8→4 px, phantom
  guard 64→24, settle 40→16, return edge 20→10, unarmed escape 64→32,
  post-return clear 64→24 px / hold 250→90 ms, resync diverge 2→4 px.
- Sustained truth slack 0→2 px (DPI rounding disagreement caused
  veto→re-pin wobble loops at edges).
- Round-to-nearest in all DPI/coordinate scaling (capture + injector).
- Banked wheel-debt tail flushes on next motion/key event, not only
  the next wheel event — flicks no longer stop short then jump.
- Receiver stays absolute-placement (Deskflow/MWB model: positions are
  post-acceleration; relative would double-accelerate). Linux dual
  detent+hi-res report verified correct under Mint's libinput driver
  (hi-res wins in-frame); the observed "other apps" rigidity was
  sender-side quantization, fixed above.

## Clipboard files (copy/paste, all directions)

- Agent URI-as-text race fixed: a Linux file copy no longer ships its
  URI list as a text paste before the files leg.
- Content-based file fingerprints (basename+size+hash): agent-applied
  and UI-applied pastes dedupe regardless of staging path — the
  ping-pong echo loop is dead.
- Stale-revision stash fix: old file lists are never re-applied under
  a new revision.
- Windows-safe staging names (reserved chars/device names) — a Linux
  `a:b.pdf` no longer drops the whole list on Windows receivers.
- Windows CF_HDROP write retries `OpenClipboard` and frees on failure.
- X11 owner serves `STRING`/`text/plain` too; owner-thread death logs.
- `file://localhost/…` URIs decode correctly; non-UTF-8 names survive.
- Default clipboard cap 2→8 MiB; over-limit copies stop spamming the log.
- Windows Session-0 blind agent disabled (UI relay owns the clipboard).
- Live-verified before deploy: Win→Mint and Mint→Win file pastes land
  as real file lists (`text/uri-list`+GNOME target / CF_HDROP).
- OS-level drag-and-drop between desktops remains unsupported (no
  OLE/XDND interposition exists in the code); copy/paste is the
  supported path and is documented in the README.

## Android

- Text input: type-first-after-park no longer drops silently (typing
  claims/revives like clicks); delivery ack (`TextResult`) — the field
  clears only on confirmed injection, else text stays with a toast.
  Linux service text path seeds XAUTHORITY + recomputes display per
  text with `:0` fallback; paste mode honours the display; XTest
  scratch keycode always restored.
- Trackpad: honest gain (2.3×/2.0× double-count removed), boost knee
  900 dp/s cap +60% Euclidean, scroll without boost, tap displacement
  5 dp from origin, no phantom survivor clicks, per-second EMA on
  panel timestamps, historical replay for two-finger gestures.
- Auto-calibration: desktop logical width from session `Accepted` +
  live pad size → one slow full-pad traverse = ¼ desktop width on any
  machine (slider scales around it); density fallback for older peers.
- Absolute anchoring daemon-side: Android permit claim seeds tracked
  placement at the visible cursor (where credibly readable), so OS
  ballistics no longer rewrite the phone's calibrated map.
- Horizontal scroll sign decoupled to the repo-canonical trackpad
  convention; pinch advertised honestly and gated on acceptance.
- Pad fills the screen: bottom nav hides while driving.
- Writer coalesces queued motion after stalls (no stale-path replay).
- New APK published (asset refreshed under `v0.9.99`).

## UI / icons / GitHub

- ONE canonical mark (linked keyboard/mouse symbol from
  `packaging/windows/assets/logo.png`): regenerated exe ICO, tray PNG
  (embedded, replaces code-drawn glyph), Linux desktop icon, Android
  adaptive + legacy launchers, installer icon — all identical.
  Generator: `dist/gen-icons.ps1`.
- Main Connect/Disconnect button enlarged (44 px / 18 px label).
- Middle-dot separators replaced with em dashes throughout the UI
  (dropdowns, connected list, status lines; parsers updated together).
- Symmetry: "This computer" joins the peer grid (dot/number/label),
  equal pairing button widths, stray spacer removed, checkboxes
  centered, heading sizes unified.
- README rewritten short and professional (111 lines, current claims,
  honest drag-drop note, support matrix incl. Gentoo/Fedora/Arch).

## Deployed hashes (SHA-256)

- Windows daemon `6F7E0D310BB189DF51C3CD618B36A03EF7F127464DC381B99FE5DAD50F22BC11`
- Windows UI `FF5E94ABD70ABB520EF8773BBB1B0A6C5DB94BC698E46BDEB574E5D78D9448F2`
- Mint daemon `f0105f7c9370be0e72abc4505fa618a34fdb167d5b0ea8f0fb23d06af00e8c0f`
- Mint UI `361e0fe1d584b168e1a6513f2b99985d1b5bd94d1d70883ad829ec15806f4341`

Release assets refreshed under `v0.9.99` (see `SHA256SUMS.txt`).

## Addendum: UI polish + radar onboarding (same release refresh)

- Separators are straight hyphens (`name - address`) in dropdowns,
  connected list and status lines (parsers updated together); the
  em-dash pass was reverted in the same commit.
- Connect/Disconnect matches the dropdown anatomy exactly (36px,
  15px label) after the 44px hero size proved too big.
- Nearby devices caption: "TheKVM device(s) on this network - pick
  one and press Connect".
- Scroll section top dead space removed (spacer deleted, top padding
  12px→2px); Nearby card now starts the section.
- Connected Computers: normal weight (400) with a green underline
  bar; peer/this-computer names normal weight.
- First-run onboarding is exclusive: page 0 is now a radar canvas
  (expanding scan rings, this computer centered, live blips for
  discovered peers) plus numbered install steps for the other
  machine (Windows setup / Linux one-paste / Android APK). Reopening
  the guide afterwards starts at Roles (offset 2) - onboarding and
  the connect tour never appear in the guide again. Gated by
  `onboarding-mode`/`guide-offset`, set only on first launch
  (`guide-seen` marker unchanged).
- UI hashes after addendum: Windows `4DCEFF9F…`, Mint `a3c3f5cb…`
  (daemons unchanged). APK refreshed again (`c68d6dd2…`).

## Addendum 2: separators, symmetry anatomy, three Nearby layouts

- Separators are en dashes (`name – address`) in all user-facing
  strings (dropdowns, lists, statuses, Android); parsers updated in
  lockstep. (Hyphen-minus read too weak; em dash too long.)
- One control anatomy everywhere: 36px height, 8px radius, 15px/600
  labels, 12px side insets, 25px chevron slot; Device/Connect labels
  now truly vertically centered (missing height was the visible
  top-riding defect); Connect width floored stable; permanent
  spinner cell; Scan 36px.
- Status line moved under the Nearby header with a proper `→`
  arrow, 13px, shortened strings ("N found – pick one, press
  Connect"); the duplicated caption added earlier is removed.
- Connected Computers underline tightened to sit directly under the
  text (1px gap).
- Nearby card is selectable in Settings > General: Stacked (default)
  / Command bar / Grid - all three implemented, persisted UI-locally
  (`nearby-layout.txt`). Mocks used for the choice:
  `dist/mock-a.png` (Stacked), `mock-b.png` (Command bar),
  `mock-c.png` (Grid).
- UI hashes after addendum 2: Windows `ED893951…`, Mint
  `e58b250e…` (daemons unchanged). APK refreshed (`2a0ed877…`).

## Physical verification still yours

- Win↔Mint slow-motion feel + edge crossing touch (new budgets).
- Scroll feel in GTK apps (Files/terminal) vs browsers.
- Android: typing before touching pad; trackpad traverse fraction on
  each desktop; tap accuracy; horizontal scroll direction.
- Windows service (Session-0) Android drives stay relative (no
  credible cursor read there) — interactive/UI-spawned drives anchor.
