# Playback measurements and design

## Playback continuity after v0.0.49

Compared the release (`ef37fcb`) with the working changes on Linux on
2026-12-29 and 2026-12-30. All comparisons used separate stores, a 1 GiB download
setting, generated video and locally rate-limited peers. The release
and revised builds used the same test infrastructure. These tests
exercise Core, the real piece scheduler, ffmpeg and the built player.
They cannot predict the speed or availability of a public swarm.

The [individual test runs](playback-runs-2026-12.csv) include the
release, intermediate builds used to evaluate each change and the
local build with the final slow-source adjustment. A sample is a
limited section of a video. A blank field is unmeasured or inapplicable.
If a session failed before playback resumed, the wait has no end time.
The download column includes temporary slots. The combined column
adds converted segments at the same instant.

### Why a playing episode stopped

In the reported session, a cached probe said the first source was ready
in 13 ms, but the source had no playable segment at 38:08. A replacement
needed another 33.8 seconds after the playlist was ready. The picture
then advanced 50.5 seconds in about 51 seconds without a new stall.
The player still counted that startup delay against the source and
switched away when the download went idle.

Delaying the first segment by 33.8 seconds reproduced the false switch
with 35.9 seconds buffered in Chromium and 96.4 seconds ready in Core.
The revised player kept its source through the subsequent minute of
playback. It now requires an active wait and checks the playable lead.
Core keeps future pieces in the existing download window while the viewer
is advancing. It can suggest warming one alternative as the lead runs out.

### Measurements

| Workload | v0.0.49 | Revised |
| --- | ---: | ---: |
| Playback reached in a pair of 44:10 episodes with interruptions | 14:18, error | 88:20, finished |
| Time to start the next episode in that pair | Never reached | 0.42 s |
| Buffering after starting at 38:08 on the slow HEVC source | 14.70 s | 0 s |
| First frame in that same test | 99.74 s | 101.34 s |
| Buffering on reopening that HEVC pack with a 16 s outage | 13.20 s | 0 s |
| First frame on reopening that HEVC pack | 2.84 s | 2.91 s |
| First frame with a cached but unusable source and a good backup | 23.62 s | 5.42 s |
| First frame on reopening an MP4 at 38:08 with a 16 s outage | 30.43 s | 1.22 s |
| Buffering during one 44:10 episode with a late slowdown | 16.38 s | 0 s |
| Wait when the playing source stopped delivering permanently | 24.99 s | 2.24 s |
| Next episode, time to fetch the segment covering 1:32 | 4.98 s | 0.17 s |
| 24-episode pack, peak download storage | 1,145 MiB | 384 MiB |
| Same pack, 23 seconds after closing | 937–953 MiB | 192 MiB |

- The HEVC rows are medians of three WebKit runs per build. The
  underlying measurements and slow-source tradeoff are below.
- The two Chromium startup rows are medians of three runs per build from
  navigation to Chromium's video frame callback. Each pair ran
  concurrently with separate stores and local peers. The first used an
  MP4 with a cached opening at 10 KiB/s and an alternative at 6,000 KiB/s.
  First frames ranged from 23.30–24.08 s and 5.41–5.96 s respectively.
  The second played an H.264/E-AC-3 MP4 with 4 MiB pieces, closed it,
  waited for scratch reclamation and reopened it. The revised build
  kept 80 MiB including headers and the index, up from 48 MiB.
  The release took 21.48–30.74 s and the revision took 0.95–3.76 s.
  All three revised runs played for another 52 seconds without a wait.
- In the full Chromium run, a 1080p H.264 source with 16 MiB pieces
  dropped from 4,400 to 96 KiB/s at 27:50 for 170 seconds. The release
  buffered at 30:24. Both reached 44:10 and each peaked at 216.2 MiB of
  downloads and 330.5 MiB including converted video. First frames took
  6.63 s and 6.91 s. Chromium reported 43 and 38 dropped frames out of
  63,589. Peak resident memory of the test process (Core and local seeder)
  was 35.1 and 35.0 MiB. This excludes ffmpeg, browser and OS file cache.
  There is no evidence of a material RAM improvement here.
