# Development

## Repo map

- `apps/web` — Vite + React 19 frontend (TanStack Query cache, lazy routes,
  native scrolling). Release Core embeds `dist`.
- `apps/catalog` — Cloudflare Worker that holds `TMDB_API_KEY` and returns
  allowlisted TMDB JSON. Workers.dev is fine; no custom domain required.
- `crates/cubo-engine` / `crates/cubo-cli` — Cubo Core: axum bridge on port
  8765, rqbit torrent engine, session remux pipeline (`remuxer.rs`),
  embedded UI, catalog/stream proxies, exposed as the `cubo` CLI.
- `apps/site` — standalone marketing site (cubo.spheceo.com, Vercel project
  `cubo-site`). Deliberately has NO workspace dependencies so it deploys in
  isolation.
- `packages/core` — shared TypeScript types + TMDB/Torrentio client.
- `packages/ui` — shared presentational components and theme tokens.
- `vendor/librqbit` — rqbit 9.0.1 with Cubo's extensions (piece bitfield,
  streaming order; `CUBO-PATCH.md`). When upgrading rqbit, port them and run `just soak`.

## Core ports

Two fixed slots, chosen by the build — no port scanning:

- **8765** — release builds: the installed CLI and `cubo persist`.
- **8764** — debug builds: `just dev` (`cargo run -p cubo-cli`).

A Core whose slot is taken refuses to start and says which Core already
holds it, so there is never a third Core on a surprise port. The torrent
peer listener follows the same split (48765 / 48764, falling back to a free
port only if another app holds it). The Vite app on :4200 checks 8764 first
and falls back to 8765; it prefers the Core whose `webUrl` is the page
itself (debug builds advertise `http://127.0.0.1:4200`). Pages served by a
Core talk to that Core. Each build clears its own abandoned HLS jobs on
startup. The installed Core uses `sessions/` and development uses
`sessions-dev/`, so starting one preserves playback on the other.

## Task runner

