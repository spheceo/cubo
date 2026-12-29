# Playback measurements and design

Measured on Linux on 2026-12-29. The comparison starts at `daf44ee`.
These are local experiments with synthetic video, an isolated Core and
a loopback seeder. Public provider latency and swarm availability vary.

## What drove the changes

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

## Design choices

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

## Results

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

## Repeating the checks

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
