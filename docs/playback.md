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
   The plan is made once per session. The four segments at the opening
   target 2, 4, 4 and 4 seconds, then 6 seconds as keyframes allow. This
   gives the decoder a first frame quickly and keeps the second and third
   appends within reach on a slow connection. Seeking never changes the plan.
4. **Core owns the live file.** Sessions keep the torrent and selected file
   alive, pace conversion from heartbeats, and protect it from cache eviction.
   Closed sessions and failed race candidates release that protection.
5. **Probe and metadata reuse.** A known torrent is reused in rqbit, otherwise
   its saved `.torrent` metadata is loaded from disk. Prefetch and playback
   share probes. Do not re-resolve known magnets from the swarm or serialize
   probe work behind buffer waits.
6. **Resume and fallback.** Intentional seeks persist before async work.
   `raceSessions` chooses the first playable source subject to the quality
   and audio rules below, then closes the rest. If the active source
   fails, continue at the last position. Recover healthy sessions on
   the same source.
7. **Cache deletion.** See [storage.md](storage.md).
8. **Downloaded bar.** Core maps verified pieces to movie time using the
   MP4/MKV index. The player draws the contiguous watchable span from the
   playhead, never the browser's constant-bitrate guess for direct MP4.

A `native` session (Cubo Player, see [cubo-player.md](cubo-player.md))
always plays `Direct`: Core serves the original file and never remuxes or
re-encodes it; the player decodes on the viewing Mac.

## Starting a session

- The watch route starts the player import and the details and season
  queries together. Core discovery shares concurrent probes. Refresh the
  library and update check only when the connection changes.
