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
| TheKVM-Windows-x86_64.zip | `a25be93da47675089efc9d5994a8f53ba49bcc41175375f369479a7467d60775` |
| TheKVM-Linux-x86_64.tar.gz | `71c7fdecb0e13a8c59764b8cac072283eee49e8a2d52eb4338ca566c2e880105` |
| thekvm_0.9.99_amd64.deb | `5034c2d4c37f5d4b4f2d6bbb7e0caa85b66a51920b2d1d73833fd335ed73457e` |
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

### Pass 12 (shipped)
- Desktop UI: scrollbar pinned to the right window edge with a clear
  gutter; one Scan control (arrow + text) that turns into the donut in
  place while scanning; no grey "N allowed" count or stray spinner.
- Computed details open per row (only the clicked computer expands).
- Settings > Devices: "This computer · name · ip" caption, Computers shows
  only live desktops, Android controllers appear below, and the saved book
  is retitled "Allowed connections". Larger index numbers and a tighter
  index/name gap on both lists.
- Clipboard: fixed the remaining reversion. The initial packet used to
  carry the last text AND the last file list (files sent last), so crossing
  re-applied stale files over newer text. It now sends only the current
  flavor, and skips entirely when unchanged. Identical content is never
  re-offered.
### Pass 13 (shipped)
- Scrollbar now lives in its own 16px column BESIDE the content, so it
  can never overlap or clip the right edge of any card, row or control on
  any screen.
- Scan button: 18px refresh glyph, vertically centred with the label.
- "This computer · name · ip" captions are 15px; the duplicate "This
  computer" row is removed from the Computers list; inline detail text is
  raised to match the surrounding rows.