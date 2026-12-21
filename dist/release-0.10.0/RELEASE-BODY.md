# TheKVM v0.10.0

Fixes the Linux crossing cursor glitch and Android typing/rotation UI.

## Fixes
- **Smooth entry/exit crossings on Linux:** cursor warps are single-shot outside Windows, removing the split-second spring/back-and-forth glitch when crossing or returning.
- **Exact text injection on X11:** typed text now uses the active keyboard layout's existing keycodes and Shift levels, with XKB group/Caps Lock handling and settled scratch handling for out-of-layout Unicode. `destroy` no longer becomes `dsrryeedd`.
- **Android two-position trackpad:** gyroscope-based portrait (0°) and landscape (90°) rotation with hysteresis; the screen orientation, thin/compact header, large horizontal trackpad and compact type bar follow it.
- **Cleaner trackpad UI:** removed Left/Right click and Prev/Next text buttons and the old Rotate button; added a small rotate icon and a swipeable device header showing the current computer.
- **Redesigned orientation illustration:** symmetric phone silhouette (both ends the same colour) with curved rotation arrows and smooth 0°↔90° animation; no text or degree readout.

## Platform notes
- Linux release binaries target glibc ≥ 2.39 (Ubuntu 24.04 / Mint 22 / Debian 13+). X11 and Wayland are compiled in; source packages support older glibc.
- Windows ARM64/Linux ARM64 assets are built by the release workflow; Windows hardware validation remains pending.
- Android APK is signed with the existing TheKVM release key; versionCode 2 / versionName 0.10.0.

## Verify
Check `SHA256SUMS.txt` in this release. Physical touchpad/cursor and desktop typing tests are left to the user per instruction.
