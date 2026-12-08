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

    // Strip voice/ styling tags and leftover ASS overrides (`{\an8}`, `\N`
    // from subtitles converted out of .ass); keep the text and its line breaks.
    // `\anN` placement is kept on the cue so the overlay can honour it.
    const body = lines.slice(timingIndex + 1).join('\n');
    const align = assAlignment(body);
    const text = body
      .replace(/<[^>]+>/g, '')
      .replace(/\{\\[^}]*\}/g, '')
      .replace(/\\N/g, '\n')
      .trim();
    if (!text) continue;

    const cue: SubtitleCue = { start, end, text: decodeEntities(text) };
    if (align !== undefined && align !== 2) cue.align = align;
    cues.push(cue);
  }

  cues.sort((a, b) => a.start - b.start || b.end - a.end);
  return cues;
}

/** Returns the cue covering `time`, or null between cues. */
export function findActiveCue(cues: SubtitleCue[], time: number): SubtitleCue | null {
  let low = 0;
  let high = cues.length - 1;
  while (low <= high) {
    const middle = (low + high) >> 1;
    const cue = cues[middle];
    if (cue.end <= time) low = middle + 1;
    else if (cue.start > time) high = middle - 1;
    else return cue;
  }
  return null;
}

const SUBTITLER_CREDIT = /subtitles by|synced by|opensubtitles|addic7ed|subscene|www\.|\.com|\.org/i;

export function isNonSpeechCue(text: string): boolean {
  if (text.includes('♪') || text.includes('♫')) return true;
  if (/^\s*[\[(][^\]\)]+[\])]\s*$/.test(text)) return true;
  return text.split('\n').some((line) => SUBTITLER_CREDIT.test(line));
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
  if (cached) return cached;

  const load = fetch(src)
    .then((response) => {
      if (!response.ok) throw new Error(`HTTP ${response.status}`);
      return response.text();
    })
    .then((text) => {
      const cues = parseSubtitleCues(text);
      if (cues.length === 0) {
        console.warn('[cubo] subtitle track parsed to zero cues:', src, text.slice(0, 80));
      }
      return cues;
    })
    .catch((error) => {
      console.warn('[cubo] subtitle track failed to load:', src, error);
      cueCache.delete(src);
      return [] as SubtitleCue[];
    });
  cueCache.set(src, load);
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
