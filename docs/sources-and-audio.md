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
break ties. A near-dead one (under 5 seeders) ranks below every usable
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

Titles not made in English ask once per title, before the first play,
whether to watch the original (with English subtitles, the default) or an
English dub. The prompt only appears when an English-audio source exists
(`lib/audio-choice.ts`).

- While listening to non-English audio, captions default to English where
  available and respect a saved caption language or the title's captions-off
  setting. If none of those languages is available, the viewer can still
  choose from the available tracks.
- The choice drives ranking (dub mode prefers named English audio such as
  "GER-ENG", then 🇬🇧 flags that subtitles don't explain, then unlabelled
  DUAL/MULTI releases) and is sent to Core as `audioLanguage`.
- Core chooses the requested language first. Among matching tracks,
  prefer regular dialogue over commentary and audio description, then
  use the default disposition. When the requested language is absent,
  prefer the default regular track. Subtitle sync follows the selected
  audio stream for both direct and remuxed media.
- In dub mode, a ready file without English is held back while the other
  sources race. It only plays, with a notice, if none of them has English,
  and it is never remembered as that episode's source.
- MP4s whose chosen track is not the first audio track are remuxed.
- The player's settings menu switches audio: the same file restarts when it
  has both tracks (still Cubo's pick, so a starving source can be switched
  away from), otherwise sources are re-ranked and raced from the current
  position.

## Open work

Release names and stream metadata cannot identify every signed video or
described audio track. Original-language mode still needs checking on
files whose tagged audio tracks omit the native language.
