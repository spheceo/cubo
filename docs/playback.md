# Playback pipeline

Status: **working — do not casually change.** Core-owned playback sessions
(`/v1/sessions`) are the only playback path. The streaming, rendering, and
playback fixes remain load-bearing; do not refactor or replace this path
without a strong reason and maintainer approval.

## Invariants

1. **Direct-play first.** MP4/WebM rank above remux-needing sources within a
   quality tier (`apps/web/lib/stream-select.ts`), except that a near-dead
   swarm ranks below every usable one (see
   [sources-and-audio.md](sources-and-audio.md)). Core decides the mode after
   probing the chosen file.
2. **Remux through hls.js.** Core serves a complete VOD HLS playlist in
   absolute movie time. `video-player.tsx` uses hls.js, including on Safari;
   the player and progress store use full-source absolute seconds.
3. **Seek on the file's own timeline.** MKV keyframes and fMP4 fragments are
   mapped to fixed VOD segments (`mkv_index.rs`, `segment_plan.rs`,
   `remuxer.rs`). Every segment URL always names the same movie interval, so
   seeks and old playlist polls cannot splice different remux jobs together.
   The plan is made once per session. The two segments where the session
   opens aim for 2 s and 4 s instead of the usual 6 s: the first frame waits
   for one whole segment. A seek does not change the plan.
4. **Core owns the live file.** Sessions keep the torrent and selected file
   alive, pace conversion from heartbeats, and protect it from cache eviction.
   Closed sessions and failed race candidates release that protection.
5. **Probe and metadata reuse.** A known torrent is reused in rqbit, otherwise
   its saved `.torrent` metadata is loaded from disk. Prefetch and playback
   share probes. Do not re-resolve known magnets from the swarm or serialize
   probe work behind buffer waits.
6. **Resume and fallback.** Intentional seeks persist before async work.
   `raceSessions` gives the top source a head start, launches backups when it
   is not downloading, plays the first ready one, and closes the rest. A
   failed active source advances down the ranked list at the last position;
   healthy sessions recover on the same source.
7. **Cache deletion.** See [storage.md](storage.md).
8. **Downloaded bar.** Core maps verified pieces to movie time using the
   MP4/MKV index. The player draws the contiguous watchable span from the
   playhead, never the browser's constant-bitrate guess for direct MP4.

A `native` session (Cubo Player, see [cubo-player.md](cubo-player.md))
always plays `Direct`: Core serves the original file and never remuxes or
re-encodes it; the player decodes on the viewing Mac.

## Starting a session

- Session starts race sources (`raceSessions` in `watch-screen.tsx`): the
  top pick runs alone for a few seconds, backups join while nothing is
  visibly downloading, the first ready plays and the rest are closed. Never
  go back to one-at-a-time attempts behind Core's resolve timeout.
- A ready source in a worse quality tier (`qualityRank`) than a racer
  still running is held, not played: up to 8 s, or 20 s while the
  better one is visibly downloading. No backups launch meanwhile. It
  plays when the better racers fail or the wait runs out; a better one
  that becomes ready plays instead. Without this, a small 480p file wins
  against a 1080p that is only slower to probe (`quality_hold` /
  `quality_hold_released` in the logs).
- Core never re-resolves a known source from the swarm: a torrent rqbit
  already manages is reused, otherwise saved metadata
  (`<data>/torrent-meta/<hash>.torrent`) is added from disk. rqbit resolves
  magnet metadata from peers *before* checking what it manages, so passing
  a magnet for a known torrent can hang on a fully downloaded file.
- `POST /v1/prefetch` warms the next episode (last 12 minutes of the
  current one) and the title page's play target: metadata, header, probe.
  Info-page prefetches warm the first seconds of video where playback will
  open (aborting immediately if playback opens that file) and stay live for
  a 20 s grace window (`warm_grace`) before pausing so clicking Play reuses
  live peers and buffered opening pieces. Where playback opens is the
  `resumeSeconds` the web app sends, worked out exactly as the watch screen
  does (`lib/playhead.ts`); keep the two the same, or the warm-up fetches
  the wrong part of the file. Cold magnet resolution asks the swarm and a
  verified HTTPS `.torrent` metadata cache (`itorrents.org`, SHA-1 infohash
  verified) at the same time, never one after the other, keeping any peers
  found meanwhile, and uses a tighter initial `ffprobe` budget (`1M` / `2M`,
  falling back to `5M` / `10M`), while MKV startup indexing (`read_index`)
  skips the 24 MiB tail cluster scan whenever video `Cues` already reach
  within 20 s of container duration (only scanning short-video/long-audio
  releases).
  A torrent that is playing (the next episode of the same season pack)
  cannot be parked, so the prefetched file is dropped from its selection
  instead — after its first three minutes (at most 192 MiB) are read onto
  disk. The player skips the recap on entry, often 60–110 s in, and that
  seek landed on pieces nobody had fetched: auto-next stalled 6–54 s on
  three of five Wayward Pines episodes (2026-10-19).