- A separate Chromium run cut the only peer off completely from 12:00
  to 14:20. It finished the entire episode without a buffering event.
  The browser did drop 167 frames while other workloads were running.
  The permanent full-length test also finished with zero buffering events
  on a separately generated fixture, with 97 dropped frames. A buffering
  event and a dropped frame measure different failures. Another repeat
  stopped on the test assertion after waits of 180 ms and 473 ms around
  15:53 and 15:58, before the scheduled slowdown. This occurred under
  concurrent load. That run did not record browser and Core lead at the
  wait, so its cause is uncertain. Two replays of that interval on a
  fresh fixture from 14:52 through 17:44 passed both positions without waiting.
  One had a 232 ms wait at 16:34. At that wait the player reported
  37.7 s buffered, 96.6 s ready in Core and no refused buffer appends
  or converter restarts. This wait occurred with ample data available.
  A subsequent full run finished in Chromium with one 113 ms wait at
  5:29, with 39.3 s buffered, and 217 dropped frames out of 63,589.
  It recorded no wait during the network slowdown. A final run of
  `just test-playback-ui full` on a quieter machine started in 6.57 s
  and reached 44:10 with zero waits and zero dropped frames out of
  63,589. It peaked at 217.5 MiB of downloads. The browser check fails
  on a reported stall or an unexpected wait of at least 250 ms.
- In a seven-minute H.264 comparison, both builds started from 8:20
  in 10.8 s. At 82 s the only peer went offline for 232 s. The release
  stopped at 12:00 and failed the session 30 s later. The revised build
  completed the test twice without a wait or dropped frame. Peak downloads
  were 189.7 MiB on the release before failure and 216.2 MiB on the
  revision. The corresponding peaks including converted segments were
  303.9 and 330.5 MiB. A prototype using 144 MiB of the window for
  upcoming video ran dry at 13:20. The revision can use up to 160 MiB
  and keeps the same 192 MiB scratch file limit.
- With a 288-second outage in another run, the revised player had
  enough data for 274 seconds. It then waited 30.35 s, including
  reconnecting and verifying the next piece. It resumed at 14:16
  on its own and played another 104 seconds. Peak downloads stayed at
  216.2 MiB. This is a measured limit for one bitrate and peer schedule.
- For direct MP4, a 105-second outage after 82 s of playback caused
  a 3.10 s wait on the release and none during the outage on the
  revision. Both had a brief wait in the first second of playback,
  73 ms and 106 ms respectively. Both peaked at 200 MiB on disk.
- In the permanent failure test the primary was cut off 18 seconds into
  playback. Both builds played the remaining footage until about 1:44.
  The revised player switched within 0.01 seconds of the stopped position.
  The 2.24 seconds measures the visible interruption in one comparison.
  Preparing an alternative uses some extra bandwidth and storage.
- The next-episode measurement used a 107-file pack with two videos
  and padding. The selected file started 13,097,334 bytes into a 16 MiB
  piece. Core remuxed a 44:10 HEVC/AAC file from 38:08 to its end. A
  32-second client buffer fed a software decoder. After 85 seconds the
  seeder slowed from 3,600 to 96 KiB/s for 165 seconds. The old prefetch
  timed out. On the revision it yielded until the connection recovered
  and fetched 96 MiB. The next opening took 0.16 s and 0.19 s respectively.
  The 1:32 times are request latencies after the opening, excluding
  browser decode. Both builds produced identical media for all three
  ranges, including all 8,708 decoded frames of the first episode's tail.
- The season test rapidly requested the opening and final segments of
  24 generated 640-second episodes in one pack with 16 MiB pieces. The
  released build exceeded its eviction target by episode 21. New writes
  now share one allowance across the pack. Repeating the 16 MiB test
  on the final build reproduced the peaks of 1,144.9 and 384.0 MiB.
  The release held 952.9 MiB at both 23 and 28 seconds after closing,
  compared with 192 MiB in the revision. A run with 4 MiB pieces and
  mid-episode stops also peaked at 384 MiB and settled at 192 MiB.
  These are allocation measurements, including open scratch files and
  excluding remux output. They do not represent 24 complete viewings.

