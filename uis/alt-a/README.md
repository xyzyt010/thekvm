# TheKVM — Variant A ("light minimal")

A NEW desktop UI variant for TheKVM, built from scratch as a standalone
Rust + Slint crate in `uis/alt-a/`. It implements the **same screens and
features** as the existing `kvm-ui` (`kvm-ui/ui/app.slint`) in a different
professional visual identity. It is a **screens-only prototype**: the
backend is a small, clearly-delimited mock state machine in
`src/main.rs`, structured so real daemon wiring can replace it locally
later. Nothing outside this directory was modified.

## Design identity — Variant A

* **Light, minimal chrome.** White surface (`#ffffff`) cards on an
  off-white canvas (`#fafafa`), dark text (`#111827` / `#374151`), hairline
  borders (`#e5e7eb`), generous whitespace (22px card padding, 20px page
  rhythm, content column capped at 980px).
* **One green accent family** (`#22c55e` → `#16a34a` → `#15803d`, tints
  `#f0fdf4` / `#bbf7d0`). The navy/blue of the canonical logo appears only
  inside the logo mark itself, never as UI chrome. Semantic red/amber are
  reserved for danger/warning text and borders.
* **Top app bar** with the canonical logo mark, product name, tabs
  (Connect · Devices · Settings · Guide) with a green underline for the
  active tab, a session pill, and a "First-run tour" button. No bottom or
  side navigation.
* **One component discipline.** Every screen reuses the same building
  blocks from `ui/app.slint`: `ActionButton` (36px, one style; primary /
  secondary / danger), `Dropdown` (36px trigger + hairline popup, used for
  both the device picker and the Both ways / Server / Client role picker),
  `ToggleSwitch`, `SegmentedControl`, `TextField`, `CheckRow`,
  `MonitorCard`, `PageScroll`, `NumberChip`, `StatusDot`. Labels are 15px
  throughout; controls are 36px tall.

## Screen inventory (mapped to `kvm-ui` screens)

| Variant A view | kvm-ui equivalent | Contents |
| --- | --- | --- |
| **Connect** (tab) | Connect page | Nearby-devices card: device dropdown, role dropdown (Both ways / Server / Client) with the plain-language role sentence, Scan button + spinner + status line, Connect/Disconnect, all three Nearby layouts (Stacked / Command bar / Grid, chosen in Settings › General). Manual IP + optional pairing-code row (gated by the Manual control toggle, as in kvm-ui) with this computer's pairing-code readout. "Computers" card: This computer = 1, Connected Computers list numbered 2, 3, … with cursor dots, Android controllers section, session line. |
| **Devices** (tab) | Settings › Devices (arrangement) | Spatial arrangement canvas: computer cards placed on a desk grid with lit green crossing-edge bars, click-to-select. Controls card: Crossing edges Single/Mirror segmented, Multi-node grid toggle, mesh mode (Both ways / One server / Clients), horizontal/vertical/wrap toggles, and the **5 × 3 grid editor** overlay (pick a screen, click a cell to move it). |
| **Settings › General** | Settings › General | Computer name + Save, address readout; Control & input toggles (lock/login screens, Ctrl+Shift+number switching, reverse scroll); Clipboard sync + limit (MB); Automation toggles (auto-discovery, manual control, start-at-login, reconnect-at-startup); light-theme row (Variant A is light-only, by design) + Nearby-devices layout picker; Logs disclosure with level filter + tail canvas; Guide entry row; version footer. |
| **Settings › Devices** | Settings › Devices (allowed connections) | Allowed-connections list: numbered rows with cursor dots, connected pill, `•••` overflow actions (Details / Rename / Copy address / Remove), expanded details (address, fingerprint, kind, trust), inline rename editor, inline remove confirmation, empty state. Scan + `+` open the discovery sheet (mini radar + tappable found devices). |
| **Settings › Advanced** | Settings › General › Advanced | This computer's fingerprint, trusted-computers text, revoke-by-fingerprint, startup-address save, layout-file import, open-log-folder, version. |
| **Guide** (tab) | Graphical guide (6 pages) | 1 Welcome + radar, 2 Connect in 30 seconds, 3 Both ways / Server / Client, 4 Single vs Mirror edge (MonitorCard diagrams), 5 Spatial mode (2 × 2 diagram + axis toggles), 6 Clipboard / lock screens / tips. Back / Skip tour / Next footer with page indicator. |
| **First-run onboarding** (top-bar button) | First-run guide page 1 | Canonical logo hero card, animated radar (expanding rings via `Timer`, pulsing blips, center computer tile), the 3 install/connect steps, "Take the full tour" / "Get started". |
| **Pairing & link dialogs** (overlays) | Pairing ceremonies + approval popups | Outgoing pairing ("Does X show this code?" with six digit boxes), incoming pairing (Allow/Deny + auto-connect checkbox), incoming link request (Allow/Deny + checkbox). Clicking the dim scrim cancels. |

## Running

From the repository root (Windows host used for verification):

```powershell
# PowerShell (the DEBUG=0 tip keeps the dev profile light on Windows)
$env:CARGO_PROFILE_DEV_DEBUG = "0"
cargo run --manifest-path uis/alt-a/Cargo.toml
```

or, inside this directory:

```sh
cargo run
cargo build   # -> target/debug/thekvm-alt-a(.exe)
```

