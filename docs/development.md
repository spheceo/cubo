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
- `just test-cache-ui` builds the web app and checks the cache controls in
  Chrome at desktop and phone sizes. Set `CHROME_BIN` to use a local Chromium
  executable. The test intercepts all requests and runs without a live Core.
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
  after pause. See [playback measurements](playback-measurements.md)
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
