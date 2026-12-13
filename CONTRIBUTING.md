# Contributing to TheKVM

Thanks for helping. TheKVM is GPL-3.0-or-later; by submitting a change
you agree to license it under the same terms.

## Build & test

```sh
cargo build --workspace
cargo test --workspace
cargo clippy --workspace --all-targets -- -D warnings
cargo fmt --all -- --check
```

CI runs the same gates on Windows, Linux x86_64, Linux ARM64, and
Windows ARM64 (plus FreeBSD / musl cross-checks of the platform crate).
The isolated LAN integration checks (`tools/lan-integration.ps1` /
`tools/lan-integration.sh`) exercise pairing, roles, and revocation
with temporary state — run them when you touch transport or pairing.

## Ground rules for input-path changes

The product promise is *native feel*: strict edge-exact entry/exit,
exact typed characters, lossless scroll distance, and clicks that land
where the user aimed. Concretely:

- **Never abandon a begun frame.** A timeout may drop a frame that has
  not started; once bytes are on the wire the frame completes or the
  episode ends. Button presses are never silently dropped.
- **Scroll distance is conserved.** Quantization may bank remainders,
  but total travel across a gesture must equal the sum of its parts.
- **One report per frame.** Do not emit both detent and hi-res wheel
  reports for the same travel in one SYN/Input batch.
- **Every timing change needs a headless test** (pure-function tests
  around dedup/banking/coalescing live next to the code) plus a note
  in `CHANGELOG.md` saying what physical behaviour you verified.

## Platform notes

- Linux: X11 (XI2/Core), Wayland (portal/libei), and evdev/uinput paths
  coexist — fixes usually need to land in the right one(s); check which
  backend a report used before generalizing.
- Windows: service (`LocalSystem`) and user-session receivers must keep
  the same injector contract (real placement acks, desktop gating).
- Keep versions in sync: `Cargo.toml` is the source of truth; the Inno
  script default and the .deb builder default mirror it.

## Reporting bugs

Please include: OS + desktop session (X11/Wayland), architectures,
connection direction, the daemon/UI log lines around the failure
(Settings → Logs; link logs contain `crossing record` lines for edge
forensics), and whether it reproduces under CPU load.
