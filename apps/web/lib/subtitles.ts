/**
 * Subtitle cue parsing and lookup. External subtitle files are timed against
 * the original source file. Core's VOD playlists use the same absolute movie
 * timeline, so callers look cues up against video.currentTime.
 */

export type SubtitleCue = {
  start: number;
  end: number;
  text: string;
  /** ASS `\anN` placement, numpad layout: 1–3 bottom, 4–6 middle, 7–9 top;
   *  left, centre, right within each row. Absent means bottom centre. */
  align?: number;
};

/** The last `\anN` override wins, as in libass. */
function assAlignment(text: string): number | undefined {
  let align: number | undefined;
  for (const block of text.matchAll(/\{\\[^}]*\}/g)) {
    for (const match of block[0].matchAll(/\\an([1-9])/g)) align = Number(match[1]);
  }
  return align;
}

const ENTITIES: Record<string, string> = {
  '&amp;': '&',
  '&lt;': '<',
  '&gt;': '>',
  '&quot;': '"',
  '&apos;': "'",
  '&#39;': "'",
  '&nbsp;': ' ',
};

function decodeEntities(value: string): string {
  return value.replace(/&(?:amp|lt|gt|quot|apos|#39|nbsp);/g, (entity) => ENTITIES[entity] ?? entity);
}

function timestampSeconds(stamp: string): number {
  const parts = stamp.trim().replace(',', '.').split(':');
  if (parts.length > 3 || parts.length < 2) return Number.NaN;
  const seconds = Number(parts.pop());
  const minutes = Number(parts.pop());
  const hours = parts.length > 0 ? Number(parts[0]) : 0;
  if (!Number.isFinite(seconds) || !Number.isFinite(minutes) || !Number.isFinite(hours)) {
    return Number.NaN;
  }
  return hours * 3600 + minutes * 60 + seconds;
}

/** Parses WebVTT (the proxy converts SRT timestamps to VTT form). */
export function parseSubtitleCues(source: string): SubtitleCue[] {
  const normalized = source
    .replace(/^\uFEFF/, '')
    .replaceAll('\r\n', '\n')
    .replaceAll('\r', '\n');
  const cues: SubtitleCue[] = [];

  for (const block of normalized.split(/\n{2,}/)) {
    const lines = block.split('\n');
    const timingIndex = lines.findIndex((line) => line.includes('-->'));
    if (timingIndex === -1) continue;

    const [rawStart, rawEnd] = lines[timingIndex].split('-->');
    if (!rawEnd) continue;
    const start = timestampSeconds(rawStart);
    const end = timestampSeconds(rawEnd.trim().split(/\s+/)[0] ?? '');
    if (!Number.isFinite(start) || !Number.isFinite(end) || end <= start) continue;

    const cue = cleanSubtitleCue({ start, end, text: lines.slice(timingIndex + 1).join('\n') });
    if (cue) cues.push(cue);
  }

  cues.sort((a, b) => a.start - b.start || b.end - a.end);
  return cues;
}

/** Decode embedded text and external VTT identically. Render only plain
 *  text and the optional ASS position, never provider-supplied markup. */
export function cleanSubtitleCue({ start, end, text: body }: SubtitleCue): SubtitleCue | null {
  if (!Number.isFinite(start) || !Number.isFinite(end) || end <= start || typeof body !== 'string') return null;
  const align = assAlignment(body);
  // ASS vector drawings are coordinate lists, not dialogue. A line can
  // switch back to normal text after a drawing.
  let drawing = false;
  const dialogue = body.includes('\\p') ? body.split(/(\{\\[^}]*\})/g).filter((part) => {
    if (part.startsWith('{\\')) {
      for (const match of part.matchAll(/\\p(\d+)/g)) drawing = Number(match[1]) > 0;
      return false;
    }
    return !drawing;
  }).join('') : body;
  const text = dialogue
    .replace(/<[^>]+>/g, '')
    .replace(/\{\\[^}]*\}/g, '')
    .replace(/\\[Nn]/g, '\n')
    .replace(/\\h/g, ' ')
    .trim();
  if (!text) return null;
  const cue: SubtitleCue = { start, end, text: decodeEntities(text) };
  if (align !== undefined && align !== 2) cue.align = align;
  return cue;
}

/** Choose one external file per language. A known-good audio match
 *  survives provider reordering. A hash match beats an automatic estimate,
 *  while the viewer's own selection or adjustment takes precedence. */
