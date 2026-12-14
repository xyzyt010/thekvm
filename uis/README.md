# TheKVM — alternative UI variants (screens-first prototypes)

Three complete, from-scratch desktop UIs for TheKVM, built side-by-side
with the production app (`kvm-ui/`, Rust + Slint). **Same app, same
screens, same features — three different professional looks.** All are
screens-only for now: mock state and mock flows (scan → pick → connect →
compare six-digit code → allow), structured so the real daemon backend
(`kvm-daemon`) can be wired in later without redesigning the screens.

| Variant | Framework | Look | Navigation | Directory |
|---|---|---|---|---|
| **A — Light minimal** | Rust + Slint 1.8 | White cards on `#fafafa`, dark text, one green accent (`#22c55e`), hairline borders, generous whitespace | Top app bar (logo + tabs + session pill) | [`alt-a/`](alt-a/README.md) |
| **B — Command deck** | Rust + Slint 1.8 | Near-black `#101216`, hairlines, electric-blue accent (`#4a6cff`), green only for live states, monospace for addresses/codes | Left sidebar (208px, icons + labels, service status at foot) | [`alt-b/`](alt-b/README.md) |
| **C — LVGL** | **C + LVGL 9.3** | Near-black `#0a0a0b`, flat widgets, green accent + blue secondary, Montserrat | Top tab bar (like A, LVGL-native widgets) | [`lvgl/`](lvgl/README.md) |

![Variant A](alt-a/screenshot-connect.png)
![Variant B](alt-b/screenshot-connect.png)
![Variant C (LVGL)](lvgl/screenshots/connect.png)

## Shared screen inventory (all three)

- **Connect** — Nearby devices card (device dropdown, role dropdown
  *Both ways / Server / Client* with plain-language explainer, Scan +
  status line, Connect/Disconnect), manual IP / pairing-code panel
  gated by the Manual-control setting, *This computer* = No. 1,
  numbered *Connected Computers* list, Android controllers section.
- **Devices** — spatial screen-arrangement grid with lit crossing-edge
  bars, Single/Mirror (double edge), multi-node + mesh modes,
  axis/wrap/clamp toggles, grid editor.
- **Settings** — General (name, clipboard, lock-screen control,
  hotkey switch, discovery, autostart…), Devices (allowed connections
  with rename/remove/details, discovery sheet), Advanced (fingerprint,
  trusted list, revoke, startup address, layout import).
- **Guide / first-run onboarding** — animated radar (expanding rings,
  sweep, live blips, this-computer centre) + install steps, then the
  connect/roles/edges/spatial/tips pages.
- **Pairing dialogs** — outgoing compare-codes, incoming pairing,
  incoming link: six-digit codes, fingerprints, auto-connect tick,
  Allow/Deny.

## Shared rules (all variants)

- **One canonical logo — the original.** The purple-arrow/teal-bar
  vector (`android-app/app/src/main/res/drawable/ic_launcher_foreground.xml`,
  restored from git history) is the single artwork for every icon in
  the project; `python dist/gen-logo-icons.py` renders it to the master
  `packaging/windows/assets/logo.png`, the exe/installer ICO, tray and
  Linux icons, and the APK mipmap buckets. **Screens themselves carry
  no app icon** in any variant (text wordmarks only) — the icon lives
  on the window/taskbar, tray, installer, and desktop entries.
- **Grids are computers only.** Android is a controller and never
  occupies a grid cell in any variant. Computer tiles draw real
  monitors (bezel/screen/stand) and move by drag (with smooth snap)
  or double-click select + click-to-place.
- **Both edges, always.** There is no Single/Double choice anywhere;
  crossing is wraparound both-edges, explained only in the Guide.
- **Vertical-bar separators.** User-facing `name | address` style
  everywhere (no horizontal-dash separators), matching production.
- **Uniform control anatomy:** 36px controls, 15px labels, one accent
  colour per variant, green reserved for live/connected states.

## Build & run (each variant is standalone — the root workspace is untouched)

```sh
# Variant A (Rust/Slint, light)
cargo build --manifest-path uis/alt-a/Cargo.toml   # exe: uis/alt-a/target/debug/thekvm-alt-a.exe
uis/alt-a/target/debug/thekvm-alt-a.exe onboarding # preview args: onboarding|devices|settings|grid|connected|pairing|...

# Variant B (Rust/Slint, dark) — preview via env vars, see alt-b/README.md
cargo build --manifest-path uis/alt-b/Cargo.toml   # exe: uis/alt-b/target/debug/kvm-ui-alt-b.exe
THEKVM_ALT_B_VIEW=guide THEKVM_ALT_B_DIALOG=incoming-pairing uis/alt-b/target/debug/kvm-ui-alt-b.exe

# Variant C (C/LVGL) — CMake, LVGL fetched at configure time
cmake -S uis/lvgl -B uis/lvgl/build && cmake --build uis/lvgl/build --config Release
uis/lvgl/build/Release/thekvm-ui-lvgl.exe --screen=connect --screenshot=out.ppm   # headless render
ctest --test-dir uis/lvgl/build -C Release                                          # 5 screenshot tests
```

Verified on this Windows host (Dec 2026): A and B `cargo build` clean
and launch with all screens captured; C configures/builds from a fresh
tree (VS2022/VS18 generators), `ctest` 5/5, all five screens rendered
headless. Linux: A/B are standard Cargo crates; C builds with
GCC/Clang + CMake (offscreen driver needs no display; SDL2 enables a
window when installed).

## Status / next step

Screens + mock flows only — no variant talks to `kvm-daemon` yet.
Wiring order when a variant is chosen: reuse the seam already present
in each (`kvm-core`/`kvm-protocol` path-deps in A/B, `backend_stub.*`
in C) and port `kvm-ui/src/main.rs`'s IPC/discovery calls across.
Nothing here changes production behaviour: `kvm-ui/` remains the
shipped UI until a replacement is picked.