The download setting is an eviction target. Existing downloads, concurrent
streams, unusually large pieces and separate converted media can take more
space. Once the per-source allowance is spent, a return to an older
episode can require new downloads. See [storage](storage.md).

### Slow sources and episode transitions

The HEVC fixture matched the reported episode's duration, approximate
file size, 10-bit video, audio codec, piece size, file number and offset
within the pack. It was generated locally. The original video and peers
were not used. The built player ran in WebKitGTK 2.54.3 on Linux for
HEVC and Chromium 159 for H.264. In WebKit, time to first decoded video
uses `loadeddata` with a positive frame count and includes launching the
test window. Within each playback, time spent waiting ends at `playing`.
For autoplay, the gap between the two episodes is measured separately.

The closest reproduction started at **38:07.976** with a remembered
MP4 that had a cached opening and then delivered only 30 KiB/s. The
HEVC alternative in the 107-file pack delivered 655 KiB/s until the
end. Each run used a fresh store with the same primed MP4 opening.
All six reached 44:10. On the release, every run stopped at 38:19 and
again at 38:43. On the revision, none waited after the first frame.
Both peaked at 256 MiB of downloads. Different amounts of converted
video brought the simultaneous peaks to 343.3–343.5 MiB on the release
and 343.5–344.2 MiB on the revision.

| Build | First frame in each run (s) | Total mid-playback wait in each run (s) |
| --- | --- | --- |
| v0.0.49 | 99.735, 101.570, 99.342 | 14.698, 14.415, 14.697 |
| Revised | 103.099, 101.335, 98.792 | 0, 0, 0 |

To test reopening this same HEVC source, each Core first served media
from 37:38, received a playhead update at 38:08 and had 88.9 s of
converted video ready. After closing, the test waited for scratch
and converted media to be reclaimed, then opened the player with all
peer data blocked for 16 seconds and limited to 655 KiB/s thereafter.
The release retained 80 MiB and the revision retained 96 MiB, one
additional piece. All three pairs reached 44:10. The release paused
at 38:43 for 16.47, 11.82 and 13.20 seconds respectively. The revised
player had no waits. Peak downloads remained 256 MiB on both, with
simultaneous totals including converted media of 354.2 and 361.3 MiB.

At 3,600 KiB/s, both WebKit builds started from 38:08 in about 17.5 s.
During the same 165-second slowdown used for the decoder test, Core had
about 6 s ready on the release and 55 s on the revision 246 s into
playback. The browser waited 152 ms on the release and never waited on
the revision. Both reached the end.

In a separate real-time WebKit run from the beginning, the only peer
stopped from 12:00 to 14:20 and sent 96 KiB/s from 27:50 to 30:40 and
39:33 to 42:18. The revision finished the HEVC episode, advanced
automatically in 0.80 s and played the next 124 s of H.264. WebKit
reported zero mid-playback waits and zero dropped frames. First video
took 16.84 s. Peak allocated download space was 264.4 MiB, or 378.7 MiB
including converted segments at the same instant.

### Two complete episodes on one peer

At 2,300 KiB/s, the WebKit test played the HEVC episode and let Cubo
advance to an H.264 episode in the same pack. The first episode used
the three interruptions above. The second had a blackout from 6:10
to 8:30 and slowdowns to 96 KiB/s from 17:40 to 20:30 and 34:20 to 37:00.
Each build had its own store and peer. Times start at the first decoded
video of episode two and at the first `playing` event of episode three.

The release stopped at **14:18** in the first episode. The connection
reopened at 14:20, but the session failed. The test ended after four
minutes without progress. An initial revision, running at the same
time with 144 MiB of the window for upcoming pieces, reached both end
events without a wait. First video took 26.35 s on the release and
26.39 s on the revision. The transition took 0.77 s. WebKit reported
23 dropped frames across the two episodes. Peak downloads were 264.4 MiB,
or 378.8 MiB including converted media.

