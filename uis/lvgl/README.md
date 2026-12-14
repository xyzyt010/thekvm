# TheKVM LVGL UI — DESIGN C (screens-only mock)

A NEW desktop UI variant for TheKVM, written from scratch in C with
[LVGL 9](https://lvgl.io/), living side-by-side with the existing Slint
app (`kvm-ui/`). It does not replace or modify any existing crate.

**Scope: screens only.** All data is mock (`src/backend_stub.*` — sample
device names/addresses, pairing code `482913`). Buttons, dropdowns,
switches and tabs are interactive visually (LVGL events update labels,
run the mock connect/pairing flow, toggle switches), but there is **no
daemon backend yet**. `backend_stub.h` is the single seam where real
kvm-daemon IPC replaces the hardcoded rows later.

## DESIGN C

- Near-black canvas `#0a0a0b`, hairline borders `#26262c`, flat widgets,
  generous padding (20px page inset).
- One green accent `#22c55e`, blue secondary `#4a6cff`.
- Top tab-bar navigation: **Connect · Devices · Settings · Guide**,
  with the exact canonical logo: the Android APK launcher icon raster
  (`android-app` `mipmap-xxxhdpi/ic_launcher.png`, a byte-identical copy
  lives in `assets/ic_launcher.png`), embedded as a generated LVGL
  image (`src/logo_image.c` — regenerate with
  `python dist/gen-lvgl-logo.py` from the repo root). No redrawn
  approximation.
- Built-in Montserrat fonts only (14–32), no asset downloads.

## Screens (mirroring `kvm-ui/ui/app.slint`)

| Tab | Contents |
|---|---|
| **Connect** | Nearby devices card: device dropdown, role dropdown (Both ways / Server / Client) with live explainer sentence, Scan button + status line, Connect/Disconnect button, *Simulate incoming pairing request* demo button. Below: **This computer** row (green cursor dot, `1.`) and **Connected Computers** list (numbered, dotted, right-aligned addresses). Connect runs the mock pairing ceremony first. |
| **Devices** | Screen-arrangement spatial grid: monitor tiles (bezel/screen/neck/base, green exit bar on this computer, teal entry bar on the linked one, power LEDs), one dimmed/offline neighbour, an empty cell. Clicking a tile selects it. Below: Crossing edges picker (Single / Mirror cards), Multi-node grid + horizontal/vertical/wrap toggles, Allowed connections list. |
| **Settings** | This computer name field (+Save, updates the Connect row), General toggle card (lock-screen control, Ctrl+Shift+number, clipboard sync + limit, reverse scroll, auto-discovery, manual control, autostart, reconnect, dark theme), Allowed connections rows, Advanced (fingerprint, Nearby layout dropdown, mock Logs), Guide entry that jumps to the Guide tab. |
| **Guide** | Six-page onboarding mirroring the Slint guide: radar canvas (concentric rings, crosshair, sweep arm, machine blips) for *Welcome*, then Connect-in-30-seconds, Both ways/Server/Client, Single vs Double edge, Spatial mode, Clipboard & tips. Back / Skip tour / Next navigation with `n / 6` indicator. |
| **Pairing dialog** | Modal overlay: incoming/outgoing wording, peer + address + mock fingerprint, the six-digit code big in green (`482 913`), *Auto-connect next time* checkbox, **Allow** (green) / **Deny** (red) buttons. Allow flips the Connect page to Disconnect and adds the peer row; Deny reports the refusal. |

## Build

Requirements: CMake ≥ 3.20, a C11 compiler (MSVC on Windows, GCC/Clang
on Linux), git + network on first configure (LVGL is fetched, not
vendored). LVGL **9.3.0** is pulled via CMake FetchContent
(`GIT_TAG v9.3.0`, shallow clone into `build/_deps/`).

LVGL config is the [`lv_conf.h`](lv_conf.h) next to `CMakeLists.txt`
(32-bit colour, Montserrat fonts, C-library stdlib; it also cancels
LVGL 9.3's MSVC `dllimport` definition so the static `lvgl.lib` links
cleanly — see the comment at the top of that file).

### Windows (MSVC, verified on this host: VS 2022 BuildTools + CMake 4.2)

```powershell
cd uis\lvgl
cmake -S . -B build -G "Visual Studio 17 2022" -A x64
cmake --build build --config Release --target thekvm-ui-lvgl
```

(Omit `-G`/`-A` to use the newest installed Visual Studio generator.)
Produces `build\Release\thekvm-ui-lvgl.exe` (single static exe, ~0.6 MB).

With [Ninja](https://ninja-build.org) + an MSVC developer shell
(`vcvars64.bat` first, so `cl.exe` is on PATH):

```powershell
cmake -S . -B build-ninja -G Ninja -DCMAKE_BUILD_TYPE=Release
cmake --build build-ninja
```

### Linux

```sh
cd uis/lvgl
cmake -S . -B build -DCMAKE_BUILD_TYPE=Release
cmake --build build
```

## Run

```sh
# Windowed (only in builds where SDL2 was found at configure time):
./build/Release/thekvm-ui-lvgl.exe        # Windows
./build/thekvm-ui-lvgl                    # Linux / Ninja

# Headless screenshot (works in every build, no display needed):
./thekvm-ui-lvgl --screenshot=out.ppm
./thekvm-ui-lvgl --screen=devices  --screenshot=devices.ppm
./thekvm-ui-lvgl --screen=settings --screenshot=settings.ppm
./thekvm-ui-lvgl --screen=guide    --screenshot=guide.ppm
./thekvm-ui-lvgl --screen=pairing  --screenshot=pairing.ppm   # Connect + dialog open
./thekvm-ui-lvgl --screen=connect --width=1280 --height=800 --screenshot=big.ppm
```

Options: `--screen=connect|devices|settings|guide|pairing`,
`--screenshot=path.ppm`, `--width=N --height=N`, `--help`.

Without SDL2 and without `--screenshot`, the app renders a few frames
offscreen, prints a short note, and exits — there is no window to open.

### Display drivers

- **SDL2 (preferred when available):** `CMakeLists.txt` probes
  `find_package(SDL2)`. If found, `src/driver_sdl.c` opens a 960×640
  window, feeds mouse clicks/motion to LVGL, and quits cleanly on
  window close. Install SDL2 (`apt install libsdl2-dev`, or vcpkg/
  MSYS2 on Windows) and re-configure to enable it.
  Force offscreen with `-DTHEKVM_UI_FORCE_OFFSCREEN=ON`.
- **Offscreen framebuffer (fallback, and the CI/headless path):**
  `src/driver_offscreen.c` renders into an owned 32-bit framebuffer.
  `--screenshot=path` dumps it as a **binary PPM (P6)** image and exits
  0 — this is what CI uses (see `ctest` below). PPMs open in most image
  viewers; convert if needed, e.g.
  `python3 -c "from PIL import Image; Image.open('out.ppm').save('out.png')"`
  (the committed PNGs in `screenshots/` are exactly that conversion).

### Tests

```sh
ctest --test-dir build -C Release --output-on-failure
```

Five tests render one screenshot per screen headlessly and assert the
`screenshot written` line. (Requires the screenshot output paths to be
writable; test working dir is the build tree.)

## Layout

```
lv_conf.h            LVGL config (in the top-level dir, per LVGL CMake convention)
CMakeLists.txt       FetchContent(LVGL v9.3.0) + SDL2 probe + tests
src/
  main.c             CLI (--screen/--screenshot/--width/--height), driver select, pump loops
  backend_stub.*     MOCK data + mock actions  <-- daemon IPC goes here later
  theme_c.*          DESIGN C colours + flat widget styles/constructors
  ui_widgets.*       toggle rows, monitor tiles, peer rows, dots
  ui_app.*           shell: canonical logo image, top tab bar, page host, status bar
  logo_image.*       generated LVGL descriptor of the APK launcher icon (do not hand-edit)
  ui_connect.*       Connect page (+ pairing outcome hooks)
  ui_devices.*       Devices spatial grid page
  ui_settings.*      Settings page
  ui_guide.*         Guide/onboarding radar page
  ui_pairing.*       pairing approval dialog (six-digit code)
  driver_offscreen.* headless framebuffer driver + PPM dump (shared fb with SDL)
  driver_sdl.*       SDL2 window + mouse indev (only compiled with SDL2)
screenshots/         PPM dumps rendered by this app (+ PNG conversions)
```

## Notes / known limitations (honest list)

- **SDL2 path was not compiled on the verification host** (no SDL2
  installed there): `driver_sdl.c` is written against the standard
  SDL2 API and is only built when CMake finds SDL2, but treat the
  first SDL2 build as unproven until run once.
- Linux build was not exercised on the verification host (Windows);
  the same CMake + offscreen path is what CI should use first.
- LVGL flex containers under-measure auto heights when their children
  are wrapped labels at percentage widths (cards clip their last rows).
  The cards therefore pin explicit heights — if you raise font sizes
  or window widths a lot, re-check card heights in `ui_connect.c`,
  `ui_settings.c`, `ui_devices.c`.
- Settings/Devices pages scroll at 960×640 (like the Slint app);
  Connect and Guide fit one screen at the default size.
- The radar sweep arm is static (a mock); a real backend can rotate it
  with `lv_obj_set_style_transform_rotation` per frame.
