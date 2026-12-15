# Devices rename + numbering + dots (2026-12-15)

User GUI round applied to production (`kvm-ui` + `kvm-daemon`) and,
for consistency, Alt-A / Alt-B / LVGL variants:

1. **"Connected Computers" → "Devices"** heading (tight 1px-gap
   underline kept), moved above the This-computer row so the section
   reads: Devices → 0. This computer → 1., 2., … connected devices.
2. **"Allowed connections" → "Allowed devices"** everywhere
   user-facing (Settings section titles in production + alts).
3. **Numbering: This computer = 0**, connected devices = 1, 2, 3 …
   - Production list: This row "0.", peers `(i+1)` (was a duplicate-1
     bug: This=1 and first peer=1).
   - `ConnectedPeer.number` in Rust: `index+1` (was `index+2`).
   - **Ctrl+Shift+0..9** in the daemon: digit 0 (row 0x27 / numpad
     0x62) = This computer (home), 1..9 = Nth placed trusted peer in
     Devices order. Consumer renumbered `seen` 1-based→0-based;
     unit test updated + digit-0 assertions added.
   - Guide/status texts renumbered ("Ctrl+Shift+0 returns…").
4. **No green dots**: status dots are now filled-white (dark theme) /
   dark-grey filled (light theme) when active, hollow grey ring when
   idle — production `Theme.dot-active` redefined + border treatment
   at every dot site (list rows, settings rows, mesh nodes, monitor
   cards); Alt-A `StatusDot`, Alt-B `Dot`, LVGL `ui_widgets_dot_state`
   likewise. Radar centre dot de-greened too.
5. **Android controllers** listed separately inside Devices:
   unnumbered dash rows — `- name | ip | Android controller` — no
   dot, no number chip (production Rust now passes `name | address`;
   Alt-A mock wires its Pixel peer; Alt-B/LVGL mock rows converted).

## LVGL depth pass (same round, user request)

- **Driver**: DPI-aware pixel-resolution rendering
  (`permonitorv2` hint + `SDL_WINDOW_ALLOW_HIGHDPI`): LVGL now
  renders at true window pixels (crisp text at 125%/150% instead of
  bitmap-stretched 960×640); input coordinates scaled logical→pixels.
- **Resize**: resizable window; size changes realloc the framebuffer
  (`driver_offscreen_resize`) + texture + LVGL resolution.
- **Wheel scrolling**: `SDL_MOUSEWHEEL` → `enc_diff` gesture scroll
  (same mapping as LVGL's own SDL driver). Left-button filtering.
- **Touch**: SDL finger events mapped onto the pointer state.
- **Scan**: animated scanning state (button disables to "Scanning",
  status cycles "Scanning your network…" ×3 beats, then found text).
- **Radar**: sweep arm rotates continuously (lv_timer), blips flash
  as the sweep passes their bearing.
- **Depth**: soft card shadows, button press-settle, label line
  spacing, monitor screens gained faint content lines; scan/role
  notes bumped 14→16px fonts.
- Built both headless (`ctest` 5/5) and SDL-windowed variants.
- Numbering audit follow-up: LVGL Settings/Devices allowed-device
  rows renumbered `i+2` → `i+1` (were showing 2., 3., 4.); Alt-B grid
  tiles `NO. 1`/`NO. 2` → `NO. 0`/`NO. 1` and its Settings
  This-computer row `NO. 1`/`1.` → `NO. 0`/`0.` (peer rows stay
  1., 2.). Production Settings rows already used `(i+1)` — verified
  correct, no production rebuild needed for the audit.
