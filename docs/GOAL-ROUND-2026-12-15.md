# Goal round 2026-12-15 — service/startup, symmetry, Linux clipboard/lock, LVGL parity

## Windows service & startup (from the banner screenshot)
- **ERROR_PIPE_BUSY (231) misclassification fixed**: `classify_control_error`
  now maps raw OS error 231 to a new `ControlFailure::Busy`. The poll loop
  keeps last-known connected/session state, logs throttled, and only after
  60 s of continuous busy raises the restart banner — no more false
  "Daemon not started: All pipe instances are busy" against a healthy service.
- **Start service actually recovers**: `start_machine_service` now runs
  `sc config TheKVM start= auto` before `sc start` (a service left
  `start= disabled` by an older build's Quit could never be started —
  error 1058 was the "button does nothing"), in one elevated shell, then
  poll-waits up to 15 s for RUNNING. `restart_machine_service` poll-waits
  for STOPPED instead of a fixed 2 s sleep, same enable+start.
- **Never without the service**: `ensure_user_daemon` gained the Windows
  guard Linux already had — when the packaged `TheKVM` service is
  installed it refuses to spawn a user-session daemon (split identity,
  port 42110 fight, pipe-pool stacking). Dev machines without the service
  still spawn as before.
- **Banner alignment**: cross-axis centring was a no-op comment
  (`alignment: center` centres only the main axis). Banner now pads
  5 px top/bottom (centres the 24 px button in the 34 px strip) and both
  texts take full inner height; spinner slot full-height centred.
  Settings gear button optically centred (y 3px → 7px in its 52 px row).
- **Startup speed**: de-race jitter 250–1450 ms → 0–300 ms with 150 ms
  follow checks; poll backoff 15 s → 5 s after 10 failures; UI relink
  first retry 20 s → 2 s; daemon episode handshake bounded to 3 s
  (`open_episode_stream` wrapper) so a peer queueing approval can no
  longer hang a dial forever.

## Symmetry, shutdown detection, same-IP identity
- **UI "Live" now expires**: when a verified child's relay reports
  `waiting` (peer vanished, child in reconnect backoff forever), the UI
  clears verified state immediately — button reads "Connecting…",
  roster stops claiming Live against a powered-off peer, and re-verifies
  by itself when the peer returns. Previously nothing cleared it (child
  process never exits during backoff).
- **Fingerprint-first roster**: linked-peer matching now keys on the
  peer fingerprint learned from daemon Status sessions
  (`SESSION_PEER_FP`), falling back to dialed address only before any
  session is seen. Address-heal/DHCP flapping no longer drops the
  roster to Idle mid-link. Trust was already fingerprint-keyed
  (TLS pinning rejects a different device at the same IP; unpinned
  Hellos are rejected) — verified in code, unchanged.
- **Zombie child slot**: `child_running()` now probes `try_wait()` —
  a dead-but-unreaped child no longer blocks follow-link transitions
  and dial-backs.
- Receiver leases were already sound (QUIC idle 15 s, app lease 45 s);
  the visible stale-connected bug was the sticky UI flag above.

## Dots + button text (all four UIs)
- Status dots are now **bullseyes** everywhere (production, Alt-A,
  Alt-B, LVGL): grey outline ring + inner filled dot (white dark /
  dark-grey light) with a clear gap; idle = hollow ring alone.
  Production: 8 sites converted to nested ring+inner. Alt-A `StatusDot`,
  Alt-B `Dot`, LVGL `ui_widgets_dot_state` likewise. Verified live in
  production screenshot and Alt captures.
- Connect/Disconnect button: `session-active && !session-verified`
  now reads **"Connecting…"** (production + LVGL mock settle state);
  "Disconnect" only once verified.

## Linux: clipboard files, double-click, lock/greeter
- **Baseline-eating bug (root cause of first-copy/file-copy loss)**:
  clipboard polls consumed their CB-01 baseline on first *sighting* —
  when the clipboard was empty at spawn prime (Linux polls error with
  no owner), the first real user copy became the baseline and its
  fingerprint then suppressed it forever. All three flavour polls
  (text/image/files) now consume the baseline on first *poll*.
