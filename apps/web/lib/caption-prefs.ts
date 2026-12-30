/**
 * Viewer caption preferences, persisted locally so they follow the viewer
 * across titles and sessions: turn captions on for one movie and the next
 * one opens with them on too (same language), switch them off here and they
 * stay off everywhere.
 */

export type CaptionSize = 'small' | 'medium' | 'large';

export type CaptionColor = 'white' | 'yellow' | 'cyan' | 'green';

export const CAPTION_COLORS: { value: CaptionColor; label: string; hex: string }[] = [
  { value: 'white', label: 'White', hex: '#ffffff' },
  { value: 'yellow', label: 'Yellow', hex: '#ffe066' },
  { value: 'cyan', label: 'Cyan', hex: '#66e0ff' },
  { value: 'green', label: 'Green', hex: '#8cf28c' },
];

export interface CaptionPrefs {
  enabled: boolean;
  /** ISO 639-1 language code of the last-picked track, when known. */
  language: string | null;
  size: CaptionSize;
  color: CaptionColor;
}

const STORAGE_KEY = 'cubo.captions.v1';

const DEFAULTS: CaptionPrefs = {
  enabled: false,
  language: null,
  size: 'medium',
  color: 'white',
};

export function loadCaptionPrefs(): CaptionPrefs {
  if (typeof window === 'undefined') return DEFAULTS;
  try {
    const raw = window.localStorage.getItem(STORAGE_KEY);
    if (!raw) return DEFAULTS;
    const parsed = JSON.parse(raw) as Partial<CaptionPrefs>;
    return {
      enabled: parsed.enabled === true,
      language: typeof parsed.language === 'string' ? parsed.language : null,
      size:
        parsed.size === 'small' || parsed.size === 'large' || parsed.size === 'medium'
          ? parsed.size
          : DEFAULTS.size,
      color: CAPTION_COLORS.some((entry) => entry.value === parsed.color)
        ? (parsed.color as CaptionColor)
        : DEFAULTS.color,
    };
  } catch {
    return DEFAULTS;
  }
}

export function saveCaptionPrefs(prefs: CaptionPrefs): void {
  try {
    window.localStorage.setItem(STORAGE_KEY, JSON.stringify(prefs));
  } catch {
    // Private-mode quota errors are fine to ignore; captions just won't stick.
  }
}

/** English subtitle tracks come as `en`, `eng` or a region tag (`en-US`). */
export function isEnglish(language: string): boolean {
  return /^en(g|-|$)/i.test(language);
}

export function captionLanguage(language: string): string {
  // Matroska and external providers use both ISO 639-1 and 639-2.
  if (isEnglish(language)) return 'en';
  try {
    return Intl.getCanonicalLocales(language)[0]?.toLowerCase() ?? language.toLowerCase();
  } catch {
    return language.toLowerCase();
  }
}

type CaptionTrack = { id: string; language: string };

/** For a given language prefer captions written for the dialogue on screen.
 * A full SDH translation beats a transcript of a different soundtrack. */
export function rankEmbeddedCaptions<T extends { language: string; hearingImpaired: boolean; dub?: boolean }>(
  tracks: T[],
  dubLanguage: string | null,
): T[] {
  const priority = (track: T) =>
    Number(Boolean(track.dub) !== (captionLanguage(track.language) === dubLanguage)) * 2
    + Number(track.hearingImpaired);
  return [...tracks].sort((a, b) => priority(a) - priority(b));
}

function matchingTrack(tracks: CaptionTrack[], language: string | null): CaptionTrack | undefined {
  const wanted = language ? captionLanguage(language) : null;
  return tracks.find((track) => captionLanguage(track.language) === wanted)
    ?? tracks.find((track) => isEnglish(track.language));
}

/** Picks the track a saved preference points at: the viewer's own language
 *  first, then English, wherever either sits in the list, then anything. */
export function preferredSubtitleId(tracks: CaptionTrack[], prefs: CaptionPrefs): string | null {
  if (!prefs.enabled) return null;
  return (matchingTrack(tracks, prefs.language) ?? tracks[0])?.id ?? null;
}

/** Auto-enable captions with original-language audio when the viewer's
 *  preferred language or English is available. */
export function defaultSubtitleId(
  tracks: CaptionTrack[],
  prefs: CaptionPrefs,
  foreignAudio: boolean,
  captionsOff: boolean,
): string | null {
  if (!foreignAudio) return preferredSubtitleId(tracks, prefs);
  if (captionsOff) return null;
  return matchingTrack(tracks, prefs.enabled ? prefs.language : null)?.id ?? null;
}
