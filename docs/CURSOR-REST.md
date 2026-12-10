# Cursor resting position: no centre park on show, rest at the landing edge

Date: 2026-12-10
Build: Windows daemon `f50272cacc5bcbaf…`, commit `d69a20c`.

## Report

"When the cursor is in the other machine, why is it not in its last
position and instead in the middle of the screen? Make it rest at the
last position on that device instead of the middle, but entry must still
go to the respective edge as now."

## Diagnosis

Two different cursors are in play:

- **Peer entry** already lands at the respective edge: Mint's journal
  shows `receiver placed cursor at entry x=1439 y=365` (edge inset,
  proportional along-edge coordinate). Unchanged by this fix.
- **Sender park**: while driving a peer, the local cursor is glued to
  the screen-centre park as the motion-sampling anchor (Deskflow does
  the same) — but TheKVM *drew* an arrow there, so the local screen
  showed a cursor parked mid-screen for the whole drive. On return it
  rests at the router's landing edge (mirrored exit edge), unless the
  homecoming resync adopted park residue (2px tolerance) as truth.

## Fix

- While suppression holds, the forced cursor shape is a cached, fully
  transparent 16x16 cursor (`driving_cursor()` in `capture.rs`): the
  hook thread and the guard shield answer transparent instead of arrow.
  A `SetCursor` shape restores itself when forcing stops — no
  `ShowCursor` counter to unbalance, nothing to leak on a kill (the
  shape dies with the process/shield). Creation failure falls back to
  the arrow. The centre park itself is untouched: it is the sampling
  anchor and needs headroom on every axis; it is simply not drawn.
- `resync_home_to_truth` park tolerance widened 2px -> 16px: the
  sampler arms warp home asynchronously, so the cursor can sit a few
  px off the exact park at the return instant. That residue is never
  user intent (local input was suppressed all drive); the landing
  edge now always wins over centre adoption.

## Verified live

Scripted crossing through the SYSTEM-helper backend:

- During drive: `GetCursorInfo` reports a custom (non-arrow) cursor at
  the park position — transparent shape active.
- Return: journal `topology edge return … x=8 y=495` (landing edge),
  cursor shape back to the normal arrow afterwards.

## Note

A freshly spawned child seeds its router from the OS cursor. If the
previous child was killed mid-drive (e.g. by a deploy), the OS cursor
still sits at the park centre and the seed adopts it until the next
edge return re-pins to a landing edge — indistinguishable from a user
who genuinely left the cursor centred.