- What a source turned out to be is remembered across restarts next to its
  saved metadata (`source_memory.rs`): the ffprobe result and the keyframe
  index (a torrent's contents never change), and the peers that delivered,
  which are dialled before trackers and the DHT answer. A title on disk
  starts after a restart without probing and without the swarm.
- A closed session pauses its torrent only after a grace period with no
  live session on it: recovery and audio switches open a replacement on
  the same torrent, and an immediate pause drops every peer. A session
  still resolving counts as live on the torrent its magnet names, and so
  does a prefetch still warming it. Play on a title page closes the
  preview, and the preview's delayed pause used to land while the full
  player's session was still resolving the same torrent: every peer
  dropped and startup took 80 s (It Happened One Night, 2026-11-04).
- A prefetch whose file is the one a session plays (the title page warmed
  what Play opened) does nothing more: no opening warm-up, which would
  only read the same file over a second stream on a slow swarm.

## Swarm

- A stream waiting for pieces must leave rqbit's disk permits available to
  writers. Eight waiting streams used to block every download. The regression
  test is `many_waiting_readers_do_not_starve_the_download`.
- The incoming listener handles each failed handshake and continues to
  process pending connections even when no new peer connects.
- What a stream reads next (8 MiB, at least two pieces) is fetched by every
  peer together, block by block, earliest piece first. rqbit gives each
  whole piece to one peer; with 4 MiB pieces and an ordinary swarm the first
  frame then waits for whichever slow peer drew the first piece (14 s
  instead of 3 s in `just bench-startup`). A block a slow peer still owes is
  asked again from one that would deliver it sooner, at most three copies.
- Each peer gets as many requests as its own measured speed needs, not a
  fixed 2 MiB: a long queue at a slow peer is what a seek or a late block
  then waits behind.
- After those, pieces ahead of an open stream come before pieces behind it.
  A title resumed half-way fetches its second half before the part already
  watched.
- A piece several peers contributed to that fails its hash blames none of
  them at once: each then downloads pieces alone until one checks out, and
  the bad one is found that way.
- Core listens for incoming peers (TCP + uTP on 48765, falling back to a
  free port) with UPnP. Without a listener, seeders behind NAT never reach
  Core and the same swarm streams far slower than in other clients.
- A source alive but too slow is a failure: when the loading overlay has
  been up for 20 s in one go, or 30 s in total over the last 90 s (a
  trickling source stops at every segment and never holds it 20 s), and
  the torrent downloads below the file's own byte rate (size / duration),
  an automatic session fails over to the next ranked source at the same
  position (`checkStarved` in `watch-screen.tsx`, `lib/starvation.ts`). Only
  measured throughput decides, never seeders, and only while an untried
  source remains; a manually picked source is never switched. The one
  exception to throughput: a single stall of 40 s with Core under a
  second ready ahead fails over anyway (`stuckAtPlayhead`). A swarm can
  download elsewhere in the file while the playhead's pieces never come;
  that used to wait out Core's 55 s segment timeout first.
- Core fails a session after two minutes without data (`stalled`), but
  hls.js keeps retrying the segment against the dead session and never
  tells the page. So while the overlay is up, every heartbeat also reads
  the session, and a `failed` phase recovers as a player error would:
  the source is forgotten and the next one plays from the same position,
  whether or not it was picked by hand.
- UPnP discovery failing with `No route to host (os error 65)` every
  minute usually means macOS is blocking multicast — Local Network
  access off for Cubo (System Settings → Privacy & Security → Local
  Network) — or a VPN owns the route. No port mapping means fewer
  incoming peers.

## Player buffer

hls.js budgets its buffer in seconds, but browsers cap a SourceBuffer in
bytes (Chrome: 150 MB of video). At 4K bitrates a fixed 60 s ahead plus
90 s behind overflows the cap. Each refused append makes hls.js halve its
buffer goal, and it never raises it again. After a few, it buffers ~4 s
and the loader flashes at every segment of a fully downloaded file. So
`fitBufferToBitrate` (`lib/session-hls-config.ts`) sizes the goals from
the measured byte rate of recent fragments (90 MB ahead, 30 MB behind). A
refused append shrinks that byte budget instead, and the goal never drops
below 12 s ahead. Don't go back to fixed second-based goals.

## Decode failures and re-encoding

Some files carry video the browser cannot decode although the codec is
supported (Apple's hardware decoder rejects frames in BBC 50 fps WEB-DLs;
interlaced HDTV captures never decode). A decode error (video element
`MEDIA_ERR_DECODE` or a fatal hls.js media error) restarts the same source
with `transcodeVideo`, which Core re-encodes to H.264 (`h264_videotoolbox`
on macOS, libx264 elsewhere). The source stays re-encoded for the rest of
that visit. Failures are counted per source (`decode-fallback.ts`): after
one, the next visit tries the browser's decoder again, since a hardware
decoder busy with another app (a video export) fails once on files that
play fine; after failures on two visits, later visits re-encode at once.
Interlaced sources always re-encode, deinterlaced. Re-encodes use `-force_key_frames source`,
no B-frames, so segments keep the plan. Restarting such a file unchanged
only loops; never treat it as healthy.

The re-encode bitrate follows the source file's own average (size ÷
duration), kept between half and all of a ceiling for its height (8 Mbps
at 1080p). Don't go back to the fixed ceiling: a ~5 Mbps 1080i HDTV
capture became an 8 Mbps stream, which filled a 10 Mbps link to a viewer
on another device, and the player stalled at every segment of a fully
downloaded file (2026-11-06).

