# TheKVM v0.9.99 — Final

One shared-cursor KVM for Windows, Linux Mint and an Android controller. **Exactly four assets:** one Windows zip, one Linux tarball, one `.deb`, one Android `.apk`.

## Downloads
- **Windows** — `TheKVM-Windows-x86_64.zip` (`kvm-ui.exe`, `kvm-daemon.exe`, service install script).
- **Linux** — `TheKVM-Linux-x86_64.tar.gz` (binaries + installer + systemd units), or `thekvm_0.9.99_amd64.deb` for Mint/Ubuntu.
- **Android** — `TheKVM-Android.apk`. This is the only Android artifact; no `.aab`, no duplicates.

## What's in this build
- **Two views** — Connect (main) and Settings (Devices / General), with a back arrow aligned to the Settings title and an outline-only gear on the home screen. The yellow service banner is the single control for starting the background service; there is no duplicate button.
- **Instant switching** — `Ctrl+Shift+1` returns control here, `Ctrl+Shift+2…` drives that computer (Devices order). Toggle it in Settings.
- **Pre-login control** — opt-in control of the Windows lock screen and the Mint greeter, in both directions, respecting each machine's configured mode. Requires both the pre-login and lock-screen opt-ins and a pinned peer.
- **Android controller** — gesture state resets cleanly between gestures, so the cursor keeps moving after the first touch; one live session, no duplicate connect attempts.
- **Repaint fix** — a Win32 repaint guard forces full-surface presents after minimize / tray restore, ending the transparent/white partial-render glitch.
- **Clipboard** — text and files, bidirectional, with a size limit.

## SHA-256
| Asset | SHA-256 |
| --- | --- |
| TheKVM-Windows-x86_64.zip | `fab3597c84e9336ff800b63023d2ae1b21a72c5f2dee3df810de56fc547359f7` |
| TheKVM-Linux-x86_64.tar.gz | `6ded455d6b501e1f166c4161f89a7a1f59f60b1c486ec1a19a0008efb6f23935` |
| thekvm_0.9.99_amd64.deb | `8861a2539b30b413747855af17ef47b120c2d5a72f7acda38e9e14e028b78272` |
| TheKVM-Android.apk | `789f3e2196276fa97c10435bc78465ff37f951444cf3a62eeec73f228bbd7381` |

## Notes
- Older releases and stale assets have been removed; only this release and the previous Android-controller release remain.
- Android clipboard is intentionally not advertised until file/text paste is verified on physical hardware.
