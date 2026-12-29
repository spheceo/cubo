import type { MediaDetails, Stream } from '@cubo/core';
import { useGSAP } from '@gsap/react';
import { IoVolumeHigh, IoVolumeMute } from 'react-icons/io5';
import { gsap } from 'gsap';
import { useEffect, useRef, useState } from 'react';
import {
  buildMagnet,
  closeSession,
  createSession,
  sessionMediaUrl,
  shipClientLog,
  waitForSession,
  type LocalEngineConnection,
  type PlaybackSessionStatus,
} from '@/lib/local-engine';
import { previewStart } from '@/lib/preview-start';
import {
  dailyClip,
  loadDailyChoice,
  resolveDailyPreview,
  saveDailyChoice,
  todayStamp,
} from '@/lib/preview-clip';
import { rankPreviewStreams } from '@/lib/stream-select';
import { onCacheClear } from '@/lib/cache-events';
import { useCore } from './core-provider';

const PREVIEW_SECONDS = 40;
const PREPARE_DELAY_MS = 0;

interface RacedPreviewSession {
  source: Stream;
  status: PlaybackSessionStatus;
}

/** Starts the legacy direct-play fallbacks together and keeps the first one
 *  Core can serve directly. The loser is closed immediately so it neither
 *  downloads nor holds cache protection after the winner appears. */
async function racePreviewSessions(
  connection: LocalEngineConnection,
  sources: Stream[],
  mediaKey: string,
  title: string,
  signal: AbortSignal,
): Promise<RacedPreviewSession | null> {
  if (sources.length === 0) return null;

  const raceAbort = new AbortController();
  const cancelRace = () => raceAbort.abort();
  if (signal.aborted) raceAbort.abort();
  signal.addEventListener('abort', cancelRace, { once: true });

  const racers = sources.map((source) => ({ source, id: null as string | null }));
  const closed = new Set<string>();
  const closeRacer = (id: string | null) => {
    if (!id || closed.has(id)) return;
    closed.add(id);
    closeSession(connection, id);
  };

  try {
    const attempts = racers.map(async (racer) => {
      try {
        const created = await createSession(connection, {
          magnet: buildMagnet(racer.source),
          mediaKey,
          title,
          fileIndex: racer.source.fileIdx ?? null,
          hevc: false,
        });
        racer.id = created.id;
        raceAbort.signal.throwIfAborted();
        const ready = await waitForSession(connection, created.id, { signal: raceAbort.signal });
        if (ready.mode !== 'direct') throw new Error('Preview source was not direct-playable');
        return { source: racer.source, status: ready };
      } catch (error) {
        closeRacer(racer.id);
        throw error;
      }
    });

    const winner = await Promise.any(attempts);
    raceAbort.abort();
    for (const racer of racers) {
      if (racer.id !== winner.status.id) closeRacer(racer.id);
    }
    return winner;
  } catch {
    raceAbort.abort();
    for (const racer of racers) closeRacer(racer.id);
    return null;
  } finally {
    signal.removeEventListener('abort', cancelRace);
  }
}

type PreviewProps = {
  item: MediaDetails;
  videoClassName?: string;
  controlClassName?: string;
  onActiveChange?: (active: boolean) => void;
};

export function AutoPreview(props: PreviewProps) {
  const anchor = useRef<HTMLSpanElement>(null);
  const [visible, setVisible] = useState(false);
  const [finished, setFinished] = useState<string | null>(null);
  const key = `${props.item.mediaType}:${props.item.id}`;
  useEffect(() => {
    const element = anchor.current;
    if (!element) return;
    const motion = window.matchMedia('(prefers-reduced-motion: reduce)');
    let inView = !('IntersectionObserver' in window);
    const update = () => setVisible(inView && !document.hidden && !motion.matches);
    const observer = inView ? null : new IntersectionObserver(([entry]) => {
      inView = entry.isIntersecting && entry.intersectionRatio >= 0.1;
      update();
    }, { threshold: 0.1 });
    observer?.observe(element);
    document.addEventListener('visibilitychange', update);
    motion.addEventListener('change', update);
    update();
    return () => {
      observer?.disconnect();
      document.removeEventListener('visibilitychange', update);
      motion.removeEventListener('change', update);
    };
  }, []);

  return (
    <>
      <span ref={anchor} aria-hidden="true" className="pointer-events-none absolute inset-0" />
      {visible && finished !== key && props.item.imdbId ? (
        <VisiblePreview key={key} {...props} onFinish={() => setFinished(key)} />
      ) : null}
    </>
  );
}

