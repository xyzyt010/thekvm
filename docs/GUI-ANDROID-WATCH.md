# GUI polish, logs viewer, first-run guide, Android fixes & Watch

Desktop (Windows + Linux Mint, same Slint UI), Android controller, and the
simplex integration. No KVM protocol or routing behaviour changed; every
pre-existing mode (Single/Double edge, Both ways/Server/Client, multi-node,
clipboard, lock-screen, Android trackpad) is preserved.

## Desktop UI

- **Settings gear pulse.** Pressing Settings rotates the gear +20deg
  clockwise, then it springs back counter-clockwise to rest. The software
  renderer ignores Path rotation, so `GearGlyph` recomputes its eight teeth
  endpoints from the animated angle every frame (same technique as the
  spinner/chevron). Reduced-motion keeps it still.
- **Hierarchy.** TheKVM title 21px→27px, Nearby devices 15px→20px/800,
  Connected Computers 17px→21px/800, Android controllers heading largened,
  Settings title 26px.
- **Role help (Both ways / Server / Client).** The dropdown popup is now
  340px wide with a full plain-language sentence per role; the closed pill
  carries a hover tooltip describing the current role; and the Nearby card
  permanently shows one sentence under the dropdown stating what the
  current role allows. New users never have to guess.
- **Touch.** Page scrollers are finger-draggable (`Flickable interactive`),
  including a nested Logs canvas; monitor-card drags still claim their own
  press first. All controls keep ≥36px targets (48dp on Android).
- **Logs viewer (Settings > General > Logs, above Advanced).** Deskflow-style:
  level chips (All/Info/Warning/Error), Refresh, Open log folder, source
  caption, and a 240px scrollable canvas (auto-scrolls to the tail on
  refresh). Rust side tails the daemon journal (Windows service log /
  Linux `journalctl -u thekvmd`), `ui.log`, and the newest `link-*.log`,
  last 150–300 lines each, level-filtered (`read_log_tail`).
- **Graphical guide.** Six pages (Welcome, Connect in 30 seconds, Roles,
  Single vs Double edge, Several computers, Good to know) drawn with the
  real MonitorCard graphics. Opens automatically on first run
  (`guide-seen.txt` marker in the UI data dir), and reopens from
  Settings > General > Guide (last section). Skip/Back/Next/Start;
  `guide-done` persists the marker and returns to the opening view.

## Android controller (Java/XML/Material 3 + Rust JNI core — unchanged split)

- **Proper mapping.** `TrackpadView` now forwards DP (px ÷ density), so a
  centimetre of finger is ~63dp on every device; the Rust engine applies
  `POINTER_DP_SCALE` + the user's gain + a velocity boost
  (`accel_boost`: calm ≤300dp/s, up to 2.3× on fast flicks). Scroll uses
  the same dp basis (`SCROLL_DP_SCALE`).
- **Crossing over.** A two-finger sideways swipe (centre travel ≥130dp,
  mostly horizontal) crosses control to the next/previous connected
  computer, once per gesture (`swipe_cross_direction`, session order kept
  in `session_order`). Prev/Next buttons on the trackpad screen do the
  same; the header shows the live computer count. Vertical two-finger
  travel still scrolls; pinch still zooms (webpages never zoom on scroll).
- **Text at the lowest level.** `nativeSendText` now returns success;
  Java keeps the typed text (with a toast) when no computer is live
  instead of clearing it. Desktop injectors hardened: Windows sends one
  UTF-16 unit per SendInput pair with partial-failure recovery (no
  duplicated prefixes, no stranded keys); Linux X11 typing syncs
  (round-trip) after each scratch-keycode remap, flushes press+release
  before the next remap, and serialises concurrent texts behind a lock.
  (Also fixed a latent break: `kvm-android-jni` no longer compiled since
  `overshoot_entry` joined `Hello`.)
- **Sizing.** One button anatomy (`Widget.TheKVM.Button[Outlined]`:
  48dp min height, 15sp bold, 14dp corners) applied across the trackpad,
  watch, device rows and settings; disconnect/connect actions get 48dp
  targets. Layouts are constraint/dp-based and re-span on size changes.

## Watch tab (simplex)

New 4th bottom-nav tab (`WatchFragment` + `SimplexClient` +
`WatchAdapter` + `PlayerActivity`). The site
(`simplex.yellod.dpdns.org`, verified live) is used exactly as-is — its
own React pages render in the in-app WebView player; nothing on the
server or its UI was changed.

- Search: `GET /api/media/search?q=…` → poster grid (TMDB posters,
  memory-cached), span adapts to width (phones → tablets/foldables).
- Tap a poster → its simplex page (`/watch/{id}?type=movie`, TV with
  `&s=1&e=1`). **Play best match** plays result #1 directly.
- **Live TV** → `/live`.
- **YouTube first result** → first `videoId` from YouTube's search page,
  played via `/api/youtube/embed?videoId=…&autoplay=1&mute=1`; fallback
  is YouTube's own results page in the player. Player has
  Close / Open-in-browser.

## Verification

- `cargo test`: kvm-platform 54, kvm-android-jni 2 (new boost/crossing
  unit tests), kvm-ui 16 (new log-rank test) — passing.
- Guide page captured live (PrintWindow) — renders correctly.
- Android signed release APK built (6.61MB); Watch classes, simplex
  endpoint and `nativeSwitchNext` verified inside the APK.
- Deployed: Windows daemon `ef966212…`, UI `76990bbb…`; Mint daemon
  `aad66c8f…`, UI `d7a63ac2…`. Release `v0.9.99` assets refreshed:
  Windows zip `7a8309cb…`, Linux tarball `171a19e3…`, deb `b5769ac8…`,
  Android APK `b8752eea…`.
- Physical checks still yours: gear pulse feel, touch-drag scrolling
  (esp. monitor-card drags in Devices), first-run guide appearance,
  Android mapping feel + crossing swipe, Watch playback on the phone.
