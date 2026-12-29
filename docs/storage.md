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
- rqbit answers deleting a torrent it does not manage with a 500, not a
  404. `rqbit_delete` checks the torrent is unknown before treating that as
  done; otherwise pre-restart cache entries can never be evicted and the
  budget falls on the title just watched.

## Trimming

Finished videos do not keep their gigabytes, and they are not simply deleted
either (`trim.rs`). Cubo gives back the pieces nobody needs and leaves the
file at full length with holes in it:

- A finished title keeps its opening (30 s, 8–48 MiB) and its last 8 MiB
  (the index), so it starts from disk while the swarm connects. A 4 GB film
  becomes about 40 MB.
- A title left part-way also keeps everything from two minutes before that
  point. After 30 days without watching, only five minutes past it.
- This happens 12 hours after the title was last watched, checked every ten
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
- Playing a trimmed title downloads what is missing again. rqbit fetches what
  is ahead of the viewer first and what is behind them last.

## What else Core keeps

All of it is cleared with the cache, small, and capped:

- `torrent-meta/` — saved `.torrent` files, and per source the probe result,
  keyframe index and useful peers (see [playback.md](playback.md)).
- `catalog-cache/` — TMDB, stream-list and subtitle-list answers, gzipped, 48 MiB
  at most (see [player-and-library.md](player-and-library.md)).