- **Single-leg election (files)**: when the UI supervises a connect
  child, the child agent skips the files leg both ways — the UI relay
  is sole sender, sole applier (fixes the live-verified echo where Mint
  re-offered Windows' own staged file back). Text keeps both legs
  (identical content dedups on the wire). Unsupervised (greeter/headless)
  children keep the agent leg.
- **gnome-target refusal burn**: `read_file_list_os` now settles a
  target immediately on a `property == None` SelectionNotify refusal
  instead of burning the full 400 ms — Thunar/Nautilus
  `x-special/gnome-copied-files`-only owners read on the first try.
- **Conversion property was not an atom (the big one)**: `read_file_list_os`
  passed a `generate_id()` resource number as the selection-conversion
  property. The server replies BadAtom, the cookie check fails, and the
  target is silently skipped — the files poll NEVER worked for any
  owner (only the relay's text-decode fallback ever carried files,
  and only for uri-list owners). Now interns a real
  `THEKVM_CLIPBOARD_READER` atom. Verified live end-to-end: Mint
  `x-special/gnome-copied-files`-only owner → relay offer → serve
  forward → Windows `Get-Clipboard -Format FileDropList` lists the
  staged file with byte-exact content.
- Note: the Mint host clock is ~5.5 h fast (its local time reads IST
  while UTC stamps trail Windows by 5.5 h) — log timestamps across the
  two machines differ by that offset; worth fixing at the OS level.
- **Pending file copy**: a suppressed URI-list text now arms a pending
  state that polls the files leg every tick (3 s expiry, loud warn)
  instead of losing the copy when the first conversion lags.
- **Folder copies** no longer vanish silently: they log a clear warn
  (folders are not transferred as files yet) and leave the peer
  clipboard untouched. Recursive folder transfer is future work.
- **Relay URI decoder deduplicated** onto the platform decoder
  (localhost/comment handling).
- **Serve-forward drops are loud** (WARN with generation/kind/cap).
- **Double-click**: Linux uinput injector no longer de-duplicates
  button transitions against held state — a lost release upstream made
  it deterministically eat the second press (one click seen). No
  debounce/coalescing existed anywhere else (verified by audit).
  Sender-side motion-drain time-slicing remains a noted follow-up;
  arrival-time double-click windows (250 ms GTK) are the residual risk.
- **Lock detection (Mint/Xfce)**: exact-phrase locker matching
  ("is active" but never "is inactive" — the substring bug read the
  unlocked state as locked). Added MIT-SCREEN-SAVER query
  (`kvm_platform::clipboard::x11_screensaver_active`) as the signal
  that works from the `thekvm` service user (light-locker never sets
  logind LockedHint and answers only on the session bus); the UI's
  existing `xhost +SI:localuser:thekvm` grant enables it, including
  after sleep/resume with the UI closed. Saver ON reads as locked.
- **Greeter child observability**: pre-login child stderr now pipes to
  the journal instead of `/dev/null` (boot failures were invisible).
  Note: outbound greeter clicks still need the user's physical test
  (restart → LightDM greeter → push edge to Windows), as does
  lock-with-UI-closed admission and sleep/resume.

## Drag-and-drop (honest status)
- Held-button edge crossing already carries state: `PointerHandoff` +
  `StateSync` at handoff presses the held button on the peer, so
  window drags and text-selection drags continue across the edge;
  return home sends `ReleaseAll`. Verified in code; physical drag
  test is the user's.
- **True file drag-and-drop is NOT implemented** (no OLE↔XDND bridge
  exists). A file dragged from Explorer/Thunar cannot complete a
  native drop on the peer. File *copy/paste* (the working path,
  confirmed by the user Win→Linux and now fixed Mint→Win) is the
  supported transfer. A real bridge needs new wire messages
  (drag-enter/motion/drop + file bytes via the existing Files
  channel) — designed here as future work, not faked.

## LVGL (DESIGN C) parity pass
- **Fonts**: TinyTTF system sans (Segoe UI / Consolas / Segoe UI
  Symbol) at exact Slint px sizes and true weights via `th_font()`
  (cached, Montserrat fallback). DPI event-density correction
  (SDL multiplies Win32 coords by display density — clicks drifted
  bottom-right; now divided out, fonts scale by drawable ratio).
- **Shell**: tab bar + permanent status bar replaced by the Slint
  navigation — 52 px title (27/800) + Settings button header on main,
  Settings as a pushed view with back header (26/800) + centred
  264×36 Devices|General segmented pill, Guide as pushed view with
  back chevron (returns to its opener), transient 7 s notice strip.
  `--screen=devices` opens Settings on the Devices segment.
- **Theme**: exact Slint tokens (#1c1c1c one canvas, #323232 borders,
  #262626 hover, #4a4a4a strong, accent family), no card shadows.
- **Connect**: 36 px control family (Scan 86×36, dropdowns 36, role
  140×36, Connect 118×36), 13 px scan/explainer lines → arrow,
  "Connecting…" interim state, scan "…" cycle fixed, demo button
  removed, bullseye dots (10 px, bold numbers, left-packed address),
  Android dash rows already present.
- **Settings**: flat Slint layout — 36 px toggle rows at 17 px,
  48×28 switches, flat name/clipboard rows, Allowed devices 48 px
  rows (22/700 index, 17/600 name, 32×32 overflow), renumbered 1..3.
- **Devices/MonitorCard**: 160×118 Slint anatomy (title 11/800 ls1,
  name 15/700, 3 px bars + chevrons, bottom-centre LED, dimmed =
  55% opacity), sticky selection paint removed.
- **Pairing**: sentence-case amber headers, code 29/800 ls6,
  Allow 96 primary / Deny 96 secondary (no red), outgoing
  Codes-match/Cancel 110, checkbox default-checked, content-height card.
- **Input**: wheel scrolls the scrollable ancestor directly (LVGL's
  enc_diff path no-ops until first press); keyboard indev with default
  focus group (Tab/arrows/Enter, TEXTINPUT typing into textareas,
  accent focus borders) — verified via posted-message probes
  (Tab focus + notice + scroll-to-focus all fire).
- **Guide**: 27/800 titles, 15 px bodies, 36 px footer
  (Back 84 disabled on p0 / Skip 92 / Next 84→150), radar timer paused
  off page 0.
- Still deferred (audit items, next segments): hover cursor
  shaping, light theme, custom overlay scrollbars. (Guide numbered
  step circles and Connect/Scan spinner arcs landed in round 2;
  the custom role dropdown popup landed in round 3; the
  arrangement mesh landed in round 4; inline pairing surfaces +
  floating banners landed in round 5; guide MonitorCard diagrams +
  expanding-ring radar landed in round 6; the SET-06 overflow menu
  landed in round 8; the discovery sheet landed in round 10.)

## Round 2: clipboard root causes + LAN security hardening
- **Clipboard baseline**: polls consumed their startup baseline on
  first *sighting*; an empty clipboard at prime swallowed the first
  real copy forever. Now consumed on first *poll*.
- **Conversion property was not an atom**: `read_file_list_os` passed
  a `generate_id()` resource number as the selection-conversion
  property → BadAtom → every conversion silently skipped. The files
  poll never worked for any owner. Now interns a real
  `THEKVM_CLIPBOARD_READER` atom. Verified live end-to-end (Mint
  gnome-only file copy → Windows FileDropList, byte-exact).
- **Epoch-ban FIFO**: ended-link ban sets (local + peer) wholesale-
  cleared at 32 entries, un-banning every dead epoch at once. Now
  bounded FIFO `VecDeque` — oldest ages out one by one
  (`ban_fifo_evicts_oldest_only` test).
- **Address heal cannot retarget**: `heal_peer_address` no longer
  falls back to the first book entry, accepts only the target peer
  (fingerprint, or same-name + pinned for re-paired identities), and
  resolves only the target's hostname — a different trusted machine
  squatting a stale address can no longer silently take over a dial.
- **Sibling dial identity enforced**: on the relaxed TLS path the
  presented fingerprint must be exactly the intended peer or the
  sibling address owner (checked on the same connection); accepted
  sibling dials log a WARN with both fingerprints.
- Daemon tests 115/115, platform tests 58/58.
- **LVGL custom role dropdown (round 3)**: native `lv_dropdown`
  replaced by a Slint-parity pill (140x36, role glyph drawn from
  `lv_line` segments at the Slint path coordinates, 15px/600 label,
  200ms animated chevron, brief applying donut on pick) + 340x214
  top-layer popup with 68px caption rows, icon boxes, selected-row
  hover/check, outside-click backdrop close. Pill is Tab-focusable
  (Enter toggles, Slint combobox parity). Verified: offscreen
  `--screen=rolepopup` screenshot + SDL window keyboard probe
  (Tab-focus ring, Enter opens). Arrow directions follow pill
  semantics; Slint's popup passes its two arrow icons swapped
  relative to its own pill, so the pill meaning wins. Row mouse
  pick uses the same CLICKED dispatch as every LVGL button
  (synthetic mouse events do not reach the SDL window in this
  harness, so the pick itself was not click-verified).
- **LVGL arrangement mesh (round 4)**: the Devices page's mock 2x2
  flex grid is now the Slint ArrangementMesh: 166px panel, THIS PC /
  LINKED monitors at the 52px margins, near (green) + far (teal)
  crossing arrows landing exactly on the lit bar centres with heads
  on both ends, 38px chevron buttons with 450ms press flash, drag
  with vacated-slot ghost + magnetic target + centre-crossing swap
  preview, and 200ms ease-in-out settle on release/chevron/
  double-click. Monitor tiles gained all four named edge bars with
  line chevrons + `set_edges` so lit sides flip with the arrangement.
  Verified: offscreen devices screenshot; SDL keyboard probe (Tab to
  left chevron, Enter) captured the green flash, cards mid-slide
  with arrows tracking, and the settled flipped state with bars on
  the correct sides. Drag itself shares the verified CLICKED/PRESS
  dispatch (synthetic mouse cannot reach the SDL window here).
- **LVGL inline pairing + floating banners (round 5)**: the pairing
  modal (`ui_pairing.c`, deleted) is replaced by Slint's three
  surfaces: inline Connect-page ceremonies (outgoing compare-codes,
  incoming pairing, incoming link — both directions visible at
  once, verbatim copy/colors/sizes, shared approve/deny handlers),
  floating top-layer banners (amber pairing `#453008`/`#f59e0b`,
  green link `#123a2a`, both with the auto-connect checkbox), and
  the 400x52 amber clipboard toast with 5s auto-dismiss + close
  button. Verified: offscreen `--screen=pairing|incoming|linkreq|
  banners` renders (ctest now 6/6 incl. banners_screenshot); SDL
  keyboard probe Tabbed to the pairing banner's Allow, Enter
  dismissed the banner (link banner moved up, status notice fired,
  toast auto-dismissed at 5s).

- **LVGL guide diagrams + expanding radar (round 6)**: guide pages
  3-4 gained the Slint MonitorCard diagrams (edges pair with arrow;
  spatial 2x2 with double-headed arrows, per-tile titles via a new
  tile `title` override, top/bottom bars + vertical chevrons, and
  the three disabled axis toggles). The welcome radar now matches
  Slint's canvas: 252px, three expanding rings (36->240px over a
  36-tick cycle,
  fading), sin-pulsing blips at the same fractional positions, and
  the accent centre glyph. Verified: offscreen guide/guide3/guide4
  renders (one wrong-side bar from a positional-initializer slip
  caught by pixel sampling and fixed); SDL live probe showed rings
  mid-expansion (1903 differing px between frames 1.3s apart). Body
  copy remains the LVGL condensed text; diagram order is
  title -> diagram -> body (Slint interleaves caption text).
- **Drag bridge phase 1 landed** (protocol + safety, no OS calls):
  `DragBegin/Position/Feedback/Leave/Drop/Cancel` wire variants,
  `drag_bridge` Hello/Accepted capability (serde-defaulted false;
  currently advertised false everywhere until phase 2), and a pure
  `DragSession` state machine in `kvm-daemon/src/drag.rs`
  (begin/position/feedback/leave/drop/cancel, 2s inactivity timeout
  firing exactly once, transfer-mismatch tolerance, link-loss
  cancel) with 11 unit tests + wire round-trip/default tests.
  Daemon 126/126, protocol 59/59.
- **Drag bridge wired + Windows OLE primitives (round 7)**: the
  episode loops now own a `DragSession` each. Receiver: DragBegin/
  Position/Leave/Drop/Cancel arms feed the session, a 250ms tick
  arm enforces the 2s timeout (sends DragCancel back and calls
  `injector.release_all()`), link-loss cleanup logs, and feedback
  answers `accepted: false` until the OS target lands. Driver:
  response drain forwards DragFeedback/DragCancel, the keep-alive
  arm ticks the outgoing session (timeout -> DragCancel), link
  loss cleans up. Capability is now advertised (`drag_bridge:
  true` in Hello, echoed in Accepted) — inert today because no
  initiator exists yet and the receiver never accepts. Deployed
  to both machines (see hashes below) with the file-copy live
  regression passing. Windows target primitives landed in
  `kvm-platform/src/ole_drop.rs`: a staging `IDataObject` serving
  `CF_HDROP` (HGLOBAL DROPFILES blob, single-format enumerator)
  and a recording `IDropTarget` probe answering
  `DROPEFFECT_COPY` iff `CF_HDROP` is offered — 3 COM tests pass
  (blob layout, GetData round-trip, probe transitions).
- **Drag data plane + DoDragDrop loop (round 9)**: `DragFileStart/
  Chunk/End` + `DragFilesEnd` wire variants (clipboard-file shaped,
  transfer-id scoped); receiver-side `DragStaging` assembler
  (bare-basename sanitisation, sequential chunks, aggregate cap
  reusing the clipboard cap, byte-exact FilesEnd validation —
  fail-closed, partial files never offered). Position feedback now
  answers `accepted` once staging completes. On completion the
  Windows receiver spawns `spawn_do_drag_drop` (dedicated STA
  thread, `OleInitialize`, staging `IDataObject` + `IDropSource`
  feedback probe whose `QueryContinueDrag` polls a cancel flag and
  whose `GiveFeedback` records OLE's per-window effect); the
  receiver tick arm reaps the thread (drop/cancel cleanup) and
  cancel/timeout/link-loss call `request_cancel`. Harness finding:
  synthetic input cannot drive OLE's captured drag window to a
  `QueryContinueDrag` poll (relative/absolute SendInput moves,
  SetCursorPos wiggles and Escape all leave the loop blocked even
  with the cancel flag set — verified by instrumentation), so the
  loop test asserts the demonstrable contract (enters the modal
  drag and blocks with the button held). Production placement
  caveat: `DoDragDrop` must run on the interactive desktop, so
  phase 2c moves the loop into the user-session helper alongside
  injection; the service-side spawn is wired but not yet the final
  home. Still pending at round 9: driver-side drag initiation
  (held-button crossing detection), the helper placement, and the
  Linux XDND end — all three addressed next except XDND.
- **Bridge initiation + helper placement (round 11)**: receiver
  `DoDragDrop` now runs on the interactive desktop (phase 2c):
  `StartDragDrop/CancelDragDrop/TakeDragState/DragState` helper IPC
  targets the default-desktop input helper only; the native
  (non-service) receiver runs the loop in-process. The service-side
  spawn is gone; DragFeedback accepts only while a loop actually
  runs. Driver initiation (topology path, Windows source): a
  held-Left edge crossing queries `explorer_selection_at` (new
  `kvm-platform/src/drag_source.rs`: UIA selected ListItems in the
  Explorer window at the cursor + Shell COM `LocationURL` folder —
  live-probe verified readback, all failures fail closed to a plain
  drive) and sends DragBegin + DragFile* within the clipboard cap.
  Motion rides throttled DragPosition; Left-release sends DragDrop
  before the forwarded release; Escape/return-home/teardown cancel
  both sides. Known wart: the source Explorer's own local OLE drag
  still runs until the physical release (its loop sees the held
  button via async state) — visible at most as a brief local drag
  image; the bridge drag proceeds independently. Linux driver and
  XDND receiver remain pending (Linux receivers never claim
  acceptance). Physical cross-machine drag verification still
  requires hands on hardware (synthetic input cannot drive OLE's
  modal loop, round 9 finding).

- **LVGL overflow menu (round 8)**: Allowed-devices rows are now
  the Slint SET-06 anatomy (48px bordered cards: 22/700 index,
  17/600 name, 2px vertical separator, IP + 8px cursor dot, 32px
  3-dot overflow at the far right). The 220px popup menu carries
  the five actions (View details / Device keys and fingerprint /
  Copy address / Rename / Remove in red) with outside-click close
  and upward clamping at the window edge; details expand in-row
  (Address / Fingerprint / Trust), Remove asks in-row (red border,
  Cancel/Delete), Rename edits in the section editor below the
  list (320px field, Save disabled while empty, renames the row).
  Mock behaviours mirror production status texts. Verified:
  offscreen `--screen=allowed|details|confirm|rename` captures;
  SDL build compiles. (Synthetic mouse cannot reach the SDL
  window in this harness, so menu actions share the verified
  CLICKED dispatch without a live click test; the delete confirm
  focus-trap/Escape behaviour is deferred with the mock.)

- **LVGL discovery sheet (round 10)**: below the allowed list, the
  Slint sheet card (46px radar icon with sweeping comet arc while
  scanning, found-count status, rescan button that becomes a donut
  while scanning, close button, tappable result rows). Allowed
  header gained the ScanButton + "+" opener (18/700 title).
  Verified: finished + live-scanning captures (comet/donut
  mid-sweep; an lv_arc default-fill artifact was replaced with
  explicit track+comet polylines).
- **Windows drag-source introspection probe**: a medium-integrity
  PowerShell/UIA probe enumerated an Explorer window's list items,
  selected one via `SelectionItemPattern.Select()` and read
  `IsSelected` back — feasible. Driver initiation as built
  (round 11): at a held-Left edge crossing, query the Explorer
  window at the cursor's UIA selection + Shell `LocationURL` folder
  (the address bar exposes no readable Edit value on Win11 — probe
  4) to obtain the file list for DragBegin/DragFile*. Scope limits:
  Explorer-class sources only; elevated Explorer blocks
  medium-IL queries (initiation then no-ops gracefully). Linux
  XDND source sniffing remains the harder end (proxy-target design
  in the sketch).

## Drag-and-drop bridge design (phases 1-2d done incl. Linux driver initiation; physical drag proof pending)
True file drag-and-drop across the edge needs a bridge between the
two OS drag protocols; copy/paste (the implemented path) must not
regress. Sketch, to build in phases after physical-test sign-off:

- **Protocol** (episode stream, versioned alongside StateSync):
  `DragBegin{transfer_id, formats[], source_os}`,
  `DragEnter/Move{x,y,accepted}`, `DragLeave`, `DragDrop{format}` /
  `DragCancel`. A drag is an episode-scoped state machine owned by
  the driving side; the receiving side mirrors it and must time out
  (2s without a Move ends the drag, button state force-released).
- **Windows side**: while the pointer is captured outbound with the
  left button held, a drag impersonator watches for OLE drag entry
  (`DoDragDrop` shadowing is not introspectable directly, so the
  practical route is: raw-input/hook detection of button-held +
  movement, then offer `CF_HDROP` from the source app's data object
  via `IDataObject` on Explorer/windows we can query; on the target
  side, synthesize `DoDragDrop` with a staging `IDataObject` serving
  the transferred files, with `IDropTarget` feedback driving the
  DragEnter/Move messages). Known hard cases: elevated targets
  (UIPI blocks drops), locked desktop (no bridge; drag cancels).
- **Linux side**: X11 XDND: source side forwards `XdndEnter/Position`
  with `text/uri-list`; the bridge stages files (same relay
  staging dir as clipboard) and answers `XdndDrop` by fetching
  file contents over the episode stream (`DragDataRequest`/
  `DragDataChunk` with per-file size+hash, mirroring the clipboard
  file transfer limits). Target side becomes an XDND target window
  proxy following the remote pointer. Wayland is out of scope
  (matches the rest of the X11-only Linux input path).
- **Phasing**: (1) protocol + timeouts + cancel safety with a fake
  local harness; (2) Windows target-only (Linux drag -> Windows
  Explorer drop) then flip; (3) copy-link/move modifiers (Ctrl/Shift
  sampled at drop) only if time permits - default effect follows
  the source OS convention. File-size/count limits reuse the
  clipboard file limits; oversize drops refuse with a status note,
  never a partial copy.
- Open decisions: whether text/image drags ride the same bridge
  (recommend files-only v1); staging-dir retention/cleanup policy;
  behaviour when the pointer crosses back mid-drag (drag returns
  home and cancels remotely, local drag continues).
- **Linux XDND receiver end (round 12)**: `kvm-platform/src/xdnd.rs`
  impersonates an XDND source on the Linux receiver: hidden aware
  window (XdndAware/XdndTypeList/XdndActionList), selection
  ownership, pointer-poll ENTER/POSITION/DROP, uri-list serving.
  Message layouts were captured from a real GTK source with a
  sniff-target probe (POSITION packs `(x<<16)|y` in l[2] with the
  timestamp in l[3]; DROP is `[src, 0, timestamp, 0, 0]`; FINISHED
  success is flags bit0 with the chosen action in l[2]). Timestamps
  use a live-measured X-server-clock offset (PropertyNotify). Live
  proof on Mint: impersonation dropped a staged file into a real
  Thunar window (STATUS accept, selection served, FINISHED=1;
  ignored test `live_xdnd_drop_copies_file_into_thunar`). ENTER
  addresses the HIGHEST aware ancestor (toplevel): intermediate
  widget windows draw STATUS rejects. Linux *driver* initiation
  (round 12b): a live GTK drag owns `XdndSelection` and serves
  `text/uri-list` to any third-party requestor mid-drag (probe
  `live_xdnd_driver_sniff` against a held PyGObject drag;
  production `xdnd::drag_selection_uris()` verified live by
  `live_drag_selection_uris_during_drag`). `maybe_begin_bridge_drag`
  is now `any(windows, linux)`: held-button edge crossings on
  Linux read the payload the same way Explorer selection is read
  on Windows, so Mint→Windows, Windows→Mint and Mint→Mint drags
  all ride the bridge (physical proof on real hardware pending).
- **Per-peer pointer/scroll speed sliders (round 12)**: one virtual
  adapter per connection, listed per computer under Settings ›
  Mouse & trackpad (Slint + LVGL mock). Sliders 1..=10 (5 = native
  1.0x, factor = step/5). Stored per-peer in the peer book
  (`pointer_speed`/`scroll_speed`/`speeds_revision`); either machine
  may change them — last-writer-wins by revision (episode-open
  Hello/Accepted arbitration + live `PointerSettings` frames both
  directions). The controlled side applies them at the top of
  `process_remote_input` with fixed-point remainders, so tracked
  and visible cursors stay identical. New control request
  `SetPeerSpeeds`.
- **Devices dash separator (round 12)**: name–IP separator in
  Devices lists (and the identical Connect/settings rosters) is now
  a centred dash instead of the vertical rule (user direction
  superseding the earlier bar choice; LVGL uses hyphen-minus — its
  font set lacks U+2013). Screenshot-verified both UIs.

## Deploys this round
- Final (round 12b): Windows daemon `5D4E5E15…`, UI `0ABCB12C…`
  (setup-verified installed hashes). Mint daemon `009c3458…`, UI
  `1ec0e366…` (deploy-script verified). Carries everything below
  including the XDND receiver end, Linux driver initiation,
  per-peer speed sliders and the Devices dash; Mint→Windows file
  copy re-verified end-to-end on these binaries (file13,
  byte-exact); the XDND drop is live-probe verified against real
  Thunar (ignored test
  `live_xdnd_drop_copies_file_into_thunar`) and the Linux driver
  read is live-probe verified against a held GTK drag (ignored
  tests `live_xdnd_driver_sniff`,
  `live_drag_selection_uris_during_drag`). (Round 12 finals were
  Windows `0985312F…`, Mint `421e107d…`; round 11 Windows
  `286AAF35…`, Mint `ad472f4d…`.)
- Assets refreshed under tag `v0.9.99`: zip `f2c80d90…`, setup
  `df9c1d1c…`, tarball `fc92e609…`, deb `8505e29d…`, APK unchanged
  `54cc6e3c…`; `SHA256SUMS.txt` regenerated and uploaded.
- Pre-existing test fix: `live_topology_config_hot_applies_mode_and_placement`
  expected Single to round-trip through config load; Double-only
  forcing (earlier round) broke it — updated to Double-only reality.
  Daemon tests 115/115, platform tests 58/58, LVGL ctest 5/5.

## Round 13 (2026-12-17) — production polish, canonical window icon, LVGL rendering

### Production Slint UI
- **Canonical window icon (Windows + Linux/X11)**: `AppWindow` now sets
  `icon: @image-url("../../packaging/linux/thekvm.png")` (the canonical
  256px purple-arrow/teal-bar artwork, same bytes as `tray-256.png`).
  The `.ico` embedded by `kvm-ui/build.rs` was correct, but Slint's
  winit backend applies its own default gradient icon from the
  `Window.icon` property, which overrode it at runtime. Verified with a
  live PrintWindow capture of the production window: title bar now
  shows the purple arrow on `#0B0F14` (`dist/_titlebar-zoom.png`).
- **Devices/Connect dash junctions**: connected-peer rows in Devices and
  the linked-peer row use a centred en dash between name and IP; the
  Android connected-row labels in `kvm-ui/src/main.rs` and the
  `scan_lan_devices_full` discovery labels (`name | role – address`)
  match. Existing parsers only consume the segment before `" | "`, so
  discovery parsing is unchanged; no test asserted the old separators.

### Daemon
- **Watchdog gating**: `TASK_SUPPRESSION_ACTIVE` is set only while a
  task actually holds local-input suppression (set/stamped on arm,
  cleared on release and in `CaptureGuard::Drop`). The 30s watchdog now
  skips entirely when suppression is off, so a healthy idle desktop is
  never force-released / latched. All direct
  `ServiceCaptureProxy::set_exclusive` calls in the Windows service
  controller go through `set_controller_exclusive`, which stamps the
  heartbeat before and after arming.
- **Truthful stall detector**: the receiver loop logs
  "receiver input loop stalled" only for gaps ≥ 700 ms. The old 100 ms
  threshold was below the loop's own 250 ms drag-bridge timer, so every
  idle timer wake warned four times a second, for the whole session,
  on both machines. Verified post-deploy with an active two-way link:
  zero stall lines while idle, while the pre-deploy log held 34,958.

### LVGL (design C) rendering parity
- **Real system fonts**: TinyTTF fonts are loaded with stdio
  (`read_font_blob` + `lv_tiny_ttf_create_data`, cached). The previous
  `lv_tiny_ttf_create_file` path goes through LVGL's `lv_fs` layer,
  which has no registered driver (`LV_USE_FS_STDIO=0`), so every font
  silently fell back to Montserrat on both OSes. Candidates: Windows
  Segoe UI regular/semibold/bold/black + Consolas + Segoe UI Symbol;
  Linux Noto Sans first, then Ubuntu/Liberation/DejaVu; DejaVu Sans
  Mono. Screenshot-verified crisp text at the requested Slint px/weights.
- **Widget fixes**: dropdown indicator uses the built-in Montserrat 16
  symbol face (system TTFs carry no LVGL private-use glyph); textarea
  scrollbar disabled; Devices multi-node card and wrap note given
  explicit heights so two-line wraps never clip; role dropdown widened
  to 400x216 with vertically centred rows; peer/self rows use flex
  cross-axis centring; en-dash (`\xE2\x80\x93`) labels in Devices,
  Settings and Connect, em dash in the speed-slider note.
- Screenshot suite passes 6/6 on `build-fresh` (Release) and the SDL
  build; the full 17-screen sheet was re-captured and reviewed.

### Tests
- `cargo test -p kvm-daemon -p kvm-platform -p kvm-protocol -p kvm-ui`:
  daemon 133 passed, platform 63 passed (+3 ignored live), protocol 60,
  UI 17. LVGL `ctest`: 6/6.

### Deploys this round
- Windows: daemon `0f508f3713ba653a11c3e2f5ab2c5535bc8801c31108da0bec7a44fe3f4e153e`,
  UI `e5535350c879a06a29ba98d545c4e77a91b84aca1e6dccc3f058a84668999710`;
  installed via the silent Inno setup, SHA-256-verified, service
  Running/Automatic.
- Mint: daemon `24bcb76018aaefccb692fdda11e86af86379fd578ce9aba03c010b612d48f420`,
  UI `ade25fa825599002c368000f5ac60a51876fb13215c87fafb5e0aaab857579db`;
  install-script verified; service active, UI relaunched on `:0`.
- Peer speed books normalised to 5/5 (native 1.0x) through live
  `SetPeerSpeeds`; stale-revision write rejected (LWW verified).
- Release assets refreshed under tag `v0.9.99`: Windows zip
  `5c6b1312…`, setup `156339da…`, Linux tarball `f43812ee…`, deb
  `104df58c…`, Android APK unchanged `54cc6e3c…`; `SHA256SUMS.txt`
  `a3762910…` regenerated, uploaded and cross-checked against the
  local files; release notes updated with this round.
- Observed, not user-visible: Mint's legacy *user* peer book still
  contains an old duplicate `LAPTOP-A1JUOKI0` identity with a null
  address (`de90d091…`). The authoritative service book
  (`/var/lib/thekvm/peers.json`) has exactly one Windows entry and the
  installed UI uses the service socket, so rosters are unaffected.

### Pending physical verification (user hardware)
- Windows→Mint held-button file drag on the desktop, Mint→Windows file
  drag bytes, Mint greeter control after restart in both directions,
  locked-screen crossing with the UI closed, sleep/resume, trackpad
  double-click 20/20, disabled-service Start-service recovery, peer
  vanishes within 20s of shutdown, same-IP different-device refusal.

## Round 13b (2026-12-17) — window icon and Linux tray icon actually canonical

Round 13's `Window.icon: @image-url(...)` / `image-default-formats`
change did **not** actually deliver the icon; the live checks below
found the real causes and replaced it.

### Root causes (all verified on the live machines)
- **Linux tray icon showed the old keyboard-and-mouse logo.**
  `kvm-ui/src/tray.rs` embeds `packaging/windows/assets/tray-256.png`.
  The Mint build tree still carried the pre-restore copy
  (`6371edb6…` instead of canonical `b369fbfe…`); only
  `packaging/linux/thekvm.png` had been refreshed. The published tray
  PNG `/run/user/1000/tao/tray-icon-1.png` had purple 0 / teal 0 and
  rendered as the old mark (`dist/_mint-tray-icon-view.png`). The Mint
  tree is now synced from the repo (tar of Cargo.toml, Cargo.lock,
  LICENSE, kvm-*, packaging) before builds.
- **tray-icon's Linux backend publishes a fixed temp path.**
  `$XDG_RUNTIME_DIR/tao/tray-icon-1.png` is handed to the panel as the
  icon name on every launch, so panels that cache by name (Xfce
  status-notifier) keep first-seen artwork. `build_tray_handles` now
  passes a per-process temp dir
  (`$XDG_RUNTIME_DIR/thekvm-tray-<pid>`); the icon name changes every
  launch.
- **Slint `Window.icon` cannot feed the window icon in 1.17.1.**
  `winitwindowadapter::update_window_properties` only calls
  `set_window_icon` when `ImageCacheKey::new(window_item.icon())`
  changes; programmatic images (`Image::from_rgba8`) and lazily
  embedded `@image-url` data both yield `None`, so the update is
  skipped, and winit's window creation / later property updates clear
  the icons (Windows showed the generic placeholder; X11 got an empty
  `_NET_WM_ICON`). Enabling `image-default-formats` did not help (the
  image still reached `icon_to_winit` as non-decodable data).
- **One-shot native set was wiped later.** A Python Xlib probe proved
  the lookup and write work (`_NET_CLIENT_LIST` → window 0x2400003
  "TheKVM", pid match; `change_property(_NET_WM_ICON, CARDINAL, 32,
  16386 values)` persisted). The first native Rust build set the icon
  once and logged it, but a later Slint/winit window-property update
  cleared the property again.

### Fix
- `apply_window_icon()` (in `kvm-ui/src/main.rs`) spawns a
  process-lifetime watcher thread from `AppWindow::new()`:
  - X11 (`linux_window_icon`): connects via `x11rb::connect`, finds the
    window through `_NET_CLIENT_LIST` (`query_tree` fallback) with
    `_NET_WM_NAME` starting "TheKVM" and `_NET_WM_PID == pid`, checks
    `_NET_WM_ICON` size via `bytes_after`, and sets it with
    `change_property32(REPLACE, …, CARDINAL)` + cookie `check()` from a
    128×128 box-downscaled RGBA copy (`x11rb::wrapper::ConnectionExt`,
    `PropMode::REPLACE`), every 1.5 s; logs
    `window icon: _NET_WM_ICON set/present on X11 window 0x…` once.
  - Windows (`windows_window_icon`): `EnumWindows` finds the visible
    titled top-level window of this process, builds 32 px (ICON_SMALL)
    and 128 px (ICON_BIG) HICONs with `CreateIcon` (BGRA + zero AND
    mask), sends `WM_SETICON`, and re-checks with `WM_GETICON` every
    1.5 s; logs `window icon: WM_SETICON applied (small 32px + big 128px)`.
- `app.slint` no longer touches `Window.icon`; `tray::logo_rgba()`
  (extracted from `build_icon`) decodes the canonical embedded PNG once
  for both the tray and the window icon. `image-default-formats` removed
  again (no `image` crate in the UI binary).
- **Service auto-start**: `ensure_user_daemon` on Windows now fires a
  prompt-free `sc.exe config TheKVM start= auto` + `sc.exe start TheKVM`
  when the packaged service is installed but not answering; the offline
  banner's Start service button keeps the UAC enable→start→wait→verify
  →restart recovery.
- **LVGL parity touch-up**: mock peers/self show `ip:42110`, Connect
  dropdown uses `name | both ways – ip:port`; LVGL rebuilt, ctest 6/6.
- Mint builds use thin LTO + 4 codegen units + 1 job: fat LTO was
  OOM-killed (3.2 GB RSS against 7.6 GB RAM with the desktop active).

### Live verification (this round)
- Mint X11 window icon: `ui.log` → `window icon: _NET_WM_ICON set on
  X11 window 0x2400003`; Xlib readback → `_NET_WM_ICON 128x128 pixels
  16384 purple 740 bg 14357`.
- Mint tray icon: `/run/user/1000/thekvm-tray-920221/tray-icon-1.png`
  → 256×256, purple 4369, teal 672, bg 59863 (canonical logo), SNI item
  `:1.21321/org/ayatana/NotificationItem/tray_icon_tray_app`.
- Windows: `%APPDATA%\TheKVM\ui.log` → `window icon: WM_SETICON
  applied (small 32px + big 128px)`; title-bar capture
  `dist/_titlebar-zoom5.png` shows the purple arrow on `#0B0F14`.
- Windows exe icon resource canonical (bg `(11,15,20)` 884 px, purple
  `(168,85,247)` 50 px, teal `(45,212,191)` 10 px in the 32 px icon).

### Deploys (13b)
- Windows: daemon `0f508f37…`, UI
  `4e25a23693dfa923b115de5fc2776c787c07e29d7ef8d9d441c03d59be450e9d`,
  setup `e3694068…`; silent install verified.
- Mint: daemon `24bcb760…`, UI
  `58463d655fefc61f92d0ece24b2b138a2209daa9e68c0a1bf759d9e87bc1167f`;
  deploy script verified, service active.
- Assets: zip `fd2c8d01…` (16,056,456 B), setup `e3694068…` (11,303,706 B),
  tar `56bb3f85…` (20,713,225 B), deb `b13b802a…` (15,730,452 B), APK
  unchanged `54cc6e3c…`; `SHA256SUMS.txt` regenerated.
- `cargo test -p kvm-ui`: 17 passed; LVGL ctest 6/6.