function VisiblePreview({
  item,
  videoClassName = 'absolute inset-0 -z-20 h-full w-full object-cover',
  controlClassName = 'absolute bottom-8 right-5 z-20 sm:bottom-10 sm:right-8',
  onActiveChange,
  onFinish,
}: PreviewProps & { onFinish: () => void }) {
  const { connect } = useCore();
  const itemRef = useRef(item);
  itemRef.current = item;
  const videoRef = useRef<HTMLVideoElement>(null);
  const startedRef = useRef(false);
  const clipModeRef = useRef(false);
  /** Episode picked for today's preview, persisted alongside the position. */
  const previewEpisodeRef = useRef<{ season?: number; episode?: number } | null>(null);
  const [previewUrl, setPreviewUrl] = useState<string | null>(null);
  const [previewActive, setPreviewActive] = useState(false);
  const activeChangeRef = useRef(onActiveChange);
  activeChangeRef.current = onActiveChange;
  const [muted, setMuted] = useState(true);

  useEffect(() => {
    activeChangeRef.current?.(previewActive);
  }, [previewActive]);

  useEffect(() => () => activeChangeRef.current?.(false), []);

  useEffect(() => {
    const video = videoRef.current;
    if (!video) return;
    return () => {
      // Capture the mounted element. React clears the ref on unmount.
      gsap.killTweensOf(video);
      video.pause();
      video.removeAttribute('src');
      video.load();
    };
  }, [previewUrl]);

  useEffect(() => {
    setPreviewUrl(null);
    setPreviewActive(false);
    setMuted(true);
    startedRef.current = false;
    clipModeRef.current = false;
    previewEpisodeRef.current = null;

    const item = itemRef.current;
    if (!item.imdbId) return;
    let cancelled = false;
    const abort = new AbortController();
    let previewCore: string | null = null;
    let previewSession: { connection: LocalEngineConnection; id: string } | null = null;
    const releaseSession = () => {
      if (previewSession) closeSession(previewSession.connection, previewSession.id);
      previewSession = null;
    };
    const unsubscribe = onCacheClear((baseUrl) => {
      if (previewCore && previewCore !== baseUrl) return;
      cancelled = true;
      abort.abort();
      releaseSession();
      setPreviewUrl(null);
      setPreviewActive(false);
    });

    async function preparePreview() {
      try {
        const plan = resolveDailyPreview(item);
        if (!plan) return;
        const { target, mediaKey } = plan;
        previewEpisodeRef.current = target;
        const connection = await connect();
        previewCore = connection.baseUrl;
        if (cancelled) return;
        const { clip, streams } = await dailyClip(connection, item, plan, abort.signal);
        if (cancelled) return;
        if (clip) {
          clipModeRef.current = true;
          shipClientLog(connection, 'info', 'preview_clip_ready', {
            media_key: mediaKey,
            cached: clip.cached,
          });
          setPreviewUrl(clip.url);
          return;
        }

        const episodeHint = target ? { season: target.season, episode: target.episode } : null;
        const fallbackSources = rankPreviewStreams(
          streams,
          item.originalLanguage,
          episodeHint,
        ).slice(0, 2);
        const winner = await racePreviewSessions(
          connection,
          fallbackSources,
          mediaKey,
          item.title,
          abort.signal,
        );
        if (!winner) return;
        if (cancelled) {
          closeSession(connection, winner.status.id);
          return;
        }
        previewSession = { connection, id: winner.status.id };
        clipModeRef.current = false;
        shipClientLog(connection, 'info', 'preview_source_selected', {
          media_key: mediaKey,
          source_title: winner.source.title,
          filename: winner.status.fileName,
          session: winner.status.id,
        });
        setPreviewUrl(sessionMediaUrl(connection, winner.status));
      } catch {
        releaseSession();
        // Artwork remains the complete fallback when Core or a preview source is unavailable.
      }
    }

    const idle = window.setTimeout(() => void preparePreview(), PREPARE_DELAY_MS);
    return () => {
      unsubscribe();
      cancelled = true;
      clipModeRef.current = false;
      // Stop the readiness polling immediately — hovering across several
      // titles would otherwise stack concurrent 500 ms poll loops.
      abort.abort();
      window.clearTimeout(idle);
      releaseSession();
    };
  }, [connect, item.mediaType, item.id, item.imdbId]);

  useGSAP(
    () => {
      const video = videoRef.current;
      if (!video || !previewActive) return;

      const fadeDelay =
        clipModeRef.current && Number.isFinite(video.duration) && video.duration > 4
          ? Math.min(PREVIEW_SECONDS, Math.max(4, video.duration - 2.6))
          : PREVIEW_SECONDS;
      const timeline = gsap.timeline();
      timeline
        .to(video, { autoAlpha: 1, duration: 0.35, ease: 'power2.out' })
        .to(video, {
          autoAlpha: 0,
          duration: 2.2,
          ease: 'power2.inOut',
          delay: fadeDelay,
          onStart: () => {
            // Ride the audio down with the picture instead of a hard cut.
            gsap.killTweensOf(video, 'volume');
            gsap.to(video, { volume: 0, duration: 2.2, ease: 'power2.inOut' });
          },
          onComplete: () => {
            video.pause();
            video.muted = true;
            video.volume = 1;
            onFinish();
          },
        });
      return () => timeline.kill();
    },
    { dependencies: [previewActive], revertOnUpdate: true },
  );

  /** Previews are ambience — never show embedded subtitle/caption tracks. */
  function disableTextTracks() {
    const video = videoRef.current;
    if (!video) return;
    for (let index = 0; index < video.textTracks.length; index += 1) {
      video.textTracks[index].mode = 'disabled';
    }
  }

  function positionPreview() {
    disableTextTracks();
    if (clipModeRef.current) return;
    const video = videoRef.current;
    if (!video || startedRef.current || !Number.isFinite(video.duration) || video.duration <= 0) return;

    // One random spot per title per day — same clip on every visit today.
    const choiceKey = `${item.mediaType}:${item.id}`;
    let fraction = loadDailyChoice(choiceKey)?.fraction;
    if (fraction == null || !Number.isFinite(fraction)) {
      fraction = Math.random();
      saveDailyChoice(choiceKey, {
        day: todayStamp(),
        ...(previewEpisodeRef.current ?? {}),
        fraction,
      });
    }
    const buffered = Array.from({ length: video.buffered.length }, (_, index) =>
      [video.buffered.start(index), video.buffered.end(index)] as const,
    );
    video.currentTime = previewStart(video.duration, fraction, buffered, PREVIEW_SECONDS);
  }

  function startPreview() {
    const video = videoRef.current;
    if (!video || video.seeking || startedRef.current) return;
    startedRef.current = true;
    disableTextTracks();
    video.muted = true;
    void video
      .play()
      .then(() => {
        if (video === videoRef.current && video.isConnected && !video.paused) setPreviewActive(true);
      })
      .catch(() => {
        if (video === videoRef.current && video.isConnected) onFinish();
      });
  }

  function toggleAudio() {
    const video = videoRef.current;
    if (!video) return;
    const nextMuted = !video.muted;
    gsap.killTweensOf(video, 'volume');
    if (nextMuted) {
      // Ease the sound away before actually muting so there is no hard cut.
      gsap.to(video, {
        volume: 0,
        duration: 0.45,
        ease: 'power2.out',
        onComplete: () => {
          video.muted = true;
          video.volume = 1;
        },
      });
    } else {
      video.volume = 0;
      video.muted = false;
      gsap.to(video, { volume: 1, duration: 0.9, ease: 'power2.out' });
    }
    setMuted(nextMuted);
  }

  if (!previewUrl) return null;

  return (
    <>
      <video
        ref={videoRef}
        src={previewUrl}
        muted
        playsInline
        preload="auto"
        aria-hidden="true"
        onLoadedMetadata={positionPreview}
        onCanPlay={startPreview}
        onSeeked={startPreview}
        onError={onFinish}
        onEnded={onFinish}
        className={`invisible opacity-0 ${videoClassName}`}
      />
      {previewActive ? (
        <div className={controlClassName}>
          <button
            type="button"
            onClick={toggleAudio}
            aria-label={muted ? `Play ${item.title} preview audio` : `Mute ${item.title} preview`}
            aria-pressed={!muted}
            className="flex h-11 w-11 cursor-pointer items-center justify-center rounded-full border border-white/10 bg-[#1f1f1f] text-white shadow-[0_8px_24px_rgba(0,0,0,0.35)] transition-colors hover:bg-control-hover"
          >
            {muted ? <IoVolumeMute size={23} /> : <IoVolumeHigh size={23} />}
          </button>
        </div>
      ) : null}
    </>
  );
}