With the 160 MiB reserve and bounded peer retries, another run finished
both episodes without waiting. It took 26.07 s to start and 0.56 s to
advance. WebKit reported 17 dropped frames and storage peaked at the
same 264.4 MiB of downloads and 378.8 MiB combined.

A 23-second sample after closing still showed 264.4 MiB in both runs.
The handoff grace lasts 15 seconds and the cleanup sweep runs every
10 seconds. Three separate cycles of opening, seeking through both
episodes and closing on the same running Core released all 192 MiB of
temporary space after 21.03, 23.26 and 23.05 seconds respectively.
Both measured allocation and the cache API showed 72.4 MiB remaining.

On the final local build, WebKit reached both end events without a
mid-playback wait or a dropped frame. It reported 63,508 frames and
63,584 frames respectively. The first frame took 24.19 s, including
opening the test window. Autoplay took 0.42 s. Downloads peaked at
264.4 MiB and the peak including converted media was 378.8 MiB.
This time the 23-second sample after closing measured 72.4 MiB of
downloads and no remaining converted video.

The independent Chromium season test used the same H.264 fixture
under two episode names, with the same six network interruptions.
It completed both 44:10 episodes without a mid-playback wait. First
video took 15.03 s, the transition took 0.22 s and the download peak
was 258.6 MiB. Chromium reported 119 dropped frames in the first
episode and zero in the second, out of 63,589 frames each. This run
measured download allocation through Core's cache API. It did not
measure the converted segments.

### Very slow links

At 655 KiB/s, one verified 16 MiB piece takes about 25 s. The resume
point can leave only 11 playable seconds in the first one. Waiting for
some of the next piece **before starting** can avoid an interruption
shortly afterwards. A single-source Chromium test started in 73.08 s,
then stopped for 14.25 s on the release. The revised player started
in 88.41 s and played the next 110 s without a wait. This deliberately
trades some cold-start time for continuity on slow links.

The episode transition exposed two independent failures. A next-episode
probe could occupy the only peer for long enough to stall playback.
Also, a file that was deselected after warming and immediately selected
again could lose the record of received blocks while the scheduler still
considered them delivered. That left playback stuck at 48 s in one test.
The regression test in the vendored piece tracker reproduces the failure
with two blocks, including a selection change during verification.

The repeatable Chromium handoff test uses two 640-second H.264 files
and a 655 KiB/s peer. In the last run Core deferred the next opening
ten times, then accepted it once. The next episode started in 0.33 s
and played for 113 s. Neither episode recorded a wait or dropped frame.
Download allocation peaked at 240.8 MiB and fell to 106.1 MiB within
19.6 seconds after closing the player. The test keeps Core running for
this measurement.

Resuming at 40:39, v0.0.49 started in 107.06 s and then waited five
times for a total of 46.79 s. The revised player started in 111.25 s
with no wait through the end and the first 125 s of the next episode.
The gap between episodes was 0.96 s on the release and 3.49 s in this
run. At 40:57 only 3.6 s were playable in the first verified piece.
A 20 s cap on the extra startup buffer still caused a 1.10 s wait.
Allowing up to 30 s and retaining the measured piece timing through
brief rate changes eliminated that wait at 40:57 and at 41:22.

At 40:36 a dip just before verification exposed a further 15 s stall.
To reproduce it, a local relay delivered 655 KiB/s except for two
intervals at 325 KiB/s, between 45 and 46.5 MiB transferred and again
between 81 and 91 MiB. The release started in 112.17 s and stopped
for 53.86 s. With the extra margin for uneven delivery, startup took
131.87 s and playback had no interruptions through the following
124 s of the next episode. Autoplay took 2.24 s and 1.79 s respectively.
The revised player spent 19.70 s longer preparing to play in this case.
This was a cold seek through very large pieces on a link only slightly
faster than the average playback rate.

Two accelerated Core soaks (12×) each fetched 458 media units across
five playbacks, including HEVC, direct MP4, seeks and cache pressure.
Neither had a fetch error. Each had one wait, 42 ms and 41 ms
respectively. The season storage check read
and compared every byte across 18 files with shared boundaries. It
peaked at 384.03 MiB including allocation rounding, released scratch,
and used 220.03 MiB after reopening a retired episode on a new Core.

