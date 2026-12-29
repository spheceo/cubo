/**
 * Warms the source a viewer is about to play (the next episode near the end
 * of this one, the title page they are looking at) so its playback session
 * starts in about a second. Picks exactly what the watch screen would pick:
 * the remembered source when it is still eligible, else the top of the same
 * ranking. Core fetches only metadata and the file header, then parks the
 * torrent, so a wrong guess costs a few megabytes.
 */
import type { LibraryItem, MediaType, Stream } from '@cubo/core';
import { buildMagnet, prefetchSource, type LocalEngineConnection } from './local-engine';
import { playbackKey } from './library';
import { loadPlayhead, playheadOf, resumeForSource, resumeSeconds } from './playhead';
import { supportsHevcRemux } from './media-compatibility';
import { loadShowSource, loadSource, preferContinuity, preferSource } from './source-affinity';
import { fetchStreams } from './stream-cache';
import { isAutomaticSource, rankStreams, type AudioTarget } from './stream-select';
import { savedAudioTarget } from './audio-choice';

/** One warm-up per title per window: page revisits and re-renders are free. */
const PREFETCH_TTL_MS = 10 * 60_000;
const recent = new Map<string, number>();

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
}

/** Automatic playback order for a title: eligible sources best first, the
 *  remembered one (if still eligible) at the front, else the release the
 *  show's last episode played from. The watch screen and the prefetcher
 *  share it so they agree on what plays. */
export function rankForPlayback(
  found: Stream[],
  saved: Stream | null,
  connection: Pick<LocalEngineConnection, 'transcode'> | null,
  target: Pick<PrefetchTarget, 'originalLanguage' | 'audio' | 'season' | 'episode' | 'continuity'>,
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
  const ranked = rankStreams(
    candidates,
    { transcode: connection?.transcode ?? false, hevc: supportsHevcRemux() },
    audio,
    target.season != null && target.episode != null
      ? { season: target.season, episode: target.episode }
      : null,
  ).filter((stream) => isAutomaticSource(stream, audio));
  const preferred = preferSource(ranked, saved);
  if (saved && preferred[0]?.infoHash === saved.infoHash) return preferred;
  return preferContinuity(preferred, target.continuity ?? null);
}

export async function prefetchTitle(
  connection: LocalEngineConnection | null,
  target: PrefetchTarget,
): Promise<void> {
  if (!connection?.sessions || !target.imdbId) return;
  const key = playbackKey(target.mediaType, target.mediaId, target.season, target.episode);
  const now = Date.now();
  if ((recent.get(key) ?? 0) > now - PREFETCH_TTL_MS) return;
  recent.set(key, now);

  const found = await fetchStreams(
    target.mediaType,
    target.imdbId,
    target.season ?? undefined,
    target.episode ?? undefined,
  ).catch(() => [] as Stream[]);
  const audio = target.audio === undefined
    ? savedAudioTarget(target.mediaType, target.mediaId, target.originalLanguage)
    : target.audio;
  const continuity = target.mediaType === 'tv' ? loadShowSource(target.mediaId) : null;
  const choice = rankForPlayback(found, loadSource(key), connection, { ...target, audio, continuity })[0];
  if (!choice) return;
  const local = loadPlayhead(key);
  const resume = resumeSeconds(local, target.watched ? playheadOf(target.watched) : null);
  prefetchSource(connection, {
    magnet: buildMagnet(choice),
    mediaKey: key,
    title: target.title,
    fileIndex: choice.fileIdx ?? null,
    hevc: supportsHevcRemux(),
    resumeSeconds: resumeForSource(resume, local?.infoHash, choice.infoHash),
  });
}
