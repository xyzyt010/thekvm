# TheKVM v0.9.99 — Final

One shared-cursor KVM for Windows, Linux Mint and an Android controller. Exactly four assets: one Windows zip, one Linux tarball, one `.deb`, one Android `.apk`.

## Downloads
- **Windows** — `TheKVM-Windows-x86_64.zip` (`kvm-ui.exe`, `kvm-daemon.exe`, service install script).
- **Linux** — `TheKVM-Linux-x86_64.tar.gz` (binaries + installer + systemd units), or `thekvm_0.9.99_amd64.deb` for Mint/Ubuntu.
- **Android** — `TheKVM-Android.apk`. The only Android artifact; no `.aab`, no duplicates.

## What's in this build
- **Cross-device control**: gapped grid columns now resolve to the nearest neighbour, and a saved arrangement whose self slot is named by fingerprint is repaired at startup. A handoff that names the real device (e.g. Mint → Windows) lands instead of being rejected as an unknown screen.
- **Clipboard**: bidirectional text, images and file lists. The OS change feed is no longer trusted alone — a short timed fallback keeps copies flowing on sessions where XFixes/WM_CLIPBOARDUPDATE is silent. Re-copying identical text or files is forwarded again; empty selections are ignored. Text and arbitrary file types (pdf, images, `.key`, `.pub`, `.txt`, …) are supported; files over the configured MB cap are refused with a toast on the copying machine.
- **Android controller**: sub-pixel touch deltas are accumulated instead of truncated, so slow and repeated drags keep moving the cursor; two-finger gesture state is cleared cleanly between gestures.
- **GUI**: uniform +1px type scale, larger outline-only home gear, aligned Settings back arrow, larger 3-dot glyph in allowed-connection rows, and the scrollbar pinned to the right window edge with a clear content gutter on every page.
- **Instant switching**: `Ctrl+Shift+1` returns control here, `Ctrl+Shift+2…` drives that computer (Devices order). Toggle in Settings.
- **Pre-login**: opt-in control of the Windows lock screen and Mint greeter in both directions, respecting both machines' modes and both opt-in flags.

## SHA-256
| Asset | SHA-256 |
| --- | --- |
| TheKVM-Windows-x86_64.zip | `cd1ca2dc323e3a016ba02edb621b8f84020fc489077df89fc12b26c4c51d1ec7` |
| TheKVM-Linux-x86_64.tar.gz | `718841a458c5e261f358eb007608ddbb0b53e0f2546683c5dcb28a01d50f114f` |
| thekvm_0.9.99_amd64.deb | `d457dcfcd6e21c51df2b92921d7fbf2cab8b56c983c9e1f7cce46be22a4fd5e7` |
| TheKVM-Android.apk | `5c6fd80e2988b1dff30de97f4b4f81d03b24da4d72eab4054596fa4d5cc60097` |

## Notes
- Only this release and the previous Android-controller release remain. Older releases and stale assets were removed.
- Android clipboard is intentionally not advertised until file/text paste is verified on physical hardware.