export function pickReleaseTrack<T extends { id: string; hashMatch?: boolean }>(
  ranked: T[],
  failed: ReadonlySet<string>,
  explicit: string | null | undefined,
  timing: (track: T) => { trackId: string; at: number; manual?: boolean } | undefined,
): T | undefined {
  const available = ranked.filter((track) => !failed.has(track.id));
  const cached = available.flatMap((track) => {
    const saved = timing(track);
    return saved?.trackId === track.id ? [{ track, saved }] : [];
  }).sort((a, b) => b.saved.at - a.saved.at);
  return available.find((track) => track.id === explicit)
    ?? cached.find((entry) => entry.saved.manual)?.track
    ?? available.find((track) => track.hashMatch)
    ?? cached[0]?.track
    ?? available[0];
}

/** Cue starts are sorted, ends need not be. A long sign can span several
 *  lines of dialogue. Cache the rendered rows until the next boundary so
 *  checking on every frame doesn't create garbage or re-render the player. */
export function cueLookup(cues: SubtitleCue[]): (time: number) => SubtitleCue[] {
  const lastEnd = new Float64Array(cues.length);
  for (let i = 0; i < cues.length; i++) {
    lastEnd[i] = Math.max(cues[i].end, i ? lastEnd[i - 1] : -Infinity);
  }
  let from = Infinity;
  let until = -Infinity;
  let visible: SubtitleCue[] = [];
  return (time) => {
    if (time >= from && time < until) return visible;
    let low = 0;
    let high = cues.length;
    while (low < high) {
      const mid = (low + high) >>> 1;
      if (cues[mid].start <= time) low = mid + 1;
      else high = mid;
    }
    from = time;
    until = cues[low]?.start ?? Infinity;
    const positions = new Map<number, SubtitleCue>();
    for (let i = low - 1; i >= 0 && lastEnd[i] > time; i--) {
      const cue = cues[i];
      if (cue.end <= time) continue;
      until = Math.min(until, cue.end);
      const at = cue.align ?? 2;
      const later = positions.get(at);
      if (!later || later.text !== cue.text) {
        positions.set(at, later ? { ...cue, text: cue.text + '\n' + later.text } : cue);
      }
    }
    visible = [...positions.values()];
    return visible;
  };
}

const SUBTITLER_CREDIT = /subtitles by|synced by|opensubtitles|addic7ed|subscene|www\.|\.com|\.org/i;

export function isNonSpeechCue(text: string): boolean {
  if (text.includes('♪') || text.includes('♫')) return true;
  if (/^\s*[\[(][^\]\)]+[\])]\s*$/.test(text)) return true;
  return text.split('\n').some((line) => SUBTITLER_CREDIT.test(line));
}

/** Unlabelled signs-only files can match the release exactly. Only replace
 * a sparse track if there is a convincing full-length alternative in the
 * same language. A quiet film without that evidence keeps its captions. */
export function sparseCaptions(count: number, duration: number): boolean {
  return duration >= 20 * 60 && count < duration / 60;
}

export function fullCaptionAlternatives<T extends { cues: { end: number }[] }>(tracks: T[], duration: number): T[] {
  if (!tracks.some(({ cues }) => sparseCaptions(cues.length, duration))) return tracks;
  const full = tracks.find(({ cues }) => {
    const end = cues.at(-1)?.end ?? 0;
    return cues.length >= Math.max(100, duration / 20) && end >= duration * 0.65 && end <= duration + 180;
  });
  if (!full) return tracks;
  return tracks.filter(({ cues }) => !sparseCaptions(cues.length, duration) || cues.length * 5 > full.cues.length);
}

function validFps(fps: number | null | undefined): fps is number {
  return typeof fps === 'number' && Number.isFinite(fps) && fps > 0;
}

export function rescaleSubtitleCues(
  cues: SubtitleCue[],
  subtitleFps: number | null | undefined,
  videoFps: number | null | undefined,
): SubtitleCue[] {
  if (!validFps(subtitleFps) || !validFps(videoFps)) return cues;
  if (Math.abs(subtitleFps - videoFps) / videoFps < 0.0005) return cues;
  const ratio = subtitleFps / videoFps;
  if (ratio < 0.9 || ratio > 1.1) return cues;
  return cues.map((cue) => ({ ...cue, start: cue.start * ratio, end: cue.end * ratio }));
}

const cueCache = new Map<string, Promise<SubtitleCue[]>>();

/** Fetches and parses a subtitle track once per session; failures are not
 *  cached so a transient proxy error can be retried on reselection. */
