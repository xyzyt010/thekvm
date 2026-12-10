# Windows edge entry/exit rest: enter at the edge, rest at the edge

Date: 2026-12-10
Build: Windows daemon `5a0e5ba9813e9aba…` (this fix), after `d69a20c`.

## Report

Even after the cursor-rest fix, on Windows the cursor still entered in
the middle of the screen; on Mint it worked. The cursor should enter at
the edge of the screen and rest there on exit — on Windows too.

## Diagnosis

Two Windows-only boundary paths, both different from Mint:

1. **Sender homecoming adopted the drive park.** While driving, the
   Windows cursor is glued to the screen-centre park as the sampling
   anchor. On return, `resync_home_to_truth` is supposed to ignore the
   park and let the router's landing edge win. It recognised the park
   only via the one-shot park hint, which is published by the capture
   helper and relayed ahead of the next forwarded input frame — at the
   return instant it frequently has not landed yet. The resync then
   adopted the OS cursor (still sitting exactly on the centre park) as
   truth, and every caller warped to the router position: centre. The
   journal proved the handoff side was fine (`topology edge return …
   x=8`) — the centre appeared after it, at the warp. Mint has no
   centre park, which is why Mint worked.
2. **Receiver entry/exit never touched the border pixel.** Entries
   landed at the sender inset (96px inside the edge), and a fast fling
   could reach the receiver hop threshold from inside the screen
   without any placed motion ever putting the visible cursor on the
   border — so on exit the Windows cursor rested wherever the last
   motion left it, not at the edge it exited through.

## Fix (Windows only; Mint paths unchanged)

- `resync_home_to_truth`: a cursor found at the local screen centre
  (±16px, `cursor_at_screen_centre`) at a homecoming is park residue
  by construction — local input was suppressed for the whole drive —
  so warp to the router's landing edge instead of adopting centre.
  The hint arm is unchanged and now shares one current-cursor query.
- Receiver `PointerHandoff`: after the wire→truthful remap, snap the
  crossing axis onto the border pixel (`snap_entry_to_edge`). The
  crossing axis is identified by sitting at the sender's inset
  distance (`ENTRY_INSET_PX`); the along-edge coordinate stays
  proportional, including near corners. Warp and tracker both start
  on the edge.
- Receiver hop exit: before the `HandoffRequest` goes out, place the
  visible cursor on the exit border (`exit_border_point` over the
  clamped tracked point; absolute placement first, entry warp as
  fallback) so the cursor rests at the edge it exited through.

## Tests

- `windows_entry_snaps_onto_the_edge`,
  `windows_exit_rests_on_the_border`,
  `windows_centre_park_residue_is_recognised` — pure mapping/verdict
  units. Full `kvm-daemon` suite: 108 passed.

## Not self-verified

Per the standing instruction for this release, functional crossing
verification (physical Mint↔Windows drives) is left to the user.
