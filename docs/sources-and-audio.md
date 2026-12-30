# Source selection and audio

## Remembering sources

Successful playback remembers the exact torrent and file per movie or
episode in that browser (`source-affinity.ts`). Home, title details and
Play try that file first when the selected playhead matches its hash and
resumes at least two minutes in (`CROSS_SOURCE_RESUME_MIN`). This reuses
video already verified at the playhead even if a higher resolution has
appeared. The file must still pass the current device, size and audio
checks. Discovery runs in parallel so backups can join if it stalls.

For a restart, a short attempt or progress without a matching source,
only a remembered top-tier (1080p) file gets that head start. Other
remembered files yield to a better quality tier. Seeder-count changes
alone do not switch releases. Failed sources are forgotten and excluded
from further automatic attempts in the same session. An explicit retry
resets that exclusion.

A show's next episode plays from the release its last episode played from
(`preferContinuity`): the same season pack when it carries the episode (its
torrent is already known, often with peers), else the same scene group's
episode ("…-KONTRAST"). Only within the leading quality tier and never onto
a near-dead swarm. An episode's own remembered source still wins.

## Swarm health

Seeder counts are stale tracker scrapes, so among usable swarms they only
break ties. A near-dead one (under 12 seeders) ranks below every usable
source of its quality tier, ahead of pack, size and direct-play preferences
(`weakSwarmRank`): a 4-seeder single episode delivered 0.19 Mbps of the
0.87 it needed while a 54-seeder pack sat lower in the list.

## Eligibility

- Automatic playback and previews exclude positively identified foreign
  dubs, burned-in subtitles, cinema captures, and stereoscopic 3D (SBS/OU)
  encodes, which rank last. Unknown language is still eligible: release
  metadata is heuristic and does not prove the audio track's language. Keep
  direct-play precedence within the established quality tiers.
- Foreign-script titles (Cyrillic, CJK, …) and Russian voice-over studios
  are dubs for other-language originals unless the release says it carries
  the original track. A 🇬🇧 flag beside other flags proves nothing.
- Caption labels such as `CHS&ENG` and `中英双字` identify likely Chinese
  hard subs unless the release explicitly labels them as removable. Explicit
  hard-sub tags such as `HC` and `Hardcoded Subs` take precedence over
  audio-language hints in both original and English-dub mode.
- Audio-described and sign-language releases are never offered, not even in
  the source list (`isAccessibilityRelease`). A bare `AD`, `ASL` or `Signed`
  only counts as a bracketed tag, so titles such as "Ad Astra" stay.
- Automatic playback and previews skip RiffTrax releases and releases marked
  commentary-only, including remembered sources.
  RiffTrax can make its English commentary the default even when it also
  includes the feature soundtrack.

## Original audio or English dub

Play goes straight to the episode or movie. Core → Playback sets the
browser default to Original language (initial setting) or English when
available. A successful manual switch overrides the default for that
movie or series. Changing the default clears those overrides and preserves
the viewer's caption settings. Old answers to the opening prompt no longer
override the default. English originals and titles with unknown original
languages have no separate dub option.

- Watch, Home and next-episode prefetch share the target and source order.
  Exclude clearly conflicting episode numbers in video and subtitle
  metadata, including the actual filename Core selected. A range or an
  unnumbered filename is inconclusive. Preview candidates use the same
  episode check.
- Treat language names, flags and dual-audio labels as hints. English
  subtitle labels alone cannot qualify a file for a dub. Include clean
  originals behind likely English files when opening a title. A manual
  switch only accepts the requested dialogue.
- Send `audioLanguage` and `originalLanguage` with the session. Core
  prefers regular dialogue in the requested language, then the original,
  then the default regular track. It normalizes regional codes and checks
  the start of an audio track's title when the language tag is missing.
  Commentary and audio descriptions cannot satisfy a dialogue request.
  Remux when the chosen audio is not first or another track is marked
  default, so the browser cannot substitute that track.
- Check the audio stream Core actually selected. When the language differs,
  keep racing for the requested dialogue for up to six seconds after an
  acceptable fallback is ready. Prefer a tagged original to an untagged
  fallback. Reject a known third language. Show a notice on fallback and
  keep the saved choice and source affinity intact. An untagged original
  can still play when no dub was requested.
- Playback settings → Audio first tries the current file if both tracks
  are present. Otherwise it looks for another source. Keep the old session
  and heartbeat until the new session confirms the requested track and,
  for HLS with a measured lead, has media at the playhead. Carry over the
  current position, pause, mute and volume. Reselecting the playing language
  cancels a pending switch. On cancellation, failure or a 20-second timeout,
  keep the current session and leave the preference unchanged.
- Caption defaults follow the selected dialogue. See
  [player controls](player-and-library.md#controls) for preferences and
  [caption timing](playback.md#caption-timing) for sync and fallback.

## Limits

Track metadata can be absent or incorrect. Language detection uses tags
and track names and does not analyse the spoken words. Different releases
can also have different edits at the same playback time.