The crate is **standalone**: its own `Cargo.toml` carries an empty
`[workspace]` table, so it is deliberately not a member of the root
workspace. It path-depends on `../../kvm-core` and `../../kvm-protocol`.
Slint features match `kvm-ui/Cargo.toml` minus system-tray (`std`,
`backend-winit`, `renderer-software`, `accessibility`, `compat-1-2`);
the committed `Cargo.lock` pins Slint 1.17.1, the same version the root
lockfile resolves for kvm-ui today.

### Preview arguments (prototype affordances)

The binary accepts one optional landing-view argument, handy for
screenshots and reviews. Unknown arguments are ignored:

`onboarding` · `guide` · `devices` · `settings` · `settings-devices` ·
`settings-advanced` · `grid` (Devices + grid editor) · `pairing` /
`incoming` / `link` (open that approval dialog on Connect) · `manual`
(force the manual-connect row visible) · `connected` (start in the
mock-connected state).

On the Connect page, a small "Preview dialogs:" row does the same for
pairing / incoming-pairing / link dialogs at runtime.

## What is real, what is mock

**Real (already wired):**

* Startup seeding from the shared `kvm_core::Config` — the same
  `config.json` kvm-ui reads (`Config::default_path()` / `THEKVM_DATA_DIR`,
  falling back to `Config::default()`): computer name, role
  (`Mode` → Both ways/Server/Client), edge mode, clipboard limit/toggles,
  reverse scroll, auto-discovery, manual control, auto-connect, startup
  address, listen port.
* Local address from the OS routing table (`UdpSocket` connect trick) +
  the config listen port.
* Pairing codes use the real derivations from `kvm_protocol::pairing`:
  `verification_code(local_fp, peer_fp)` for the dialog digits and
  `station_pairing_code(local_fp, now)` for this computer's rotating
  pairing code on the Connect page.
* Nearby-device role labels via `kvm_protocol::discovery::role_label`;
  `kvm_protocol::DEFAULT_PORT` is the port fallback.
* Windows exe identity: per-monitor DPI manifest + canonical
  `packaging/windows/assets/setup.ico` via `winres`, mirroring
  `kvm-ui/build.rs`.

**Mock (structured for later wiring):**

* Devices, trusted peers, grid placement and fingerprints are canned
  values in `src/main.rs` (`State`, `DeviceRec`). Callbacks are named
  after the real backend actions (`connect-selected`,
  `connect-by-address`, `confirm-dialog`, `remove-trusted`,
  `save-rename`, `revoke-by-fingerprint`, `move-grid-peer`,
  `select-grid-peer`, `pick-grid-peer`, `discover-lan`, `scan-finished`,
  `refresh-logs`, …) and rebuild the Slint models exactly the way a
  daemon sync would. Swapping the mock for control-pipe IPC is a
  localized change in that file; the `.slint` screens need no reshaping.
* Interactive mock flows that already work end-to-end inside the UI:
  Scan → status line; Connect → pairing dialog → connected state
  (numbered row appears, pill turns green, Disconnect resets);
  rename/remove/revoke of allowed connections; grid-editor moves with
  edge recomputation; log-level filtering over a mock log tail.
* Settings toggles are UI-local state (seeded from config, announced via
  the toast); they are **not persisted** yet.

**Known stubs:**

* No daemon/control IPC, no real LAN discovery, no pairing handshake, no
  tray icon, no drag-and-drop arrangement (grid editor uses
  pick-a-screen-then-click-a-cell instead).
* "Copy address", "Open log folder", layout import and the
  startup-address save show a "(stub)" toast; the typed pairing code on
  the manual row is accepted but not verified against the peer.
* Mock logs are canned lines; the Android-controller row and the
  connecting/crossing pulse states are static mock values.
* Fingerprints in the mock state are constants shaped like real cert
  pins (64 hex chars), not loaded identities.

## Assets

* `assets/logo-mark.png` — the keyboard/mouse mark cropped from the
  canonical `packaging/windows/assets/logo.png` (841×314), used at
  aspect-matched sizes in the top bar (64×24) and the onboarding hero
  card (320×119). Re-crop with:

  ```sh
  python -c "from PIL import Image; im=Image.open('../../packaging/windows/assets/logo.png').convert('RGB'); w,h=im.size; im.crop((int(w*0.165),int(h*0.295),int(w*0.835),int(h*0.545))).save('assets/logo-mark.png')"
  ```

* `assets/logo.png` — verbatim copy of the canonical lockup, kept as the
  source asset for the crop above.
* The exe icon is referenced in place from
  `../../packaging/windows/assets/setup.ico` by `build.rs`.

## Layout

```
uis/alt-a/
  Cargo.toml        standalone crate (own [workspace], not a root member)
  Cargo.lock        pins slint 1.17.1 (matches the root lock today)
  build.rs          slint-build + Windows winres (icon/DPI manifest)
  ui/app.slint      all screens + components (Theme, widgets, pages, dialogs)
  src/main.rs       mock backend: config seeding, State, callbacks
  assets/           logo.png (canonical copy), logo-mark.png (crop used in UI)
```

## Verification (this host, 2026-12-14)

* `cargo check` — passes (only pre-existing `kvm-protocol` rustls
  deprecation warnings from the shared crate).
* `cargo build` — passes; produces `target/debug/thekvm-alt-a.exe`.
* Smoke-launched every view (Connect, manual, connected, Devices,
  Settings ×3, onboarding, guide, all three dialogs, grid editor) via
  the preview arguments; each process stayed alive and rendered its
  screen correctly in captured screenshots.
