# Player UI, progress, and library

## Progress and resume

- Intentional seeks are persisted before the asynchronous seek starts. Keep
  the old-player teardown guards, but never treat an explicit backward seek
  as an accidental rewind. `ProgressWriter` permits one in-flight POST and
  coalesces queued snapshots to the newest, preserving accumulated watch
  time.
- When active playback starts waiting, capture the stopped position
  immediately so a source handoff resumes there. Keep the intended target
  during a seek. A change in `currentTime` alone can occur before the first
  frame at that target. Resume stall accounting once playback restarts.
- Progress sends `progressUpdatedAt` and `progressDeviceId`; Core rejects
  older observations from the same browser. `lastWatchedAt` remains server
  receipt time for library recency. Do not compare observation clocks
  across devices. Legacy clients without these optional fields retain their
  existing behavior.
- An earlier episode only takes a show back from the later one being
  watched after a minute of real playback in one sitting
  (`sessionWatchSeconds`); until then Core saves its playhead but keeps its
  old `lastWatchedAt`, so a stale tab, refresh, or immediate back does not
  rewind the show.
- `POST /v1/library/progress` returns `204 No Content` (not the library
  snapshot) — progress ticks are hot-path.

## Skip windows

- From a show's second episode on, detected intros skip themselves after a
  short countdown on the Skip intro button (Watch intro cancels), once per
  intro window. Episode 1 always plays its intro.
- The player settings' Auto-skip pane holds both automatic skips: "Skip
  intros" and "Play next episode". With the latter off, the credits still
  take over with Next episode, but there is no countdown and nothing
  advances on its own. Both default on and persist locally.
- An episode can finish without a credits marker. On the actual media
  end event, compare the playhead to the full program duration, allowing
  two seconds or 2%, whichever is smaller. Only then mark it complete
  and advance once if auto-play is on, the viewer is active and they
  have not dismissed the prompt. Otherwise leave Next episode available
  when a following episode has aired. An early stream end is not completion.
- Credits must never start while the story is still going: ending early
  skips story, a late prompt only costs seconds of credits. Crowd databases
  time credits on someone else's copy, and IntroDB starts Wayward Pines'
  credits 60–100 s before the Blu-ray rips roll them. Core moves crowd
  credits that land mid-chapter to a short final chapter (10 s–5 min,
  running to the end) starting up to 3 min later
  (`align_credits_to_chapters`), since releases mark the credits with a
  chapter even when they leave it unnamed. The player then moves them past
  English dialogue that runs on from their start (a line within 30 s,
  ignoring lyrics, sound tags and the subtitler's credit;
  `creditsAfterDialogue`). Both only ever move credits later.
- Crowd intros are timed on someone else's copy as well (IntroDB's single
  Wayward Pines submissions sit 8–17 s early in the Blu-ray rips). When the
  file has a chapter about as long as the crowd intro (within 10 s and
  30%) starting within 30 s of it, that chapter is the intro
  (`align_intro_to_chapters`): rips mark the title sequence even when the
  chapter is unnamed.
- TheIntroDB is read through its v4 API (v2/v3 are frozen and being
  removed), addressed by TMDB id with TMDB's own season/episode numbers,
  which v4 resolves server-side, so no `mapping`. Core sends the file's
  probed duration (`duration_ms`) so the release version nearest this cut
  answers. A null `start_ms` means the segment starts at 0.
- Recaps and previews come from Core's sections when it has them, otherwise
  from the English subtitles' narrator lead-ins ("Previously on…", "Coming
  soon on…", `recap-preview.ts`). Skip recap shares the intro skipper.
  Arriving from the previous episode's Next episode (router state
  `continuedEpisode`, cleared from the history entry once read) jumps past
  the recap silently, once, and only when playback starts inside the
  recap (a player reconnecting mid-episode briefly reads 0:00); opening or
  resuming the episode any other way offers Skip recap instead.
- A preview that comes before the credits ends the episode: it gets the
  credits takeover (Next episode countdown, "Watch preview") and marks the
  episode done. With no next episode the preview just plays; only real
  credits take over.
