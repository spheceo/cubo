# Handoff: startup speed, unwanted releases, subtitle sync

Work in progress as of 2026-12-22, on branch `wip/startup-and-sources`.
Delete this file when the work is done.

## What was asked

1. Never play sign-language or audio-described versions. Only native English
   or the title's native language, with subtitles on top.
2. Subtitle sync is sometimes perfect and sometimes far off. Find out why and
   make it better.
3. Make click-to-picture extremely quick on fresh videos and quicker still on
   recently watched ones, usually watched over Tailscale. Give numbers.

## Done on this branch

- **Release filter** (`apps/web/lib/stream-select.ts`, `stream-cache.ts`):
  `isAccessibilityRelease` drops audio-described and signed releases from
  automatic playback, previews, prefetch, remembered sources and the source
  list. It matches the bad releases found in the production logs. Unit tested.
- **rqbit reader deadlock** (`vendor/librqbit/src/torrent_state/streaming.rs`):
  each open stream held one of 8 permits that writing a received chunk also
  needs, so 8 waiting readers stopped every download. Test
  `many_waiting_readers_do_not_starve_the_download`: hung past 20 s before,
  1.3 s after.
- **rqbit listener** (`vendor/librqbit/src/session.rs`, `task_listener`): one
  failed incoming handshake left the others unanswered, and could end the
  listener.
- **Startup benchmark** (`crates/cubo-engine/src/startup_bench.rs`,
  `just bench-startup`): a real Core, 8 slow peers at 180 ms, 4 MiB pieces and
  a two-source race.

### Checked, and not

- Before any change: 161 web tests and 146 Rust tests passed (5 more are ignored by
  default).
- After: web tests and typecheck pass; the new Rust test and the benchmark
  pass.
- Not run since the rqbit changes: the full `just test`, and `just soak`.

## Numbers so far

Production logs, click to first frame: fresh starts mostly 12-50 s; good
resumes 0.14-0.85 s, but many resumes took 7-70 s.

Benchmark with both rqbit fixes, 3 runs, median to first media segment:

| Scenario | Session ready | First media |
| --- | --- | --- |
| Fresh title | 4.6 s | 14.7 s |
| Fresh, while Home warms three others | 7.9 s | 14.7 s |
| Continue Watching, resume point not on disk | 0.1 s | 17.9 s |
| Back 20 s after leaving | 0.1 s | 0.6 s |
| After a Core restart | 0.1 s | 0.3 s |

**There is no valid "before" column yet.** The baseline run was stopped. To
make one, put back only the original `streaming.rs`
(`git show d05f071:vendor/librqbit/src/torrent_state/streaming.rs`), keep the
listener fix (the benchmark's seeder needs it), run, then restore the file.

## Next: startup

The gap is between "ready" and the first media segment, so start there.

1. **Warm the resume point.** `prefetchTitle` (`source-prefetch.ts`) does not
   send the position and `warm_prefix` (`session.rs`) always warms the first
   8 MiB. Send `resumeSeconds` from Continue Watching and the title page, and
   warm the bytes there through the keyframe byte map.
2. **Ask for the playhead's bytes at once** when a session opens, beside the
   probe, so peers do not start on pieces from the front of the file.
3. **Look at ffmpeg's open cost** in `remuxer.rs` (`-probesize 5M`,
   `-analyzeduration 10M`): likely extra pieces before the first segment.
   Suspected from the code, not measured.
4. **Fetch the piece a stream is blocked on from several peers.** rqbit gives a
   whole piece to one peer, so one slow peer sets the wait
   (`piece_tracker.rs`, `acquire_piece`).
5. Smaller: treat "torrent is already live" as success when unpausing in
   `resolve`; persist the probe/index cache across restarts; check that
   trackers survive re-adding from saved metadata; report real first-media
   time (`firstMediaMs` is always null in the client's startup event).

## Next: tracks inside a file

`transcode.rs` picks the first audio track in the wanted language, reading only
`language` and `default`. Read the track title and the `visual_impaired`,
`descriptions`, `hearing_impaired` and `comment` dispositions too, and skip
described and commentary tracks. In original-language mode the web app also
does not reject a file whose tagged tracks lack the native language
(`hasAudio` in `watch-screen.tsx` is only checked for dubs).

A signed video whose release name says nothing cannot be detected this way.

## Next: subtitle sync

Causes found by reading the code and logs; nothing changed yet.

- `align_candidates` accepts 10 s of audio against a search of up to 120 s
  either way. Production accepted a -107.68 s shift from 11.9 s of audio.
- The web app caches each result for good (`cubo.subsync.v1`), so a wrong
  shift stays.
- Both extractors use `-map 0:a:0`, not the session's chosen audio track.

Plan: require more audio, confirm large shifts with a second separate window,
detect drift, use the chosen track, and bump the cache key. Best of all, use
the file's embedded text subtitles directly or as the timing reference; many
WEB-DL MKVs carry them. Measure against files with embedded English subtitles
as ground truth.

## Traps

- **Run the benchmark off a stalled disk.** On the development machine btrfs
  had 1 MiB unallocated at 95% full and buffered writes blocked for seconds,
  which looked exactly like a Core deadlock. Check `/proc/pressure/io` and set
  `TMPDIR` to a RAM-backed folder (about 1-2 GB needed). A stalled disk under
  Cubo's cache would slow production startup too; how much is unmeasured.
- mise has no default Bun, Rust or just there. Export `MISE_BUN_VERSION=1.4.5`,
  `MISE_RUST_VERSION=1.100.1` and `MISE_JUST_VERSION=1.59.0`.
- For faster release builds set `CARGO_PROFILE_RELEASE_LTO=off`.
- The benchmark prints one `BENCH {json}` line per scenario and run.
- `CUBO_BENCH_ONLY=fresh` runs just the first scenario.

## Before merging

Run `just test` and `just soak`, fold the lasting rules into `playback.md`,
`sources-and-audio.md` and `player-and-library.md`, and delete this file. No
release has been tagged and the installed Cubo has not been updated.