- On a fresh automatic selection, `raceSessions` starts two candidates
  together. A remembered top-tier release or the file matching a watch
  at least two minutes in can start alone while discovery runs. Use the
  [same choice for Home and title warm-up](sources-and-audio.md#remembering-sources).
  Backups join at two-second intervals when no header or initial segment
  is downloading well. Close the losers once quality and audio allow it.
- A ready HLS playlist can come from a cached probe while the bytes at
  the resume point are missing. When alternatives are available, keep
  racing until Core reports media ready ahead at that position. Free a
  slot after 20 seconds without media at zero throughput, or normally
  after 40 seconds with traffic. A slow opening may straddle two pieces.
  Allow up to 60 seconds in that case only if verified bytes have grown
  since the probe. A lone candidate can usually attach directly.
  Direct play, manual selection and older Cores without a lead measurement
  can attach immediately.
- A single large piece can leave very little playable video after a
  resume. For automatic HLS, estimate the time to verify the next piece
  from `pieceBytes` and the live rate. When that is 8–40 seconds and the
  first media took at least four seconds, allow up to 30 seconds extra
  before starting. Use the observed time per newly verified piece as
  a lower bound when the reported speed briefly spikes. Release as soon
  as the ready lead and elapsed time cover one piece plus three seconds.
  If the estimate rose past 40 seconds during that transfer, allow
  another half-piece interval within the same 30-second cap. Remember
  the previous transfer when the rate drops just before verification.
  A cold resume can also start just two seconds before the end of a
  segment on a faster source. For a measured 2–8 second piece transfer,
  wait only for the uncovered fraction plus 750 ms of conversion margin.
  This requires newly verified bytes and at least a second spent waiting
  for the first media. A completed or idle converter and a cached start
  need no extra buffering.
  A slow probe with no usable speed estimate gets up to 20 seconds to
  establish a rate while there is still no playable media.
  This uses the existing storage window.
- Check a live session on return to a visible tab or a restored page.
  Collapse simultaneous player errors and heartbeat failures into one
  recovery at the last position. A paused viewer must press Play before a
  lost session is restarted. Refresh the connection if Core restarted.
- A ready source in a worse quality tier (`qualityRank`) than a racer
  still running is held for up to 5 s, or 15 s while the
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
- `POST /v1/prefetch` on the title page warms metadata, probe and an
  8 MiB opening, or a range at the resume keyframe (up to 24 MiB).
  For grid-based HLS, start at the keyframe before the grid cell and
  cover its end where possible. A later keyframe inside the same cell
  can leave the converter waiting for pre-roll. Use
  the same `resumeSeconds` calculation as Play (`lib/playhead.ts`). Stop
  warming if Play takes over. Keep peers available for 20 seconds.
- In the final three minutes before the credits, preview transition or
  episode end, a playing, unbuffered viewer can warm the next episode.
  `nextForSession` names the current session. If the current source is
  delivering less than twice its playback rate or the converter is
  blocked or nearly empty, Core returns 204. Two readers can split the
  same bandwidth. This leaves the player free to try again in ten seconds.
  Accept a healthy idle converter or an already converted ending. A 202
  acknowledges an accepted request and suppresses repeats.
  A separate torrent and a second file in a playing pack both get up to
  the first three minutes,
  capped at 96 MiB, or 8 MiB for short or unknown durations. This covers
  recap seeks where possible. The current session protects the next torrent
  for up to five minutes and leaves at least 15 seconds for the handoff
  when closed. Drop the extra file selection in a playing pack when done.
  While selecting that file again, keep any partially received pieces and
  their outstanding requests in sync. Requeueing them as broken erases the
  completion bits for blocks the scheduler already received. Playback can
  then stop at the end of the prefetched opening despite a connected peer.
- Cold magnet resolution asks the swarm and a
  verified HTTPS `.torrent` metadata cache (`itorrents.org`, SHA-1 infohash
  verified) at the same time, never one after the other, keeping any peers
  found meanwhile, and uses a tighter initial `ffprobe` budget (`1M` / `2M`,
  falling back to `5M` / `10M`), while MKV startup indexing (`read_index`)
  skips the 24 MiB tail cluster scan whenever video `Cues` already reach
  within 20 s of container duration (only scanning short-video/long-audio
  releases).
- What a source turned out to be is remembered across restarts next to its
  saved metadata (`source_memory.rs`): the ffprobe result and the keyframe
  index (a torrent's contents never change), and the peers that delivered,
  which are dialled before trackers and the DHT answer. A title on disk
  starts after a restart without probing and without the swarm.
- A closed session pauses its torrent after 15 seconds with no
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
- Each reader normally requests about 16 MiB including urgent pieces.
  Once media has been served and playing heartbeats advance, a single
  reader in a large indexed file can use spare slots for up to 270 s or
  160 MiB from the playhead, whichever comes first. Keep normal demand
  if the reader is already farther ahead. Round to piece boundaries and
  respect file and HTTP range ends. Pauses, jumps, competing readers
  and previews receive no extended demand. Keep the urgent window
  unchanged. See [storage.md](storage.md) for retention and reclamation.
- If a streaming torrent has a reader and loses its last live peer,
  use the initial jittered retry delay for peers that contributed to a
  verified piece within the last 270 seconds. Failed attempts never
  extend this interval. Other peers retain normal exponential backoff.
  Incoming peers are never redialed.
- A piece several peers contributed to that fails its hash blames none of
  them at once: each then downloads pieces alone until one checks out, and
  the bad one is found that way.
- Core listens for incoming peers (TCP + uTP on 48765, falling back to a
  free port) with UPnP. Without a listener, seeders behind NAT never reach
  Core and the same swarm streams far slower than in other clients.
- While a viewer is advancing, Core can suggest `backupAtSeconds` on a
  heartbeat. Require at least 20 seconds without converter output, zero
  download rate, 1–20 seconds of contiguous playable media left and more
  video beyond that. An automatic player can warm one eligible alternative
  per session near that boundary. Keep playing the current source. Warming
  and failover use the same order. Check later candidates first, then
  earlier racers that were cancelled before the winner was chosen.
- `checkStarved` in `watch-screen.tsx` and `lib/starvation.ts` switch only
  **during an active wait**, with an eligible untried alternative. Never
  leave a manual selection for throughput alone. An idle download is
  normal while conversion is paused ahead or Core holds at least a second
  of playable media. Check the session, pause state and wait again after
  the asynchronous status request.
  - Compare MiB/s with the selected file's size divided by duration.
    For a slow source allow a continuous 20 s wait, or 30 s of stalls in
    90 s including at least 3 s in the current wait. Only completed
    mid-playback stalls count toward history. Clear it on seeks and source
    changes. After 40 s without playable media allow failover even if
    other pieces are downloading.
  - When the converter has already spent 20 s blocked, the rate is zero
    and Core confirms less than a second playable, verify a full second
    of actual buffering before switching. Never count idle time alone.
- Core fails a session (`stalled`) after two minutes without converter
  output and less than a second ready. Once media has been served, also
  require two minutes without playhead progress while trying to play.
  Consuming buffered video can take longer than the converter timeout.
  Pausing preserves the session and resuming resets that clock. Since
  hls.js may retry a dead session silently, each heartbeat during a wait
  also checks its phase. A `failed` session recovers like a player error
  at the same position, even for a manual selection.
- UPnP discovery failing with `No route to host (os error 65)` every
  minute usually means macOS is blocking multicast — Local Network
  access off for Cubo (System Settings → Privacy & Security → Local
  Network) — or a VPN owns the route. No port mapping means fewer
  incoming peers.

## Player buffer

Core pipes fragmented MP4 payloads into temporary segment files in 64 KiB
chunks and publishes completed files atomically. Box metadata is bounded
separately. Conversion pauses at 96 seconds or 112 MiB ahead. Keep a target
of 90 seconds behind and 224 MiB overall per remux, allowing for whole
segments and the immediate request and its successors. A pending segment
read takes precedence over a trailing heartbeat, including during seeks.
Releasing a cancelled request must also release its pin.

The browser requests session media with no persistent HTTP caching.
`fitBufferToBitrate` in `lib/session-hls-config.ts` uses the peak rate of
recent fragments to size the hls.js goals. Target up to 32 seconds ahead
and 24 seconds behind, budgeting 56 MiB and 16 MiB respectively. Allow at
least 12 and 5 seconds. Discard disconnected forward ranges after rewinds.
A refused append shrinks the byte budget to cope with decoder limits.

## Decode failures and re-encoding

For non-English titles on browsers without HEVC support, the audio
selector may include one HEVC source for conversion to H.264. Limit
this to 720p or 1080p SDR releases. Try up to two healthy compatible
dub candidates first. With original audio, only add a converter when
no compatible original is available. Prefetch uses the same eligibility
rules. See [audio selection](sources-and-audio.md#original-audio-or-english-dub).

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

`AutoPreview` runs while at least 10% visible in a visible document with
motion enabled. Leaving the viewport releases the media element and
cancels work without another consumer. A 450 ms card hover may warm a
clip. Allow 350 ms for that request to transfer to a visible hero.
Use the [Intersection Observer API](https://developer.mozilla.org/en-US/docs/Web/API/Intersection_Observer_API)
for visibility and [load()](https://developer.mozilla.org/en-US/docs/Web/API/HTMLMediaElement/load)
after removing the video source to release the previous resource.

Ask `POST /v1/preview` with an empty `sources` array first. A hit skips
discovery. A miss returns 204 without starting a session. Then race the
top two high-seeder candidates, including H.264 MKVs, with `skip_index`.
If the title page is already resolving the same magnet, the preview
waits for that handle before attempting a second lookup. Release this
wait before the probe and opening warm-up. Play bypasses the wait.
Core builds a 20-second fast-start MP4 from the daily scene (90–300 s)
and keeps up to eight clips or 64 MiB. Background builds yield to active
playback and other builds. Older Cores can fall back to two direct-play
sources and `previewStart`.

## Caption timing

The authenticated `GET /v1/sessions/{id}/subtitles/{track}` accepts
`positionSeconds`. Core indexes embedded Matroska text tracks and reads
verified pieces only, looking back about 12 seconds and ahead 30 seconds.
A gap in the data ends continuous coverage. The player retries as data
arrives and cancels stale reads on seek. See the Matroska
[subtitle mappings](https://www.matroska.org/technical/subtitles.html)
and [element definitions](https://www.matroska.org/technical/elements.html).
Text uses the file timeline and needs no speech alignment.

External tracks use release hints and FPS information. Exclude explicit
forced or signs-only tracks and mismatched episodes. Even an exact file
match may contain only a few translated signs. For titles at least 20
minutes long, replace tracks with fewer than one cue per minute only
when a same-language alternative has at least five times as many cues,
at least 100 cues and three per minute, and ends between 65% of the
runtime and three minutes past it.

The authenticated
`POST /v1/sessions/{id}/subtitle-sync` compares candidates to buffered
audio from the selected track using voice detection and cross-correlation.
Require at least 24 seconds and five cues. Shifts beyond two seconds need
at least a minute of audio and agreement within 400 ms on both halves.
Avoid persisting unconfirmed estimates. The [player rules](player-and-library.md)
cover preferences, fallback and manual correction.

## What tests do and don't prove

Command-line tests cover ordering and selection; they do not establish real
first-frame latency, browser seek behavior, or actual audio language. Cold
startup still depends on peer availability. A/V sync, playlist mapping, and
segment-cache behavior remain load-bearing. `just soak` runs a real Core
against a local swarm with a virtual player (see `soak_tests.rs`).
`just bench-startup` times the first media response for a single source
on a simulated swarm. `just bench-source-race` also measures competing
sources and the effects of Home prefetch. Both stop before browser decode.

See [playback measurements](playback-measurements.md) for the design
tradeoffs, measured local costs and limitations. `just soak-window` checks
that a long read, concurrent rewinds and a pause preserve byte integrity.
