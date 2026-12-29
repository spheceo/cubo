import type { MediaDetails, MediaType, Stream } from '@cubo/core';
import {
  buildMagnet,
  requestPreviewClip,
  type LocalEngineConnection,
  type PreviewClipResult,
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

type PreparedPreview = { clip: PreviewClipResult | null; streams: Stream[] };
type PreviewJob = {
  controller: AbortController;
  promise: Promise<PreparedPreview>;
  users: number;
};

const jobs = new Map<string, PreviewJob>();
const TITLE_HREF_RE = /^\/(movie|tv)\/(\d+)(?:\/)?$/;

async function prepareClip(
  connection: LocalEngineConnection,
  item: MediaDetails,
  plan: DailyPreviewPlan,
  background: boolean,
  signal: AbortSignal,
): Promise<PreparedPreview> {
  const { cacheKey, mediaKey, fraction, target } = plan;
  const payload = { cacheKey, mediaKey, title: item.title, fraction, background };
  // A warm clip needs neither the provider nor a swarm. A cache-only
  // request returns 204 on a miss and cannot start a session.
  const cached = await requestPreviewClip(connection, { ...payload, sources: [] }, signal);
  if (cached || signal.aborted || !item.imdbId) return { clip: cached, streams: [] };

  const streams = await fetchStreams(item.mediaType, item.imdbId, target?.season, target?.episode);
  if (signal.aborted) return { clip: null, streams: [] };
  const sources = rankFastPreviewStreams(streams, item.originalLanguage, target)
    .slice(0, 2)
    .map((source) => ({ magnet: buildMagnet(source), fileIndex: source.fileIdx ?? null }));
  const clip = sources.length ? await requestPreviewClip(connection, { ...payload, sources }, signal) : null;
  return { clip, streams };
}

/** A hovered card can hand off its build to the visible hero. Cancel
 *  orphaned work and retain no completed jobs or token-bearing URLs. */
export async function dailyClip(
  connection: LocalEngineConnection,
  item: MediaDetails,
  plan: DailyPreviewPlan,
  signal: AbortSignal,
  background = false,
): Promise<PreparedPreview> {
  if (signal.aborted) return { clip: null, streams: [] };
  const key = `${connection.baseUrl}/${plan.cacheKey}`;
  let job = jobs.get(key);
  if (!job) {
    const controller = new AbortController();
    const promise = prepareClip(connection, item, plan, background, controller.signal).finally(() => {
      if (jobs.get(key)?.controller === controller) jobs.delete(key);
    });
    job = { controller, promise, users: 0 };
    jobs.set(key, job);
  }
  const entry = job;
  entry.users++;
  const release = () => {
    if (--entry.users !== 0) return;
    const cancel = () => {
      if (!entry.users && jobs.get(key) === entry) {
        jobs.delete(key);
        entry.controller.abort();
      }
    };
    if (background) setTimeout(cancel, 350);
    else cancel();
  };
  signal.addEventListener('abort', release, { once: true });
  try {
    return await entry.promise;
  } finally {
    signal.removeEventListener('abort', release);
    if (!signal.aborted) release();
  }
}

export function warmPreviewForHref(
  connection: LocalEngineConnection,
  href: string,
  signal: AbortSignal,
): void {
  if (!connection.sessions || document.hidden || window.matchMedia('(prefers-reduced-motion: reduce)').matches) return;
  const match = TITLE_HREF_RE.exec(href);
  if (!match) return;
  const mediaType = match[1] as MediaType;
  const id = Number(match[2]);
  void queryClient
    .fetchQuery(tmdbQueries.details(mediaType, id))
    .then(async (item) => {
      if (signal.aborted || document.hidden) return;
      const plan = resolveDailyPreview(item);
      if (plan) await dailyClip(connection, item, plan, signal, true);
    })
    .catch(() => undefined);
}