- The Next episode countdown only runs while someone is around: after
  two hours with no input on the page (pointer, keys, wheel, touch, or a
  media-key play), playback pauses at the credits instead of rolling on
  into the next episode (`viewer-activity.ts`). The episode still counts as
  watched there; pressing play resumes the countdown.
- The countdown reads the pointer: a move that closes in on the credits
  buttons eases the fill, more the nearer it gets (linear in closeness),
  capped at 80% speed (`pointer-intent.ts`). Moves away or sideways — a
  viewer hunting for the cursor — don't count, and the ease fades out
  half a second after the pointer stops. It buys a reach for Watch credits
  a beat more time without the fill visibly slowing.
- Reaching the end window means the playhead (or a seek's target) is in
  it. A drag across the bar that has not been let go does not count: it
  would mark the episode done and could run out the countdown.

## Controls

- The top bar reads the title, then "S1 E4 · Episode name" for an episode
  or the release year for a movie.
- Core → Playback saves the default audio language for this browser.
  Playback settings → Audio can switch between the original and English
  where a second track or a likely alternative exists. The active value
  reflects Core's selected dialogue. See [source selection](sources-and-audio.md#original-audio-or-english-dub).
- Non-English audio enables English captions when available, respecting
  a saved caption language and a title's explicit captions-off setting.
  Switching to an English dub uses the viewer's regular caption preference.
- The captions button and the Subtitles settings row only show when the
  title has subtitle tracks.
- Prefer full dialogue in the chosen language from the playing Matroska
  file. Prefer a translation with the original audio and a matching dub
  transcript with dubbed audio. Within each group, prefer regular text
  over hearing-impaired text. Ignore forced,
  signs-only, commentary, disabled and unsupported tracks. The supported
  embedded formats are UTF-8 text, ASS and SSA. A scene without dialogue
  is valid. If the data is unavailable after retries, try another track in
  that language, including delayed external results.
- Merge external matches for the file and the episode, retaining alternatives
  in each language. Rank them by file hash, release group,
  release type and frame rate. Retry alternatives when a download fails
  or contains no usable cues. Keep English and the saved language in the
  menu even when limiting external languages to 18. Turning captions on
  uses the saved language, then English, then the first available track.
- External auto-sync checks up to three candidates against the chosen
  audio. See [playback.md](playback.md) for the confidence rules. Recheck
  on large seeks unless the viewer has made a manual correction. Key saved
  offsets by source, file, audio stream and subtitle track. Keep legacy
  manual corrections and discard legacy automatic estimates. In-file text
  skips automatic sync. The Sync menu supports manual adjustments and reset.
- Show concurrent cues together and keep active long lines across caption
  refreshes. Honour ASS `{\anN}` alignment, replace `\N` with a line
  break and strip overrides and vector drawings. Cancel stale caption
  reads when seeking, changing tracks or leaving the episode.
- The player chrome never fades while a menu is open (settings, the
  Episodes drawer via `menuOpen`); moving over it does not re-arm the
  fade, which resumes once the menu closes.
- Custom UI over native controls: use `ConfirmDialog` and `Dropdown` from
  `apps/web/components` instead of `window.confirm` / `<select>`.
- Show the custom confirmation in the browser's top layer with
  `showModal()`. A portal by itself can appear underneath Core settings.
  Focus starts on Cancel. Escape dismisses just the confirmation. The
  settings panel scrolls below its tabs on short screens.
- No new color tokens without approval; reuse the theme in
  `packages/ui/src/theme.css`.
- New screens speak the existing type and component language rather
  than inventing their own: heroes use `HeroTitle` (bold, colon split),
  the "Kind • detail • detail" line (`text-xl font-semibold` kind),
  white synopsis, `WatchPlayLink` and the `bg-control` circle buttons
  (or reuse `FeaturedHero` outright, with its `kind`); rows use
  `SectionRow`/`MediaRow` headings (`text-3xl font-bold`). No mono
  eyebrows, light-weight display type, tight negative tracking or
  bespoke pill buttons.
- Side drawers (`.drawer-dialog`, `useDrawerDialog`) clip with
  `overflow: clip`, never `overflow-hidden`: `showModal` focuses the first
  control and a hidden-overflow dialog scrolls the off-screen panel into
  view, so a right-side drawer snaps open instead of sliding.
- Native scrolling only — Lenis was removed on purpose; do not reintroduce
  scroll-hijacking.
- Sideways rows use `ScrollRow` (`@cubo/ui`): it scrolls sideways only
  (a bare `overflow-x-auto` also scrolls vertically by whatever pokes out,
  so a trackpad swipe wobbles it), keeps end-of-row swipes from turning
  into browser back/forward, and pages with the fading edge arrows.

## Library and browsing

- On Home, Movies, TV Shows and service pages, require a poster for
  portrait cards and a backdrop for wide cards and banners. Skip missing
  images before applying row limits. If an image fails, exclude that URL
  for the current page visit, fill its slot from the remaining titles
  and omit empty Home rows. Keep the underlying library, saved titles
  and progress intact. An exact title search can return a title without art.
- Back on a service catalogue goes to Home. The player's Back button also
  goes to Home when playback started from a service catalogue.
- Continue Watching (`continueWatchingEntries` in `lib/library.ts`) has
  one card per title, from the last episode touched. An unfinished
  episode resumes. A finished one moves the card on to the next aired
  episode, so a show stays until there is nothing left to watch.
  Finishing the final aired episode of an ended or canceled show
  finishes it, in whatever order it was watched. A caught-up show that
  is still airing (TMDB "Returning Series", "In Production", "Planned",
  or a scheduled next episode) stays with its next air date ("S1 E8 ·
  Airs Thu, Oct 22", or "Caught up"). That card opens the title page.
- The "New episode" pill (frosted dark, white dot) means the season the
  viewer is on got an episode after they finished theirs. Catching up
  on an older season while a later one airs gets no pill. Cards with
  the pill lead the row.
- Air-date labels past tomorrow always carry the date ("Airs Fri, Oct 9"):
  a bare weekday reads as the past when that day already went by this week.
- The Library schedule (`release-schedule.tsx`) covers every TV show in the
  history, not just Continue Watching, built from the cached TMDB details
  and next-episode season queries. Keep it to Week / Month / List views.
- Removing a Continue Watching card hides that title across Home,
  Library and the catalogue pages. The authenticated
  `DELETE /v1/library/continue-watching/{key}` and `PUT` for Undo resolve
  the episode key to a media type and title ID. The older history DELETE
  also hides the title. The flag persists across restarts and a new
  accepted playback session clears it. Keep progress, every episode,
  saved titles, the Library schedule and recommendation history intact.
  Core no longer drops the oldest progress after 500 items.
- Home leaves ordinary resumes in Continue Watching, including the most
  recent one. The card keeps its exact playhead even when an episode
  immediately following it is scheduled today. The release banner uses
  show artwork and only features that next episode, skipping hidden
  shows and episodes already started. Group consecutive episodes from
  the same release. Let the viewer switch shows using arrows, keyboard
  focus or a horizontal swipe. Leave vertical scrolling alone.
- Use Core's IANA time zone from health for both Home and Schedule.
  When the zone is unavailable, fall back to the browser's. Keep bare
  catalogue dates as calendar dates. For broadcasts, fetch at most
  eight public country/day schedules near today from
  [TVmaze](https://www.tvmaze.com/api) and match IMDb ID, season,
  episode and date locally. Require both a real airtime and an offset
  timestamp. Global streaming channels often lack times. Individually
  confirmed provider announcements in `episode-releases.ts` apply only
  to the specified episodes and dates. Never infer a service-wide hour.
- The release clock counts down and then reads "Just released" until
  the first episode has an eligible source. With only a date, use
  "Scheduled today". The ticket and Play appear once a source passes
  the player's existing device and audio filters. Recheck every two
  minutes while visible. The same check lets the Next episode prompt
  offer a same-day successor without waiting for midnight.
- On quiet days, the Home hero rotates among eligible unseen picks
  with the compass label. With no evidence use regular featured titles.
  Rank up to four recently watched titles by recency and progress with
  diminishing returns for long series. Use cached related and similar
  lists, genre overlap, synopsis word stems and vote-weighted ratings.
  Match viewing data locally and exclude every started title. A "Because
  you watched" row only credits titles that contributed to its results.
  A separate "Picked for you" row can surface other matches without
  repeating the first row or the hero. Slow or failed lookups must leave
  the rest of Home usable. No model, embedding database or account is
  required.
- Play previews only in visible heroes when motion is enabled. Stop
  playback and release the video source on scroll-away or tab hide.
  Reuse a daily clip before requesting new sources. See
  [preview behavior](playback.md#previews).
- Pages fade in when the path changes (`.route-enter`, opacity only:
  a transform would trap fixed overlays inside the page). Keep it short
  (200 ms): the page is usually ready before the fade is over.
- Pages open with what is already known, never a skeleton that waits for
  more. A title page shows the card's name, artwork, rating and synopsis
  (`lib/partial-details.ts`) and fills in seasons, runtime and genres; the
  Home and catalog heroes do the same from their lists. Leave room for what
  is still coming so nothing moves. The one exception is a show whose last
  episode was finished: Play means the next one, which only the full
  details name.
- Core answers catalog requests from disk (`catalog_cache.rs`): at once if
  it has an answer, refreshing old ones behind the scenes (after an hour for
  TMDB, five minutes for stream lists) and standing in for a service that is
  slow or down. Titles looked at in the last three days are kept up to date.
  Search terms are never written down. An old answer carries
  `x-cubo-stale: 1`; a title page then asks again after two seconds and
  updates in place, everything else waits for the next visit so nothing
  changes under the viewer (`lib/stale-answers.ts`).
- The player's code and hls.js load while Home or a title page is idle.
- "Your services" are the services the viewer picked, in their order,
  stored locally (`lib/streaming-services.ts`) and managed in the
  Library's "Your services" section (Home's row is only the tiles: no edit
  link, no add tile, no modal). Any service TMDB lists in any country can
  be picked; TMDB ids that share a name are one service (Amazon Prime
  Video is 9 and 119). Until the viewer picks, the tiles are Netflix,
  Apple TV, Disney Plus and Amazon Prime Video. Tiles take the logo's own
  background colour (sampled from its corner) so no colour tokens are
  added per brand.
- Home's row shows the services as last loaded (saved locally) until the
  catalog answers, and keeps them if it fails, so the row never flashes
  in and out with Continue Watching jumping into its place. TMDB's
  `watch/providers` lists come through the catalog Worker: a new TMDB
  path needs the Worker redeployed (`wrangler deploy` in `apps/catalog`)
  as well as Core's allowlist.
- The viewer's country (time zone first, then browser languages, or the
  Library's "Rank by") only orders things: its services list first, and
  a service page's Top 10 ranks by it. It never limits what a catalogue
  shows.
- A service page (`/services/:id`) reads the service's subscription
  catalogue (`with_watch_monetization_types=flatrate`) in the viewer's
  country plus the big ones (US, UK) where the service runs, and merges
  them (`mergeCatalog`): TMDB only filters by service within one country
  per request, and without a country it ignores the filter. A service in
  none of those reads its own leading countries. The services row hides
  when the metadata source has none (Cinemeta).
- A service page is a few grouped rows, not one long grid: Top 10
  (ranked, viewer's country), new (Continue Watching's card: logo over
  the still, date pill), top rated, and two genre rows that only fetch
  as they near the viewport and drop out when empty. Keep it to that;
  the genre menu reaches the rest. Picking a genre narrows the first
  three rows to it and drops the genre rows. The header is one bar of
  the viewer's services' logos: the one on screen lit and named, the
  rest dim until hovered.
- Featured heroes rotate across eligible catalog titles (last decade only),
  using recent history shared across Home, Movies, and TV. Each page holds
  its choice for several hours across refreshes; never revert to always
  taking item zero.