The fMP4 fixture test compared the output bytes of a seek to 38:08
against ffmpeg's output with and without its optional final `mfra`
seek index. It verified 30,731,933 bytes for HEVC and 34,787,030 for
H.264 each way. Earlier the test counted the seek index as lost media.
The revised test checks every emitted byte and accepts only one complete
trailing index. Truncated media, an incomplete index, an extra box and
a second index all failed the check.

### Repeating the continuity checks

Use `just test-playback-ui` for the seven browser scenarios. Set
`CUBO_LAB_SECONDS=2650` for the longer resume fixtures and
`CUBO_LAB_OUTAGE_SECONDS=232` for the longer interruption. Use
`just test-playback-ui full` for a separate real-time episode,
`just test-playback-ui handoff` for automatic advancement in one pack,
`just test-playback-ui season` for the two full episodes and six
interruptions in Chromium with H.264, and `just soak-window` for
byte comparisons across window rollover, episode
boundaries and a Core restart. The custom HEVC and 24-episode runs above
are separate experiments. See [development](development.md) for prerequisites.

## Earlier storage and startup work

Measured on Linux on 2026-12-29. The comparison starts at `daf44ee`.
These are local experiments with synthetic video, an isolated Core and
a loopback seeder. Public provider latency and swarm availability vary.

### What drove the changes

The installed build's 27 daily logs from December 3–29 contained 17
playback stalls, 15 source starvation events and 22 session errors. Of
the latter, 15 involved a missing session. Events can overlap. Three
large files accounted for about 8 GiB of the 9.1 GiB download directory.
The logs predate this work and some fixes already on main. They identify
failure modes without establishing how often the current build hits them.

Of 85 subtitle alignment attempts, 41 were skipped, 35 found no confident
match and nine found a match. An 11.9-second sample produced a shift of
−107.68 seconds. This motivated using the file's own caption timestamps
when possible and requiring more evidence for large external offsets.

### Design choices

- **Keep Core sessions and the source clock.** The same indexed timeline
  serves seeks, direct playback, HLS, progress, alternate audio and
  captions. Moving torrent and decoding work into each tab would duplicate
  work and lose the shared probe and resume caches.
- **Move the limit into the reader.** Trimming a full download later
  leaves peak storage proportional to movie size. A RAM ring would charge
  the working set to Core. A temporary file per torrent gives concurrent
  readers a shared set of verified pieces with automatic cleanup. Keep
  the opening, index and resume pieces durable. An old rewind can require
  fetching data again. This deliberately trades offline coverage for
  lower storage during playback.
- **Warm likely transitions.** A visible preview checks for a local clip
  first. A title visit gets a small opening. The last minutes of playback
  can warm a larger next-episode range for a recap seek. This avoids
  competing with the current picture for the entire episode.
- **Keep one conversion path.** Stream media payloads to disk as they
  arrive, pace conversion with the playhead and adapt the browser buffer
  to bitrate. A browser-only cap still leaves the converter and swarm
  free to run ahead.
- **Read captions from verified pieces.** An indexed lookup skips video
  payloads and uses no extra peer requests. A separate whole-file subtitle
  extraction pass would read ahead of the viewer. Bitmap, compressed and
  unsupported tracks still need an external provider. A forced-only track
  cannot substitute for full dialogue.

### Results

| Local workload | Before | Revised |
| --- | ---: | ---: |
| Watch route first contentful paint | 408 ms | 124 ms |
| Watch route first decoded frame | 902 ms | 618 ms |
| MP4 title visit, downloads after 12 s | 422.55 MiB | 8.00 MiB |
| MP4 session ready after that visit | 28 ms | 28 ms |
| HLS seek sequence, peak Core RSS | 175.24 MiB | 32.87 MiB |
| Same sequence, peak downloads plus converted segments | 727.60 MiB | 343.69 MiB |

