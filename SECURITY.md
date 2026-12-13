# Security policy

## Threat model (short version)

TheKVM's privileged component injects keyboard/mouse input, so it is
built like a remote-access tool, not a toy:

- Every session is authenticated by certificate-fingerprint pinning on
  both machines, with a six-digit comparison code during pairing.
- Discovery advertisements carry only name/port/fingerprint metadata
  and **never** authorize input.
- The receiver admits **one live controller** at a time; a second
  trusted peer gets an auditable busy rejection.
- Lock-screen control is opt-in, separately gated on both peers, and
  on Windows runs through the LocalSystem service + per-desktop
  helpers; on Linux through a sandboxed system service with `/dev/uinput`.
- Release artifacts are published with `SHA256SUMS.txt`; the one-paste
  installers verify downloads against it. Windows builds are currently
  **unsigned** (SmartScreen may warn) — verify the checksum if in doubt.

## Reporting a vulnerability

Please report privately to the maintainer via GitHub's private
vulnerability reporting ("Security" tab → "Report a vulnerability") or
by opening a minimal issue asking for a private contact channel. Do
not publish exploit details before a fix is available.

Include: affected version, OS/architecture, connection direction, and
a reproduction. Reports that break the pairing/containment properties
above (authentication bypass, unauthorized injection, trust-book
corruption) are treated as highest priority.