Re-encoding is far faster than real time on an idle machine but falls
behind when the encoder is shared (another app exporting video). The file
is then on disk while segments arrive late, so the grey bar runs ahead of
a loader. After 3 s of waiting with the file on disk past the playhead, the
player's loader says it is converting the video
(`reencoding` on `VideoPlayer`).

## Downloaded bar

The player's grey "downloaded" bar comes from Core (heartbeat
`availableRanges`): torrent pieces on disk mapped to movie time through the
file's own index (MP4 sample tables, MKV cues). Don't go back to
`video.buffered` for sessions: for direct MP4s the browser places bytes as
if the bitrate were constant, minutes away from the playhead. The bar draws
only the watchable span from the playhead to the first missing piece
(`lib/download-bar.ts`); raw torrent ranges are islands.

## Previews

`AutoPreview` prefers Core's `POST /v1/preview` clip builder, which races
the top 2 high-seeder sources (including H.264 MKVs via
`rankFastPreviewStreams`) with `skip_index: true` so preview sessions do
not spend seconds scanning MKV Cues, cuts a 20 s `+faststart` MP4 at the
daily early scene (`90–300 s`), and caches clips on disk
(`preview-clips/`, LRU capped at 24 files / 160 MiB) so revisits and
homepage heroes play immediately from `0:00` with no cold seek. The
Homepage hero and hovered title cards (`Link`, 450 ms hover pause) warm
clips proactively with `background: true`, which returns `204` whenever
full playback is active or another preview is already building. Older
Cores fall back to racing the top 2 direct-play sources with
`previewStart`. Do not restore a random seek halfway through a cold
torrent or make a loader animation delay media attachment.

## What tests do and don't prove

Command-line tests cover ordering and selection; they do not establish real
first-frame latency, browser seek behavior, or actual audio language. Cold
startup still depends on peer availability. A/V sync, playlist mapping, and
segment-cache behavior remain load-bearing. `just soak` runs a real Core
against a local swarm with a virtual player (see `soak_tests.rs`).
`just bench-startup` times the first media response for a single source
on a simulated swarm. `just bench-source-race` also measures competing
sources and the effects of Home prefetch. Both stop before browser decode.

## Open work

- **Subtitle timing:** OpenSubtitles release hints (`videoHash`,
  `videoSize`, `filename`) are now translated into the Stremio path segment
  by both Core (`catalog.rs`) and Vercel (`apps/web/api/subtitles.ts`),
  Core reports `videoFps` for FPS-aware ranking and rescaling, and
  `POST /v1/sessions/{id}/subtitle-sync` aligns top candidate subtitle
  tracks against already-buffered local audio (`subtitle_sync.rs`,
  pure-Rust VAD + FFT cross-correlation, zero extra torrent reads).
  Remaining validation: test audio-sync accuracy across noisy action/music
  scenes and consider embedded MKV/MP4 text subtitle extraction as a
  follow-up. Both audio extractors currently use the first audio track.
  Check the selected track, confirm large shifts against a second audio
  window and revisit cached offsets. One 11.9 s sample produced a −107.68 s shift.