The route rows isolate the web change. They are medians of three fresh
Chromium navigations with the same Core, local catalog responses and a
16,000 KiB/s seeder. Paint measures the watch page. The decoded frame
uses the video frame callback. The resource rows use a 40,000 KiB/s
seeder, separate processes and ten-minute 6 Mbps fixtures. After a
13-second pause, the HLS client requested segments 1, 8, 16, 23, 35,
44, 57, 67 and 78 at roughly one-second intervals. Sample Linux VmRSS
and allocated blocks about every 80 ms. Count anonymous scratch files
through the open descriptors and take the peak of the simultaneous sum.
Core RSS excludes the browser, ffmpeg, the seeder and filesystem cache.
The disk volume was tmpfs. Measuring physical drive speed and total
system RAM would require a separate test.

Additional checks covered the following cases.

- In a separate Home test, the viewer scrolled away from a running
  preview, opened a different title and pressed Play either immediately
  or after its preview started. Four runs at 16,000 KiB/s took 449–479 ms
  from click to decoded frame. Only one playback session opened per click.
  The title and preview had previously raced duplicate metadata lookups.
- At 1,100 KiB/s, a cold ten-minute Chromium play took 3.13 s to show the
  first frame. It finished with zero post-start waits, zero dropped frames
  and the expected dialogue in all 1,074 samples away from cue boundaries.
  A shorter opening sequence had stalled at 8.3 s. The browser renderer
  still used roughly 320 MiB of anonymous proportional memory in steady
  playback. Decoding remains a significant cost.
- Three two-minute episodes played in sequence at normal speed on a
  450 KiB/s seeder. The two transitions took 233 ms and 335 ms from
  the end event to the next decoded frame. There were no mid-playback
  waits or dropped frames, and all 842 sampled captions matched. Another
  test stopped the seeder after warming a separate torrent
  and verified that its opening played from disk. A 20-second preview
  took 2.30 s to build at 8,000 KiB/s. A cached clip lookup took 0.6 ms,
  excluding media transfer and decode.
- Streaming and comparing every byte of a 2.06 GiB MP4 plus a 30 MiB
  distant rewind peaked at 235.72 MiB of download storage and left
  43.72 MiB after closing and waiting 26 s. Every persisted piece
  matched the original. Killing a separate test Core during a read
  reclaimed all 192 MiB of scratch and left only verified opening data.
- After browsing 48 small sources and waiting 32 seconds, capping idle
  handles reduced the number of open media, metadata and bitfield files
  from 144 to 18. The oldest title reopened offline.
- Comparing embedded cue start and end times with ffprobe on three complete
  local Matroska files matched all 231 sampled cues to the millisecond.
  Partial files were tested separately. A request stops at an unverified
  gap and picks up the next verified cluster when the viewer reaches it.
  In one partial file, the initial windows ended before four later cues.
  Sampling again at the following clusters matched all 34 cues in range.
  No dialogue text or media identifiers are needed for the comparison.

### Repeating the checks

Use a scratch directory with room for generated fixtures, ffmpeg and
ffprobe on PATH. Run from the workspace root.

```sh
just bench-startup
CUBO_BENCH_RUNS=1 just bench-source-race
just soak-window
CUBO_SOAK_SPEED=25 just soak
```

The startup benchmark measures the first media response before browser
decode. With its default six simulated peers, 90 ms round trips and
4 MiB pieces, a cold MKV measured 2.15 s before and 2.13 s on the final
run. Resuming cold at five minutes was 5.06 s on both. The revised
build reopened a warm MKV in 0.13 s. Cold peer discovery and distant
seeks remain important limits.

The Unix window test checks the bytes during rollover, concurrent seeks
and the durable bitfield after pause. The accelerated playback soak covers
a season pack, HEVC, direct MP4, seeks and cache pressure. The final 25×
run fetched 458 units without a fetch error. It recorded one 41 ms wait
after a seek. The browser measurements above were separate local
experiments. The ignored
`soak_tests::browser_lab` harness launches a loopback Core for synthetic
fixtures. See [development](development.md) for the other checks and
[storage](storage.md) for the limits and exceptions.