Use [just](https://just.systems) from the repo root (`Justfile`). `just`
lists recipes. `just dev` starts Cubo Core (`cargo run -p cubo-cli -- serve
--no-open`). Bun stays for installs and per-package Vite/tsc scripts.

## Verification

- `just typecheck` and `just build` (or `bun --filter @cubo/web typecheck` /
  `build`)
- `just check` and `just test` in the workspace root
- Web unit tests: `bun test` in `apps/web`
- `just test-cache-ui` builds the web app and checks the cache controls and
  saved default audio language in
  Chrome at desktop and phone sizes. Set `CHROME_BIN` to use a local Chromium
  executable. The test intercepts all requests and runs without a live Core.
- `just test-home-ui` exercises the release banner, time zones, drawer,
  source readiness, Undo, a failed hide and slow catalogue responses
  in Chrome on phone and desktop layouts. It also checks missing and
  broken artwork across browsing, Library and search. The test uses
  `CHROME_BIN` and intercepts all requests.
- `just test-playback-ui` builds the app, generates 720p and 1080p fixtures with
  ffmpeg and plays them in Chrome against a new loopback Core. It needs
  H.264 playback, an ffmpeg build with libx264, and about 2 GiB free
  in `TMPDIR`. Set `CHROME_BIN` for Chromium. Each case has its own
  1 GiB download budget. A local relay controls the seeder's speed.
  The reported download peak excludes converted segments. Use a scratch
  directory on disk for long runs.
  - `just test-playback-ui audio` uses generated fixtures and also needs
    libx265. Chromium measures the decoded tone for each language. It
    checks switches within and across files, pause, position, volume,
    mute, commentary rejection, delayed and missing dubs, HEVC conversion
    and full captions versus signs-only tracks. Run a single case with
    its name from `scripts/playback-audio.mjs`.
  - Run a single case with `just test-playback-ui stale`, `resume`, `return`,
    `restart`, `recovered`, `fallback`, `outage`, `slowdown` or `paced`. The default
    runs all nine. The two longest run for 330 seconds each in real
    time. The paced case limits a 16 MiB piece source to 655 KiB/s to
    catch an interruption immediately after a cold resume.
  - `just test-playback-ui return` closes a working 720p session, adds a
    1080p alternative and opens Home. After the peer grace period, it
    clicks Continue Watching and checks which file Home warmed and Play
    opened. The first 40 seconds run at 210 KiB/s, enough for the original
    file. The test requires a fast first frame and a minute without stalls.
    Use `CUBO_LAB_SECONDS=2710` to reproduce the late resume at 36:34.
  - `just test-playback-ui restart` opens the player directly with a newer
    completion on Core and an older 720p position in the browser. It checks
    that playback starts at zero and the available 1080p release wins.
  - `CUBO_LAB_SECONDS=2650` reproduces a resume around 38:08 with
    longer fixtures. Allow 7 GiB of temporary space for the full set.
    `just test-playback-ui full` separately plays one 44-minute episode
    to the end with a slowdown at 27:50.
  - `CUBO_LAB_OUTAGE_SECONDS=232 just test-playback-ui outage` stops
    the only peer for 232 seconds after 82 seconds of playback. The
    default outage is 140 seconds. The test continues for at least a
    minute after the peer is available again.
  - `just test-playback-ui today` uses two episodes released on the
    current day. It checks a cold resume two seconds before a segment
    boundary at 5000 KiB/s, auto-advance, playback through the start of
    the second episode and cleanup after closing.
  - `just test-playback-ui handoff` resumes a slow two-episode pack
    about six minutes before the end. It checks that Core defers and
    then accepts a next-episode warm-up, the player advances automatically,
    and the next episode plays beyond the prefetched opening.
  - `just test-playback-ui season` plays two full 44-minute H.264 episodes
    in a pack at 2,300 KiB/s. Each episode includes a 140-second outage
    and two slowdowns to 96 KiB/s. It reports the transition time,
    checks both end positions and records dropped frames per episode.
    Allow 95 minutes and 3 GiB of temporary space on disk.
    Both episode transition tests close playback and check the remaining
    download allocation while Core is still running.
- `just bench-startup` measures time to first media for MKV and MP4 on a
  simulated swarm. See `startup_bench.rs` for peer speeds, round trip, piece
  size, bitrate and resume position. Compare runs before and after changing
  session start, the segment plan or rqbit's piece picking.
- `just bench-source-race` tests two competing sources with and without
  Home prefetch, Continue Watching and a Core restart. It needs 1–2 GB
  free in `TMPDIR`. Set `CUBO_BENCH_ONLY=fresh` for just the first race.
  See `source_race_bench.rs` for the simulated peer settings.
- `just soak` — playback soak against a local swarm (slow; run after
  touching sessions, the remuxer, or rqbit)
- `just soak-window` on Unix verifies every byte of a synthetic file larger
  than the streaming window, concurrent seeks and the saved piece map
  after pause. A second test streams 18 small files in a single pack,
  checking shared pieces, allocation and replay after a Core restart.
  Allow 2 GiB free in `TMPDIR` for the pair.
  See [playback measurements](playback-measurements.md)
  for the workloads and how to interpret startup and memory results.

## Debugging production playback

The installed Core logs to `~/.local/share/cubo/logs/` (`cubo.log.<date>`
with timestamps; `boot-service.log` for `cubo persist`). The web app ships
its own events there (`stream_selected`, `session_error`, `source_failed`,
`source_starved`, `playback_stall`, `hls_buffer_error`, …).
`preview_source_selected` records the catalog release, resolved file, and
session when a preview has a source ready for direct play.

Reading a stall:

- `playback_stall` carries Core's state as the stall began. A low
  `core_ready_ahead_seconds` means Core was behind (look for `segment
  request slow or failed` lines around it). A high
  `core_ready_ahead_seconds`, or `core_paused_ahead`, means Core was ahead
  and the problem was in the browser.
- It also carries the player's side: `player_ahead_seconds` buffered
  when the stall began, `buffer_goal_seconds`, `peak_mbps` and
  `refused_appends`. `hls_buffer_error` records each time the browser
  refused media (throttled).
- `playback_startup` records the browser. `playback session closed`
  says why it closed (`no heartbeat`, `page closed`, `source deleted`, …).
  Core also logs whether a source was deleted by the viewer or by cache
  eviction.
- `session source resolved` carries `lookup_ms` (find or add the
  torrent), `select_ms` (file selection, unpause) and `record_ms` (cache
  index write). A reused torrent resolves in milliseconds; a slow step
  says where it waited.
- `async runtime stalled` (`late_ms`) means Core's async workers were
  blocked: every request, session and torrent waited with them.

To reproduce without touching the
real cache, run a dev Core with `HOME` pointed at a scratch directory (it
uses the dev slot, 8764) and copy the relevant
`torrent-meta/<hash>.torrent` files into it.
