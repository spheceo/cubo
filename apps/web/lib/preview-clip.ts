import type { MediaDetails, MediaType } from '@cubo/core';
import {
  buildMagnet,
  requestPreviewClip,
  type LocalEngineConnection,
} from './local-engine';
import { queryClient, tmdbQueries } from './queries';
import { fetchStreams } from './stream-cache';
import { rankFastPreviewStreams } from './stream-select';

/** Preview randomness is stable for the day: the first visit picks a spot
 *  (and an episode, for shows), every later visit that day reuses it, and
 *  the choice is dropped at midnight so tomorrow feels fresh again. */
export interface DailyPreviewChoice {
  day: string;
  season?: number;
  episode?: number;
  /** Position of the chosen start within the eligible span, 0..1. */
  fraction: number;
}

export function todayStamp(): string {
  return new Date().toISOString().slice(0, 10);
}

const PREVIEW_CHOICE_KEY = 'cubo.preview.v1';

export function loadDailyChoice(key: string): DailyPreviewChoice | null {
  try {
    const all = JSON.parse(window.localStorage.getItem(PREVIEW_CHOICE_KEY) ?? '{}') as Record<
      string,
      DailyPreviewChoice
    >;
    const entry = all[key];
    if (!entry || entry.day !== todayStamp()) return null;
    if (typeof entry.fraction !== 'number' || Number.isNaN(entry.fraction)) return null;
    return entry;
  } catch {
    return null;
  }
}

export function saveDailyChoice(key: string, choice: DailyPreviewChoice): void {
  try {
    const all = JSON.parse(window.localStorage.getItem(PREVIEW_CHOICE_KEY) ?? '{}') as Record<
      string,
      DailyPreviewChoice
    >;
    const today = todayStamp();
    for (const existing of Object.keys(all)) {
      if (all[existing].day !== today) delete all[existing];
    }
    all[key] = choice;
    window.localStorage.setItem(PREVIEW_CHOICE_KEY, JSON.stringify(all));
  } catch {
    // Persistence is best-effort; randomize again next time instead.
  }
}

export function choosePreviewEpisode(
  item: MediaDetails,
  key: string,
): { season: number; episode: number } | null {
  const eligibleSeasons = item.seasons.filter((season) => season.episodeCount > 1);
  if (eligibleSeasons.length === 0) return null;

  const saved = loadDailyChoice(key);
  if (saved?.season != null && saved.episode != null) {
    const known = eligibleSeasons.find((season) => season.seasonNumber === saved.season);
    if (known && saved.episode >= 1 && saved.episode <= known.episodeCount) {
      return { season: saved.season, episode: saved.episode };
    }
  }

  const season = eligibleSeasons[Math.floor(Math.random() * eligibleSeasons.length)];
  const firstHalfEnd = Math.min(
    season.episodeCount - 1,
    Math.max(1, Math.ceil(season.episodeCount / 2)),
  );

  return {
    season: season.seasonNumber,
    episode: 1 + Math.floor(Math.random() * firstHalfEnd),
  };
}

export interface DailyPreviewPlan {
  choiceKey: string;
  target: { season: number; episode: number } | null;
  fraction: number;
  mediaKey: string;
  cacheKey: string;
}

/** Deterministic daily preview target shared by AutoPreview and background
 *  hover/homepage warm-ups so both hit the exact same Core cache key. */
export function resolveDailyPreview(item: MediaDetails): DailyPreviewPlan | null {
  if (!item.imdbId) return null;
  const choiceKey = `${item.mediaType}:${item.id}`;
  const target = item.mediaType === 'tv' ? choosePreviewEpisode(item, choiceKey) : null;
  if (item.mediaType === 'tv' && !target) return null;

  let choice = loadDailyChoice(choiceKey);
  if (!choice) {
    choice = {
      day: todayStamp(),
      ...(target ?? {}),
      fraction: Math.random(),
    };
    saveDailyChoice(choiceKey, choice);
  } else if (target && (choice.season !== target.season || choice.episode !== target.episode)) {
    choice = { ...choice, season: target.season, episode: target.episode };
    saveDailyChoice(choiceKey, choice);
  }

  const mediaKey = target ? `${choiceKey}:${target.season}:${target.episode}` : choiceKey;
  const cacheKey = `${item.mediaType}-${item.id}${target ? `-s${target.season}e${target.episode}` : ''}-${todayStamp()}`;
  return {
    choiceKey,
    target,
    fraction: choice.fraction,
    mediaKey,
    cacheKey,
  };
}

const warmedKeys = new Set<string>();
const TITLE_HREF_RE = /^\/(movie|tv)\/(\d+)(?:\/)?$/;

/** Quietly asks Core to build and cache a title's daily preview clip in the
 *  background (for card hover and idle homepage hero warming). Core drops the
 *  request immediately if playback or another preview build is active. */
export async function warmPreviewClip(
  connection: LocalEngineConnection | null,
  item: MediaDetails | null | undefined,
): Promise<void> {
  if (!connection?.sessions || !item?.imdbId) return;
  if (typeof window !== 'undefined' && window.matchMedia('(prefers-reduced-motion: reduce)').matches) {
    return;
  }
  const plan = resolveDailyPreview(item);
  if (!plan || warmedKeys.has(plan.cacheKey)) return;
  warmedKeys.add(plan.cacheKey);

  try {
    const streams = await fetchStreams(
      item.mediaType,
      item.imdbId,
      plan.target?.season,
      plan.target?.episode,
    );
    const episodeHint = plan.target
      ? { season: plan.target.season, episode: plan.target.episode }
      : null;
    const sources = rankFastPreviewStreams(streams, item.originalLanguage, episodeHint)
      .slice(0, 2)
      .map((source) => ({
        magnet: buildMagnet(source),
        fileIndex: source.fileIdx ?? null,
      }));
    if (sources.length === 0) {
      warmedKeys.delete(plan.cacheKey);
      return;
    }
    const result = await requestPreviewClip(connection, {
      cacheKey: plan.cacheKey,
      mediaKey: plan.mediaKey,
      title: item.title,
      fraction: plan.fraction,
      background: true,
      sources,
    });
    // If Core was busy with another warm-up or active playback, allow a later
    // hover or visit to warm this key instead of permanently suppressing it.
    if (!result) warmedKeys.delete(plan.cacheKey);
  } catch {
    warmedKeys.delete(plan.cacheKey);
  }
}

/** Warms the daily preview clip for a hovered `/movie/:id` or `/tv/:id` link. */
export function warmPreviewForHref(
  connection: LocalEngineConnection | null,
  href: string,
): void {
  if (!connection?.sessions) return;
  const match = TITLE_HREF_RE.exec(href);
  if (!match) return;
  const mediaType = match[1] as MediaType;
  const id = Number(match[2]);
  void queryClient
    .fetchQuery(tmdbQueries.details(mediaType, id))
    .then((details) => warmPreviewClip(connection, details))
    .catch(() => undefined);
}
