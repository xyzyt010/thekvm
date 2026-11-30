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
| TheKVM-Windows-x86_64.zip | `9bacceb1ed9d5cd867bb065f2bb2dc51001d932d20609e905d2f1dca0ba995e3` |
| TheKVM-Linux-x86_64.tar.gz | `a97852dcb864c6c48e603ceb352af83134537a49f9914c1512b66300fa17cfb3` |
| thekvm_0.9.99_amd64.deb | `b092f6066ac80c56df2d8e5f64e1ad0323879c20dc52d79792d3322285863380` |
| TheKVM-Android.apk | `5c6fd80e2988b1dff30de97f4b4f81d03b24da4d72eab4054596fa4d5cc60097` |

## Notes
- Only this release and the previous Android-controller release remain. Older releases and stale assets were removed.
- Android clipboard is intentionally not advertised until file/text paste is verified on physical hardware.