export function loadSubtitleCues(src: string): Promise<SubtitleCue[]> {
  const cached = cueCache.get(src);
  if (cached) {
    cueCache.delete(src);
    cueCache.set(src, cached);
    return cached;
  }

  const load: Promise<SubtitleCue[]> = fetch(src)
    .then((response) => {
      if (!response.ok) throw new Error(`HTTP ${response.status}`);
      return response.text();
    })
    .then(parseSubtitleCues)
    .catch(() => [] as SubtitleCue[])
    .then((cues) => {
      if (!cues.length && cueCache.get(src) === load) cueCache.delete(src);
      return cues;
    });
  cueCache.set(src, load);
  if (cueCache.size > 8) cueCache.delete(cueCache.keys().next().value!);
  return load;
}

// ---------------------------------------------------------------------------
// Release matching. A subtitle is timed on one release: an HDTV capture
// carries the broadcast's cuts and lead-in, a Blu-ray or web release the
// master's. The provider lists tracks by title id in its own order, so the
// first English track is often timed on some other release and runs
// seconds behind (or drifts). Tracks are ranked against the playing file.

type ReleaseSource = 'bluray' | 'web' | 'hdtv' | 'dvd';

export type ReleaseTraits = { group: string | null; source: ReleaseSource | null };

const SOURCE_PATTERNS: [ReleaseSource, RegExp][] = [
  ['bluray', /\b(blu-?ray|bdrip|brrip|bdremux|bd25|bd50|remux)\b/],
  ['web', /\b(web-?dl|web-?rip|webrip|web|amzn|nf|dsnp|hmax|atvp|hulu|pcok|pmtp)\b/],
  ['hdtv', /\b(hdtv|pdtv|sdtv|dsr|tvrip|hdtvrip)\b/],
  ['dvd', /\b(dvdrip|dvdr|dvd)\b/],
];

/** The group and source a release name declares, e.g.
 *  "Show.S02E01.720p.BluRay.x264-DEMAND.mkv" → DEMAND, bluray. */
export function releaseTraits(name: string | null | undefined): ReleaseTraits {
  if (!name) return { group: null, source: null };
  const base = (name.split(/[\\/]/).pop() ?? name)
    .replace(/\.(mkv|mp4|m4v|avi|ts|srt|vtt|ass|ssa|sub)$/i, '')
    .replace(/(\s*\[[^\]]*\])+$/, '')
    .trim();
  const lower = base.toLowerCase().replace(/[._ ]+/g, ' ');
  const source = SOURCE_PATTERNS.find(([, pattern]) => pattern.test(lower))?.[0] ?? null;
  const tail = /-([a-z0-9]+)$/i.exec(base)?.[1] ?? null;
  // "WEB-DL" at the end is a source, not a group.
  const group = tail && !/^(dl|rip)$/i.test(tail) ? tail.toLowerCase() : null;
  return { group, source };
}

function releaseScore(
  track: { release?: string; hashMatch?: boolean; fps?: number },
  playing: ReleaseTraits,
  videoFps?: number | null,
): number {
  let score = track.hashMatch ? 1000 : 0;
  if (!track.hashMatch) {
    const traits = releaseTraits(track.release);
    if (playing.group && traits.group === playing.group) score += 100;
    if (playing.source && traits.source) {
      if (traits.source === playing.source) score += 30;
      // Web releases and Blu-rays usually share the master's timing; an
      // HDTV capture or a DVD does not.
      else if (
        (traits.source === 'web' && playing.source === 'bluray') ||
        (traits.source === 'bluray' && playing.source === 'web')
      ) {
        score += 15;
      }
    }
  }
  if (validFps(videoFps) && validFps(track.fps)) {
    const difference = Math.abs(track.fps - videoFps);
    if (difference < 0.15) score += 20;
    else if (difference > 0.5) score -= 25;
  }
  return score;
}

/** Orders tracks best match first for the playing release (`releases`:
 *  its file name, then the torrent's name, which fills in what the file
 *  name leaves out). Ties keep the provider's order. */
export function rankSubtitleTracks<
  T extends { release?: string; hashMatch?: boolean; fps?: number },
>(
  tracks: T[],
  releases: (string | null | undefined)[],
  videoFps?: number | null,
): T[] {
  const playing = releases.reduce<ReleaseTraits>(
    (merged, name) => {
      const traits = releaseTraits(name);
      return { group: merged.group ?? traits.group, source: merged.source ?? traits.source };
    },
    { group: null, source: null },
  );
  return tracks
    .map((track, index) => ({ track, index, score: releaseScore(track, playing, videoFps) }))
    .sort((a, b) => b.score - a.score || a.index - b.index)
    .map((entry) => entry.track);
}
