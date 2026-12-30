/**
 * Playback and prefetch use the same device default. An explicit change
 * in the player applies to just that movie or series until the viewer
 * changes the default again.
 */
import type { MediaType } from '@cubo/core';
import type { AudioTarget } from './stream-select';
import type { PlaybackSessionStatus, SessionAudioTrack } from './local-engine';

export type AudioChoice = 'original' | 'dub';

/** The dub on offer. Cubo's audience is English-speaking. */
export const DUB_LANGUAGE = 'en';

/** Core normally returns two-letter codes. Accept older cached probes and
 * regional tags without treating an untagged track as a verified dub. */
export function audioCode(tag: string | null | undefined): string | null {
  const code = tag?.trim().toLowerCase().split(/[-_]/)[0];
  if (!code || ['und', 'mul', 'zxx'].includes(code)) return null;
  if (code === 'english') return DUB_LANGUAGE;
  try {
    return Intl.getCanonicalLocales(code)[0]?.toLowerCase() ?? null;
  } catch {
    return null;
  }
}

export function hasDialogue(tracks: SessionAudioTrack[], wanted: string | null): boolean {
  return wanted != null && tracks.some((track) => !track.auxiliary && audioCode(track.language) === wanted);
}

/** Only the track mapped by Core tells us what the viewer will hear. */
export function sessionDialogue(
  { audioTracks = [], audioIndex }: Pick<PlaybackSessionStatus, 'audioTracks' | 'audioIndex'>,
  target: AudioTarget,
) {
  const selected = audioIndex == null && audioTracks.length === 1
    ? audioTracks[0]
    : audioTracks.find((track) => track.index === audioIndex);
  const language = audioCode(selected?.language);
  const wanted = sessionAudioLanguage(target);
  const dubbing = target !== null && typeof target === 'object';
  const original = dubbing ? target.original : target;
  const matches = !selected?.auxiliary && (wanted == null || language === wanted);
  // Keep untagged originals playable. A known third language or commentary
  // is never a substitute for either option.
  const acceptable = !selected?.auxiliary && (
    matches || !language || language === original || language === DUB_LANGUAGE
  );
  const fallback = !matches && (dubbing || language != null || !!selected?.auxiliary);
  return { language, matches, acceptable, fallback };
}

const STORAGE_KEY = 'cubo.audio.v1';
const DEFAULT_KEY = 'cubo.audio.default.v1';
const MAX_TITLES = 200;

interface SavedChoice {
  /** Ignore the old mandatory prompt's `choice`. Keep caption preferences. */
  override?: AudioChoice;
  /** The viewer switched subtitles off while listening to the original. */
  captionsOff?: boolean;
}

function titleKey(mediaType: MediaType, mediaId: number): string {
  return `${mediaType}:${mediaId}`;
}

function readAll(): Record<string, SavedChoice> {
  try {
    const parsed = JSON.parse(localStorage.getItem(STORAGE_KEY) ?? '{}');
    return parsed && typeof parsed === 'object' && !Array.isArray(parsed) ? parsed : {};
  } catch {
    return {};
  }
}

function writeEntry(key: string, entry: SavedChoice): void {
  try {
    const saved = readAll();
    delete saved[key];
    saved[key] = entry;
    const entries = Object.entries(saved).slice(-MAX_TITLES);
    localStorage.setItem(STORAGE_KEY, JSON.stringify(Object.fromEntries(entries)));
  } catch {
    // Playback must work when persistence is unavailable.
  }
}

/** Whether a title can be offered an English dub at all. */
export function offersDub(originalLanguage: string | null): boolean {
  const language = audioCode(originalLanguage);
  return language != null && language !== DUB_LANGUAGE;
}

export function loadDefaultAudioChoice(): AudioChoice {
  try {
    return localStorage.getItem(DEFAULT_KEY) === 'dub' ? 'dub' : 'original';
  } catch {
    return 'original';
  }
}

export function saveDefaultAudioChoice(choice: AudioChoice): boolean {
  if (loadDefaultAudioChoice() === choice) return true;
  try {
    const saved = readAll();
    for (const [key, entry] of Object.entries(saved)) {
      if (entry?.captionsOff) saved[key] = { captionsOff: true };
      else delete saved[key];
    }
    localStorage.setItem(STORAGE_KEY, JSON.stringify(saved));
    localStorage.setItem(DEFAULT_KEY, choice);
    return true;
  } catch {
    return false;
  }
}

export function loadAudioChoice(mediaType: MediaType, mediaId: number): AudioChoice {
  const override = readAll()[titleKey(mediaType, mediaId)]?.override;
  return override === 'original' || override === 'dub' ? override : loadDefaultAudioChoice();
}

export function saveAudioChoice(mediaType: MediaType, mediaId: number, choice: AudioChoice): void {
  const key = titleKey(mediaType, mediaId);
  writeEntry(key, { ...readAll()[key], override: choice });
}

export function loadCaptionsOff(mediaType: MediaType, mediaId: number): boolean {
  return readAll()[titleKey(mediaType, mediaId)]?.captionsOff === true;
}

export function saveCaptionsOff(mediaType: MediaType, mediaId: number, off: boolean): void {
  const key = titleKey(mediaType, mediaId);
  const current = readAll()[key];
  if ((current?.captionsOff === true) === off) return;
  writeEntry(key, { ...current, captionsOff: off });
}

/** What source ranking and Core should aim for. */
export function audioTargetFor(choice: AudioChoice | null, originalLanguage: string | null): AudioTarget {
  const original = audioCode(originalLanguage);
  if (choice === 'dub' && original && original !== DUB_LANGUAGE) {
    return { dub: DUB_LANGUAGE, original };
  }
  return original;
}

/** The track language Core should play (ISO 639-1), if any. */
export function sessionAudioLanguage(target: AudioTarget): string | null {
  if (target !== null && typeof target === 'object') return target.dub;
  return target;
}

/** Stored choice resolved to a target, for callers outside the player. */
export function savedAudioTarget(
  mediaType: MediaType,
  mediaId: number,
  originalLanguage: string | null,
): AudioTarget {
  return audioTargetFor(loadAudioChoice(mediaType, mediaId), originalLanguage);
}

/** English display name for an ISO 639-1 code ("de" → "German"). */
export function languageName(code: string | null | undefined): string | null {
  if (!code) return null;
  try {
    const name = new Intl.DisplayNames(['en'], { type: 'language' }).of(code);
    return name && name.toLowerCase() !== code.toLowerCase() ? name : null;
  } catch {
    return null;
  }
}
