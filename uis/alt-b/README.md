# TheKVM — UI Variant B ("command deck")

A standalone Rust + Slint 1.8 desktop UI prototype for TheKVM, built
from scratch in `uis/alt-b/`. It is **not** a member of the repo-root
workspace (its own empty `[workspace]` table anchors it), path-depends
only on `../../kvm-core` and `../../kvm-protocol`, and modifies no
existing crate. Screen state is mock Slint property state — every
screen and dialog is reviewable without a daemon; backend wiring is
the next step (see *Stubs*).

## Design

- **Canvas:** near-black `#101216`, hairline borders (`#242a35`)
  instead of filled panels. Surfaces differ from the canvas by one
  small step (`#14171d` / `#1a1f28`), never by big blocks of color.
- **One accent:** electric blue `#4a6cff` (primary actions, selection,
  lit crossing edges, focus). Green (`#34d17b`) is reserved strictly
  for live states: the dot on the computer holding the pointer, a
  verified session, a running service, a live discovery blip.
- **Navigation:** a 208px left sidebar (drawn icons + labels):
  Connect, Devices, Settings, Guide. The selected item gets a 2px
  blue bar and a blue-tinted wash. The sidebar foot carries live
  service/session status in monospace.
- **Connect page:** dense but calm two-column layout — Nearby devices
  + manual/demo controls on the left, This computer / Connected
  Computers / Android controllers on the right. Flow steps
  (`1 SCAN → 2 PICK → 3 CONNECT → 4 COMPARE CODE`) highlight as the
  mock flow advances.
- **Type:** 15px labels everywhere; monospace (`Consolas, …`) for
  addresses, ports, fingerprints and codes.
- **Controls:** uniform 36px height (buttons, dropdowns, inputs,
  toggles, nav items), 6px radius, keyboard-focusable.
- **Logo:** a drawn linked-squares mark (navy `#93a5c4` keyboard
  square + blue `#4a6cff` mouse square, X link) for dark chrome, and
  the canonical `packaging/windows/assets/logo.png` embedded on a
  white plate on Guide page 1.

## Screens (mirroring `kvm-ui/ui/app.slint`)

| View | Contents |
|---|---|
| **Connect** (default after tour) | Nearby devices card: device dropdown, role dropdown (Both ways / Server / Client) with the plain-language sentence under it, Scan button + status line, Connect/Disconnect, flow-step strip. Manual IP + pairing-code row gated behind Manual control (with an off-state pointer to Settings). This computer (No. 1, mono address `:42110`, fingerprint), Connected Computers numbered list (live/IDLE states, green dot only on the driven computer), Android controllers section, session line. Pairing-demo panel (mock triggers). |
| **Devices** | Screen arrangement: two monitor tiles with lit edge bars, move-peer-left/right, crossing-edges picker (**Single** / **Mirror** double-edge cards), driving-direction demo. Multi-node spatial grid controller: mesh mode (Both ways / One server / Clients), inline **5 × 3 grid editor** (select a computer → click a cell; Unplace; Apply to all computers), axis toggles (horizontal / vertical / wrap) with the wrap explanation. Known-computers summary linking to Settings. |
| **Settings › Devices** | This computer row; Allowed connections rows (index, name, divider, mono address, live dot, More/Less expanding to fingerprint/trust + Device keys / Copy address / Rename / Remove, inline delete confirmation, rename editor); Scan + `+` opening the discovery sheet (mini radar, found count, Rescan/Close, tappable device rows that jump to Connect + code dialog). |
| **Settings › General** | Computer name + Save; toggles: login/lock/startup screens, Ctrl+Shift+number switching, clipboard sync, reverse scroll, find nearby computers, manual control (wired to the Connect gate), start-when-I-log-in, reconnect-at-startup, dark theme (disabled — B is dark-only); clipboard limit (MB) + Save; Logs disclosure (level filter All/Info/Warning/Error, Refresh, Open log folder, mono log canvas); Advanced disclosure (my fingerprint, trusted list, revoke-by-fingerprint, startup address, layout import, open log folder); About (version, nearby-layout preference kept for parity, Open guide / Replay first-run tour). |
| **Guide** (first-run onboarding) | 6 pages: 1 Welcome + **Timer-driven radar** (expanding rings, orbiting sweep dot, green discovery blips, this-computer node) + install steps (Windows/Linux/Android) + embedded canonical logo; 2 Connect in 30 seconds; 3 Both ways / Server / Client; 4 Single edge or Double edge (tile diagrams); 5 Spatial mode grid; 6 Clipboard, lock screens & tips. Back / page dots / Skip tour / Next→Start footer. Launch opens the tour (first run); finishing sets the reopened-guide offset so sidebar/Settings reopen at Roles, and Settings › General can replay the full tour. |
| **Pairing dialogs** | Modal overlays over the whole window: outgoing *Compare codes* (peer, six-digit code in a mono CodeBox, peer fingerprint, Codes match/Cancel), incoming pairing (code + fingerprint, auto-connect tick, Allow/Deny), incoming link request (peer + address, auto-connect tick, Allow/Deny). Allow completes the mock flow: session becomes live/verified, Connected list and Devices tiles light up green/blue. |

