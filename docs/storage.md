# Cache and storage

- Recorded file paths are the source of truth after a restart, when rqbit's
  torrent IDs change. Reject paths with `..` (they come from untrusted
  torrent metadata); deleting a torrent's files also removes its saved
  piece bitfield.
- Maintenance never removes an open session's file (failed ones too: the
  player recovers on the same source) or a root still recorded in the
  cache index.
- Eviction goes least recently used first, with titles the viewer is
  part-way through (in history, started, under 95%, watched in the last
  30 days, matched on the cache entry's media key) last. While Cubo is
  within its own budget, a tight disk filled by something else does not
  evict those unless the volume is critical (512 MiB): on 2026-10-21 it
  took a pack the viewer was 72% into and the resume took two minutes.
- A nearly full disk pauses every torrent and fails only sessions that
  still need to download. A session whose file is complete plays on from
  the paused torrent. Failing it let eviction delete the very season pack
  being watched.
- Only playback sessions and prefetch warm-ups may transfer; cached
  torrents pause when idle. Prefetched and never-played torrents stay
  parked (see [playback.md](playback.md)).
- On Unix, reserve an idle source by taking the exclusive lock on its
  saved metadata through deletion and directory cleanup. Recheck use
  after taking the lock. A detached torrent needs only file cleanup.
  Older entries without metadata still use `rqbit_delete`, which checks
  whether a 500 means the torrent is already gone before proceeding.

## Streaming storage

The download budget defaults to 1 GiB for a new configuration. Respect
existing saved settings. This is an eviction target. Active sessions,
warm-ups and the next episode are protected, and each remux and the
preview cache have separate limits. Concurrent streams can exceed it.

In Core → Content cache, **Used now** reports allocated download space.
**Storage limit** is a saved setting independent of current usage. Confirming
**Clear cache** stops playback and removes temporary content while preserving
the limit, watch history and saved titles. The panel refreshes after the
request and reports an empty cache only when both the entry count and used
bytes are zero. Lowering the limit takes effect on a maintenance pass.

- A streaming torrent larger than 192 MiB uses up to 192 MiB of temporary
  slots plus a 192 MiB allowance for durable data. The whole pack shares
  both limits, including episodes smaller than a window. Existing verified
  data counts against the allowance and stays intact. No live file is
  trimmed to make it fit. If fewer than eight pieces fit in the window,
  use normal files. All session downloads still follow reader demand.
- For a large file the first 16 MiB, last 8 MiB and whole pieces at file
  boundaries normally stay on disk. Once the allowance runs out, use
  temporary slots for new pieces there too. A piece shared by two episodes
  occupies one slot and can never be saved as half a piece. This prevents
  a long-running season pack from accumulating every episode's opening and
  index while the pack is protected from eviction.
- Reuse verified slots as readers advance. Never advertise or serve a slot
  under a previous piece number. Reads outside the window fetch missing
  pieces again. Only verified resident data can supply embedded captions.
- During active playback, budget up to 160 MiB of the existing 192 MiB
  window for future pieces relative to the viewer. Leave at least two
  pieces of margin before rounding. Disable this extra demand when
  pieces are too large for the window. The converter
  can be well ahead of the viewer. Its position must not move that budget
  forward a second time. Additional readers suspend this extra demand.
- Exclude temporary pieces from every saved bitfield, including the last
  flush at pause. On close, preserve up to 30 seconds of already verified
  footage from the resume point, including converter pre-roll and room for
  the next keyframe on grid remuxes. Allow 4 MiB before and 8 MiB after,
  capping the whole range at 64 MiB before rounding to whole pieces.
  Use only the remaining durable allowance. A full pack or a missing
  piece can therefore need the network on reopen. Skip this copy in the
  final three seconds, when the player would restart the title. No transfer
  starts on close. Title warm-ups still request at most 24 MiB at resume.
  Release scratch space on pause once grace periods expire. On Unix the
  anonymous file disappears on process exit too. Include its allocated
  blocks in usage while it is open.
- On Unix keep six recently used idle torrent handles where possible.
  Detaching older ones uses the exclusive metadata lock, preserves saved
  data and releases in-memory indexes. Opening a title can recreate its
  handle from the saved metadata and verified bitfield.

## Trimming

Finished videos do not keep their gigabytes, and they are not simply deleted
either (`trim.rs`). Cubo gives back the pieces nobody needs and leaves the
file at full length with holes in it:

- A finished title keeps its opening (30 s, 8–48 MiB) and its last 8 MiB
  (the index), so it starts from disk while the swarm connects. A 4 GB film
  becomes about 40 MB.
- A title left part-way also keeps everything from two minutes before that
  point. After 30 days without watching, only five minutes past it.
- This happens after ten idle minutes, checked every ten
  minutes. Over budget or on a tight disk it happens at once, least recently
  used first, and only then are whole titles evicted.
- Files the library knows nothing about stay whole until space runs out. In
  a season pack, each file is matched to its own episode by name.

Rules that keep it safe:

- The piece record (`piece-state/<hash>.bitv`) is replaced *before* any hole
  is made, by a new file and a rename. A crash in between wastes space until
  the next pass; the other order would play zeros. rqbit may still flush its
  old record, but into the file it had open.
- Only idle sources: no session (failed ones count), prefetch or warm
  torrent. rqbit forgets the torrent first, so the next session reads the new
  record, as after a restart.
- Trimming skips symlinks, hard-linked files and out-of-bounds index offsets.
  The open file must still match the file selected for trimming.
- If trimming frees too little, eviction rechecks for open sessions and
  uses the info hash to remove the entry. The numeric torrent ID may
  already have been cleared during the same pass.
- Every Core holds a shared lock on `torrent-meta/<hash>.torrent` for the
  sources it manages; trimming needs the exclusive lock and skips the source
  otherwise. A released Core and a dev Core can share this folder, and unlike
  a deleted file, a hole shows through handles that are already open. Cores
  up to 0.0.47 take no lock, so nothing is trimmed while a Core listens on
  the other port (`beside_another_core`).
- Holes are tried on a scratch file first. Where they do not work (exFAT and
  some network drives, and Windows for now) nothing is trimmed.
- Playing a trimmed title downloads missing pieces as readers need them.

## What else Core keeps

All of it is cleared with the cache, small, and capped:

- `torrent-meta/` — saved `.torrent` files, and per source the probe result,
  keyframe index and useful peers (see [playback.md](playback.md)).
- `catalog-cache/` — TMDB, stream-list and subtitle-list answers, gzipped, 48 MiB
  at most (see [player-and-library.md](player-and-library.md)).
- `preview-clips/` — up to eight daily clips or 64 MiB. Clearing the
  cache also clears these clips.

The browser keeps up to 60 fallback source lists with a 65,536-character
limit per list and a 524,288-character total. Drop old entries if the
storage quota is tight. A write failure must never block playback.
