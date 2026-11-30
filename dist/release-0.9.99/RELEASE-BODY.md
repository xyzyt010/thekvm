# TheKVM v0.9.99 — Final

One shared-cursor KVM for Windows, Linux Mint and an Android controller. Exactly four assets: one Windows zip, one Linux tarball, one `.deb`, one Android `.apk`.

## Downloads
- **Windows** — `TheKVM-Windows-x86_64.zip` (`kvm-ui.exe`, `kvm-daemon.exe`, service install script).
- **Linux** — `TheKVM-Linux-x86_64.tar.gz` (binaries + installer + systemd units), or `thekvm_0.9.99_amd64.deb` for Mint/Ubuntu.
- **Android** — `TheKVM-Android.apk`. The only Android artifact; no `.aab`, no duplicates.

## What's in this build
- **Cross-device control**: gapped grid columns now resolve to the nearest neighbour, and a saved arrangement whose self slot is named by fingerprint is repaired at startup so both Mirror facing edges lead to the linked peer instead of a stale offline machine. A handoff that names the real device (e.g. Mint → Windows) lands instead of being rejected as an unknown screen.
- **Clipboard**: bidirectional text, images and file lists. The OS change feed is no longer trusted alone — a short timed fallback keeps copies flowing on sessions where XFixes/WM_CLIPBOARDUPDATE is silent. Re-copying identical text or files is forwarded again; empty selections are ignored. Text and arbitrary file types (pdf, images, `.key`, `.pub`, `.txt`, …) are supported; files over the configured MB cap are refused with a toast on the copying machine.
- **Android controller**: sub-pixel touch deltas are accumulated instead of truncated, so slow and repeated drags keep moving the cursor; two-finger gesture state is cleared cleanly between gestures.
- **GUI**: uniform +1px type scale, larger outline-only home gear, aligned Settings back arrow, larger 3-dot glyph in allowed-connection rows, and the scrollbar pinned to the right window edge with a clear content gutter on every page.
- **Instant switching**: `Ctrl+Shift+1` returns control here, `Ctrl+Shift+2…` drives that computer (Devices order). Toggle in Settings.
- **Pre-login**: opt-in control of the Windows lock screen and Mint greeter in both directions, respecting both machines' modes and both opt-in flags.

## SHA-256
| Asset | SHA-256 |
| --- | --- |
| TheKVM-Windows-x86_64.zip | `47a18c97b1ad1abd87e3ef1ff6bb67419e217ed216ca2564e18277845a8d33ce` |
| TheKVM-Linux-x86_64.tar.gz | `acf342db5ac8a149e4a75aeeb3a84d3f82c5ae9e5dad5eb41338fb47a9d85809` |
| thekvm_0.9.99_amd64.deb | `348797f5e3247929e3d108fc7cc7a793030aa42e359deffce9e3584ff4337d39` |
| TheKVM-Android.apk | `13e7a117d7ca4e397670bdf9ae3dbf45fd3cba74088a5bf6c21346870b83224b` |

## Notes
- Only this release and the previous Android-controller release remain. Older releases and stale assets were removed.
- Android clipboard is intentionally not advertised until file/text paste is verified on physical hardware.

### Pass 11 (shipped)
- Clipboard delivery no longer floods the control pipe: identical bytes are
  re-offered only on a real ownership change and at most every 600 ms. The
  first copy after launch is offered (seeded baseline), text and file polls
  are faster, and the X11 file read can no longer stall text.
- Android trackpad reworked: tap = click, press-and-hold = drag/select,
  two-finger tap = right click, two-finger drag = scroll with sub-pixel
  carry. New persistent pointer speed, scroll speed, natural scrolling and
  0/90/180/270 rotation.
- Motion between machines folds 2 events per packet instead of 4, so the
  remote cursor glides instead of stepping.