Offline-service banner: appears above the page content whenever the
mock service is down, with a *Start service* button and spinner; the
Connect demo panel toggles it.

## Run

```powershell
cd uis\alt-b
cargo run            # debug build + launch
# or, after `cargo build`:
.\target\debug\kvm-ui-alt-b.exe
cargo build --release
```

Requirements: stable Rust, Windows host verified (the build script
embeds a DPI-aware version resource via `winres` when available, like
`kvm-ui`). No daemon, network or config files are needed — everything
is in-memory mock state. First launch opens the Guide radar tour;
click **Start using TheKVM** (or Connect in the sidebar) for the
Connect page, then try **Disconnect → Connect** to walk
scan → code-compare → allow, or use the *Pairing demos* panel.

Review aids (env vars, screens-only build): `THEKVM_ALT_B_VIEW`
(`connect|devices|settings|guide`), `THEKVM_ALT_B_SECTION`
(`devices|general`), `THEKVM_ALT_B_GUIDE` (0-5) and
`THEKVM_ALT_B_DIALOG` (`outgoing|incoming-pairing|incoming-link`)
pick the starting screen/dialog, e.g.
`$env:THEKVM_ALT_B_DIALOG='incoming-pairing'; cargo run`.

The committed `Cargo.lock` pins Slint 1.17.1 (the version the
repo-root lock resolves for `kvm-ui`); `Cargo.toml` itself asks for
`1.8` with the same features as `kvm-ui` minus `system-tray`.

## Stubs / not wired (by design — screens-only scope)

- No daemon/discovery/link activity: Scan, Connect, service start/stop
  and log refresh are Slint-side mock transitions (`Timer`s + property
  writes in `ui/app.slint`); host/port constants in `src/main.rs` are
  the seam (`kvm_protocol::DEFAULT_PORT`, `kvm_core::Mode` labels).
- Trusted-peer row mutations (rename/delete) show mock notices; rows
  clear for real once the peer book is wired.
- Grid placement records a note; cells don't physically rearrange yet.
- Settings toggles/inputs are local mock state (they do drive live
  mock behavior where the real UI does, e.g. Manual control gating
  the Connect manual panel, role sentence, service banner).
- Nearby-devices *layout* preference (Stacked/Command bar/Grid) is
  carried for parity; variant B's Connect layout is fixed two-column.
- Invite/QR pairing, tray icon, daemon supervision, clipboard and
  hotkey servicing: not in this variant's scope.
- Guide always starts at the Roles page when reopened (offset 2),
  exactly like the shipping UI; the radar page is reachable at launch
  and via *Replay first-run tour*.

## Layout of the crate

```
uis/alt-b/
  Cargo.toml      standalone crate (own [workspace]), slint 1.8 features
                  std + backend-winit + renderer-software + accessibility
                  + compat-1-2 (matching kvm-ui, minus system-tray)
  build.rs        slint-build + Windows version resource (DPI manifest)
  src/main.rs     window creation; kvm-core/kvm-protocol seam references
  ui/app.slint    the whole variant-B UI (mock state lives here)
  README.md       this file
```
