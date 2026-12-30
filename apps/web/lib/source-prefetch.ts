/**
 * Warms the source a viewer is about to play (the next episode near the end
 * of this one, the title page they are looking at) so its playback session
 * can reuse the same choice and probe. Title pages warm a small opening
 * or resume range. A named playing session can request a longer opening
 * for the next episode so a recap seek lands in buffered data.
 */
import type { LibraryItem, MediaType, Stream } from '@cubo/core';
import { buildMagnet, prefetchSource, type LocalEngineConnection } from './local-engine';
import { playbackKey } from './library';
import { loadPlayhead, pickPlayhead, playableResume, playheadOf, resumeForSource, type StoredPlayhead } from './playhead';
import { needsHevcConversion, supportsHevcRemux } from './media-compatibility';
import { canStartSavedSource, loadShowSource, loadSource, preferContinuity, preferSource } from './source-affinity';
import { fetchStreams } from './stream-cache';
import { isAutomaticSource, matchesEpisode, rankStreams, weakSwarmRank, type AudioTarget } from './stream-select';
import { offersDub, savedAudioTarget } from './audio-choice';
import { onCacheClear } from './cache-events';

/** One warm-up per title per window: page revisits and re-renders are free. */
const PREFETCH_TTL_MS = 10 * 60_000;
const recent = new Map<string, number>();
if (typeof window !== 'undefined') onCacheClear(() => recent.clear());

export interface PrefetchTarget {
  mediaType: MediaType;
  mediaId: number;
  imdbId: string | null;
  title: string;
  originalLanguage: string | null;
  /** The audio the viewer chose (original or English dub); defaults to the
   *  title's saved choice. */
  audio?: AudioTarget;
  season?: number | null;
  episode?: number | null;
  /** The release the show's last episode played from (episodes only). */
  continuity?: Stream | null;
  /** The library's row for this very title or episode: if it was left
   *  part-way, that is where the warm-up fetches. */
  watched?: LibraryItem | null;
  /** A viewer near the credits is about to continue with this episode. */
  nextForSession?: string;
}

/** Automatic playback order for a title: eligible sources best first, the
 *  remembered one (if still eligible) at the front, else the release the
 *  show's last episode played from. The watch screen and the prefetcher
 *  share it so they agree on what plays. */
export function rankForPlayback(
  found: Stream[],
  saved: Stream | null,
  connection: Pick<LocalEngineConnection, 'transcode'> | null,
  target: Pick<PrefetchTarget, 'originalLanguage' | 'audio' | 'season' | 'episode' | 'continuity'>
    & { strictAudio?: boolean },
  playhead?: StoredPlayhead | null,
): Stream[] {
  const audio = target.audio === undefined ? target.originalLanguage : target.audio;
  const candidates = saved
    ? [
        saved,
        ...found.filter(
          (stream) =>
            stream.infoHash !== saved.infoHash
            || (stream.fileIdx != null && stream.fileIdx !== saved.fileIdx),
        ),
      ]
    : found;
  const capabilities = { transcode: connection?.transcode ?? false, hevc: supportsHevcRemux() };
  const episode = target.season != null && target.episode != null
    ? { season: target.season, episode: target.episode }
    : null;
  function rank(list: Stream[], language: AudioTarget, hevc = capabilities.hevc) {
    const ranked = rankStreams(list, { ...capabilities, hevc }, language, episode)
      .filter((stream) => isAutomaticSource(stream, language));
    const preferred = preferSource(ranked, saved, playhead);
    if (saved && preferred[0]?.infoHash === saved.infoHash) return preferred;
    return preferContinuity(preferred, target.continuity ?? null);
  }
  const matching = candidates.filter((stream) => matchesEpisode(stream.filename, stream.title, episode));
  const preferred = rank(matching, audio);
  const dub = audio && typeof audio === 'object' ? audio : null;
  const missingOriginal = !preferred.length && typeof audio === 'string' && offersDub(audio);
  if (capabilities.transcode && !capabilities.hevc && (dub || missingOriginal)) {
    // Keep at most one converter in the race. Healthy compatible releases
    // get the first two slots, then try a likely dual-language file.
    const convertible = matching.filter((stream) => needsHevcConversion(stream)
      && (!dub || isAutomaticSource(stream, dub.original)
        || /\b(?:eng(?:lish)?[ ._-]*dub(?:bed)?|dubbed[ ._-]*eng(?:lish)?)\b/i.test(stream.title)));
    const [alternate] = rank(convertible, audio, true);
    if (alternate) {
      const healthy = preferred.filter((stream) => !weakSwarmRank(stream)).length;
      const slot = alternate === saved ? 0 : Math.min(2, healthy || (preferred.length ? 1 : 0));
      preferred.splice(slot, 0, alternate);
    }
  }
  if (target.strictAudio || !audio || typeof audio !== 'object') return preferred;
  const dubbed = new Set(preferred);
  const originals = rank(matching.filter((stream) => !dubbed.has(stream)), audio.original);
  if (!preferred.length && !originals.length && capabilities.transcode && !capabilities.hevc) {
    // English preferred, but the only surviving release is an HEVC original.
    return rank(matching.filter(needsHevcConversion), audio.original, true).slice(0, 1);
  }
  return [...preferred, ...originals];
}

export async function prefetchTitle(
  connection: LocalEngineConnection | null,
  target: PrefetchTarget,
): Promise<void> {
  if (!connection?.sessions || !target.imdbId) return;
  const key = playbackKey(target.mediaType, target.mediaId, target.season, target.episode);
  const local = loadPlayhead(key);
  const playhead = pickPlayhead(local, target.watched ? playheadOf(target.watched) : null);
  const resume = playhead ? playableResume(playhead.positionSeconds, playhead.durationSeconds) : 0;
  const audio = target.audio === undefined
    ? savedAudioTarget(target.mediaType, target.mediaId, target.originalLanguage)
    : target.audio;
  const continuity = target.mediaType === 'tv' ? loadShowSource(target.mediaId) : null;
  const saved = loadSource(key);
  const startSaved = canStartSavedSource(saved, playhead);
  const cacheKey = JSON.stringify([connection.baseUrl, key, audio, Math.floor(resume / 30),
    saved?.infoHash, saved?.fileIdx, startSaved, target.nextForSession]);
  const now = Date.now();
  if ((recent.get(cacheKey) ?? 0) > now - PREFETCH_TTL_MS) return;
  recent.set(cacheKey, now);
  if (recent.size > 48) recent.delete(recent.keys().next().value!);

  const rank = (found: Stream[], strictAudio = false) =>
    rankForPlayback(found, saved, connection, { ...target, audio, continuity, strictAudio }, playhead)[0];
  const found = fetchStreams(
    target.mediaType,
    target.imdbId,
    target.season ?? undefined,
    target.episode ?? undefined,
  ).catch(() => [] as Stream[]);
  // Warm the same file Play can open while discovery runs.
  const early = startSaved ? rank([], true) : null;
  const choice = early ?? rank(await found);
  if (recent.get(cacheKey) !== now) return;
  const accepted = choice && await prefetchSource(connection, {
    magnet: buildMagnet(choice),
    mediaKey: key,
    title: target.title,
    fileIndex: choice.fileIdx ?? null,
    hevc: supportsHevcRemux(),
    transcodeVideo: needsHevcConversion(choice),
    resumeSeconds: resumeForSource(resume, local?.infoHash, choice.infoHash),
    nextForSession: target.nextForSession,
  });
  if (!accepted && recent.get(cacheKey) === now) recent.delete(cacheKey);
}
