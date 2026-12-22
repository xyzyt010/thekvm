# TheKVM v0.10.0

Fixes the Linux crossing cursor glitch, exact desktop typing, and the Android trackpad UI/rotation.

## Fixes
- **Smooth entry/exit crossings:** non-Windows cursor warps are single-shot, removing the split-second spring/back-and-forth glitch on crossing and return.
- **Exact typed text on X11:** typing now uses the active layout's existing keycodes and Shift levels (with XKB group and Caps Lock handling; out-of-layout Unicode uses a settled scratch remap). `destroy` arrives as `destroy`.
- **Android two-position rotation:** gyroscope/rotation-vector driven portrait (0°) and landscape (90°) with hysteresis; the screen, thin header, wide trackpad and compact type bar follow. A small rotate icon toggles manually until the next physical rotation.
- **Cleaner trackpad:** removed Left/Right click, Prev/Next and the old Rotate button. The top bar shows the current computer and switches with a sideways swipe.
- **Orientation illustration:** symmetric phone with matching ends, curved arrows and 0°↔90° animation; no text or degree readout.

## Assets
Linux x86_64/ARM64 (`.deb`, tarball), Windows x86_64/ARM64 (setup, zip), and `TheKVM-Android-Material3.apk` (versionCode 2). Verify every download against `SHA256SUMS.txt`.

Linux release binaries require glibc ≥ 2.39 (Ubuntu 24.04 / Mint 22 / Debian 13+); use the source packages on older distros.
