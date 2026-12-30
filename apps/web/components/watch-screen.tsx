/**
 * Orchestrates playback: source ranking, resume, and mid-play source
 * fallback. Core owns everything
 * about the chosen source (torrent, file, direct vs remux, conversion
 * window) and the client only creates the session, heartbeats its position,
 * and asks Core what went wrong before giving up on a source.
 */
import {
  backdropUrl,
  type CoreLibrarySnapshot,
  type MediaType,
  type SeasonSummary,
  type Episode,
  type Stream,
  type SubtitleTrack,
} from '@cubo/core';
import { IoIosArrowBack } from 'react-icons/io';
import { IoClose } from 'react-icons/io5';
import { LuGalleryVerticalEnd } from 'react-icons/lu';
import { useCallback, useEffect, useMemo, useRef, useState, type RefObject } from 'react';
import { createPortal } from 'react-dom';
import { useQuery } from '@tanstack/react-query';
import { useLocation, useNavigate } from 'react-router';
import { Link } from '@/components/link';
import { Dropdown } from '@/components/dropdown';
import { EpisodeRow } from '@/components/episode-list';
import { apiUrl } from '@/lib/api';
import { isUpcomingAirDate } from '@/lib/air-date';
import { introAutoSkipEligible } from '@/lib/intro-skip-prefs';
import { queryClient, streamQueries, tmdbQueries } from '@/lib/queries';
import { useCore } from './core-provider';
import { LogoLoader } from './logo-loader';
import { resetWindowScroll } from './scroll-to-top';
import { watchOrigin } from './watch-origin';
import {
  VideoPlayer,
  type BufferDiagnostics,
  type BufferedRange,
  type PlayerFailure,
  type PlayerSubtitle,
  type SubtitleSyncState,
} from './video-player';
import {
  closeSession,
  createSession,
  getSession,
  heartbeatSession,
  InsufficientStorageError,
  buildMagnet,
  prefetchSource,
  SessionGoneError,
  sessionCloseBeaconUrl,
  sessionMediaUrl,
  waitForSession,
  type LocalEngineConnection,
  type PlaybackSessionStatus,
  type SessionAudioTrack,
  getLibrary,
  getSkipSegments,
  getSubtitleMatch,
  shipClientLog,
  recordPlayback,
  sessionSubtitleWindow,
  syncSessionSubtitles,
  type SkipSegments,
} from '@/lib/local-engine';
import { needsHevcConversion, supportsHevcRemux } from '@/lib/media-compatibility';
import {
  captionLanguage,
  defaultSubtitleId,
  isEnglish,
  loadCaptionPrefs,
  preferredSubtitleId,
  rankEmbeddedCaptions,
  saveCaptionPrefs,
  type CaptionColor,
  type CaptionPrefs,
  type CaptionSize,
} from '@/lib/caption-prefs';
import { armWatchSession, releaseWatchKeepalive } from '@/lib/background-playback';
import { historyForEpisode, playbackKey } from '@/lib/library';
import { resolveNextEpisode } from '@/lib/next-episode';
import { loadPlayhead, playheadDeviceId, pickPlayhead, playableResume, playheadOf, RESUME_END_EPSILON, resumeForSource, resumeSeconds, savePlayhead } from '@/lib/playhead';
import { isAutomaticSource, isPlaybackSource, matchesEpisode, playbackBackups, qualityRank, streamKey, type AudioTarget } from '@/lib/stream-select';
import {
  audioCode,
  audioTargetFor,
  hasDialogue,
  sessionDialogue,
  DUB_LANGUAGE,
  languageName,
  loadAudioChoice,
  loadCaptionsOff,
  offersDub,
  saveAudioChoice,
  saveCaptionsOff,
  sessionAudioLanguage,
  type AudioChoice,
} from '@/lib/audio-choice';
import { ProgressWriter } from '@/lib/progress-writer';
import { needsReencode, rememberReencode } from '@/lib/decode-fallback';
import { detectRecapPreview, endWindow, recapWindow, withDialogueCredits, withRecapPreview } from '@/lib/recap-preview';
import { canStartSavedSource, forgetSource, loadShowSource, loadSource, rememberShowSource, rememberSource } from '@/lib/source-affinity';
import { createStartupGate, recentStalls, starvationReason, stalledWithin, type Stall } from '@/lib/starvation';
import {
  fullCaptionAlternatives, isNonSpeechCue, loadSubtitleCues, pickReleaseTrack,
  rankSubtitleTracks, rescaleSubtitleCues, sparseCaptions, type SubtitleCue,
} from '@/lib/subtitles';
import { useDrawerDialog } from '@/lib/use-drawer-dialog';
import { prefetchTitle, rankForPlayback } from '@/lib/source-prefetch';
import { fetchStreams } from '@/lib/stream-cache';
import { onCacheClear } from '@/lib/cache-events';
import type { SubtitleReleaseHint } from '@cubo/core';

/** Session starts race sources: how many may run at once, how many are
 *  tried in total, and how long the leader runs alone before a backup joins. */
const RACE_CONCURRENCY = 3;
const RACE_MAX_ATTEMPTS = 5;
const RACE_STAGGER_MS = 2_000;
/** A racer pulling the header at least this fast (MiB/s) is left alone. */
const RACE_HEALTHY_MBPS = 2;
/** A lower-quality source that is ready first waits this long for a
 *  better one still in the race, and up to the max while that one is
 *  visibly downloading. */
const QUALITY_HOLD_MS = 5_000;
const QUALITY_HOLD_MAX_MS = 15_000;
/** A saved position moving back further than this is logged. */
const BACKWARD_JUMP_LOG_SECONDS = 60;
/** How close to the end the next episode gets warmed. */
const NEXT_EPISODE_PREFETCH_SECONDS = 3 * 60;
/** Core writes are coalesced; localStorage is updated on every tick. */
const CORE_PROGRESS_MS = 5_000;
/** Bytes that make the buffering stage feel "full" — playback usually starts well before this. */
const BUFFER_TARGET_BYTES = 16 * 1024 * 1024;
/** Stage ceilings the eased fill creeps toward, so the logo never sits still. */
const STAGE = {
  sources: 0.08,
  core: 0.22,
  opening: 0.4,
  buffering: 0.52,
  bufferingFull: 0.94,
  ready: 1,
};

type Status = 'loading' | 'starting' | 'ready' | 'error';

/** Heartbeat cadence; Core closes sessions it has not heard from in minutes. */
const HEARTBEAT_MS = 5_000;
/** Same-source recoveries (Core restarted, player gave up on a healthy
 *  session) allowed per window before the source counts as failed. */
const RECOVERY_LIMIT = 3;
const RECOVERY_WINDOW_MS = 5 * 60_000;

const AUDIO_NOTICE_MS = 7_000;
/** Once original dialogue is ready, give a competing dub a short head start. */
const AUDIO_HOLD_MS = 6_000;
/** A manual switch leaves the current session alive until another is ready. */
const AUDIO_SWITCH_MS = 20_000;

/** The player's buffer state as client-log fields. */
function playerBufferLog(buffer: BufferDiagnostics): Record<string, number | undefined> {
  return {
    player_ahead_seconds: buffer.aheadSeconds,
    video_height: buffer.videoHeight,
    buffer_goal_seconds: buffer.goalSeconds,
    back_buffer_seconds: buffer.backSeconds,
    peak_mbps: buffer.peakMbps,
    forward_budget_mb: buffer.forwardBudgetMb,
    refused_appends: buffer.refusedAppends,
  };
}

function sessionStage(status: PlaybackSessionStatus): number {
  if (status.phase === 'resolving') return STAGE.opening;
  if (status.phase === 'probing' || (status.phase === 'ready' && status.remux?.readyAheadSeconds === 0)) {
    const bytes = status.torrent?.progressBytes ?? 0;
    const ratio = Math.min(1, bytes / BUFFER_TARGET_BYTES);
    return STAGE.buffering + (STAGE.bufferingFull - STAGE.buffering) * ratio;
  }
  // A candidate can still be waiting for enough media or a better
  // quality source. Only attachSession completes the loading indicator.
  return STAGE.bufferingFull;
}

type ExternalSubtitle = PlayerSubtitle & { src: string };

type SubtitleSyncReason = 'enable' | 'seek' | 'retry' | 'manual';

type SubtitleSyncCacheEntry = {
  trackId: string;
  offsetSeconds: number;
  manual?: boolean;
  at: number;
};

const SUBTITLE_SYNC_CACHE_KEY = 'cubo.subsync.v1';
const SUBTITLE_SYNC_CACHE_LIMIT = 100;
const SUBTITLE_SYNC_RETRY_MS = [3_000, 7_000, 14_000, 22_000, 35_000, 50_000, 70_000] as const;

function isSubtitleSyncCacheEntry(value: unknown): value is SubtitleSyncCacheEntry {
  if (!value || typeof value !== 'object') return false;
  const entry = value as Partial<SubtitleSyncCacheEntry>;
  return typeof entry.trackId === 'string'
    && typeof entry.offsetSeconds === 'number'
    && Number.isFinite(entry.offsetSeconds)
    && typeof entry.at === 'number'
    && Number.isFinite(entry.at)
    && (entry.manual === undefined || typeof entry.manual === 'boolean');
}

function readSubtitleSyncCache(): Record<string, SubtitleSyncCacheEntry> {
  if (typeof window === 'undefined') return {};
  try {
    const raw = window.localStorage.getItem(SUBTITLE_SYNC_CACHE_KEY);
    if (!raw) return {};
    const parsed = JSON.parse(raw) as unknown;
    if (!parsed || typeof parsed !== 'object' || Array.isArray(parsed)) return {};
    const cache: Record<string, SubtitleSyncCacheEntry> = {};
    for (const [key, value] of Object.entries(parsed)) {
      if (isSubtitleSyncCacheEntry(value)) cache[key] = value;
    }
    return cache;
  } catch {
    return {};
  }
}

function writeSubtitleSyncCacheEntry(key: string, entry: SubtitleSyncCacheEntry): void {
  if (typeof window === 'undefined') return;
  try {
    const cache = readSubtitleSyncCache();
    cache[key] = entry;
    const kept = Object.entries(cache)
      .sort(([, a], [, b]) => b.at - a.at)
      .slice(0, SUBTITLE_SYNC_CACHE_LIMIT);
    window.localStorage.setItem(SUBTITLE_SYNC_CACHE_KEY, JSON.stringify(Object.fromEntries(kept)));
  } catch {
    return;
  }
}

export function WatchScreen({
  fullscreenTargetRef,
  mediaType,
  mediaId,
  imdbId,
  title,
  subtitle,
  backHref,
  backdropPath,
  posterPath,
  logoPath,
  originalLanguage,
  season,
  episode,
  seasons,
  todaySuccessor,
}: {
  fullscreenTargetRef: RefObject<HTMLDivElement | null>;
  mediaType: MediaType;
  mediaId: number;
  imdbId: string | null;
  title: string;
  subtitle: string | null;
  backHref: string;
  backdropPath: string | null;
  posterPath: string | null;
  logoPath: string | null;
  /** ISO 639-1 language of the title's original audio — dubs rank last. */
  originalLanguage: string | null;
  season?: number;
  episode?: number;
  seasons?: SeasonSummary[];
  todaySuccessor?: boolean;
}) {
  const core = useCore();
  const refreshLibrary = core.refreshLibrary;
  const navigate = useNavigate();
  const location = useLocation();
  /** Arrived here from the previous episode's Next episode: the viewer just
   *  watched what the recap recaps. Read once per navigation, then cleared
   *  from the history entry so a reload or a later visit plays it. */
  const continuedEpisode = useMemo(
    () => (location.state as { continuedEpisode?: boolean } | null)?.continuedEpisode === true,
    // eslint-disable-next-line react-hooks/exhaustive-deps
    [location.key],
  );
  useEffect(() => {
    if (!continuedEpisode) return;
    const entry = window.history.state as { usr?: unknown } | null;
    if (entry?.usr) window.history.replaceState({ ...entry, usr: null }, '');
  }, [continuedEpisode]);

  const [sources, setSources] = useState<Stream[]>([]);
  const [status, setStatus] = useState<Status>('loading');
  const [error, setError] = useState<string | null>(null);
  const [needsCore, setNeedsCore] = useState(false);
  const [videoUrl, setVideoUrl] = useState<string | null>(null);
  const [videoIsHls, setVideoIsHls] = useState(false);
  const [videoDurationHint, setVideoDurationHint] = useState<number | null>(null);
  const [videoFps, setVideoFps] = useState<number | null>(null);
  const [activeKey, setActiveKey] = useState<string | null>(null);
  const [progress, setProgress] = useState(0);
  const [externalTracks, setExternalTracks] = useState<ExternalSubtitle[]>([]);
  const [fileTracks, setFileTracks] = useState<PlayerSubtitle[]>([]);
  const subtitleTracks = useMemo(() => [...fileTracks, ...externalTracks], [fileTracks, externalTracks]);
  // Storage may be unavailable. Keep this session's corrections while the
  // active track changes to the winner of an audio match.
  const timingRef = useRef(new Map<string, SubtitleSyncCacheEntry>());
  const explicitCaptionRef = useRef<string | null | undefined>(undefined);
  const failedCaptionIds = useRef(new Set<string>());
  const activeAudioIndexRef = useRef<number | undefined>(undefined);
  const [activeSubtitleId, setActiveSubtitleId] = useState<string | null>(null);
  const [subtitleOffset, setSubtitleOffset] = useState(0);
  const [subtitleSyncState, setSubtitleSyncState] = useState<SubtitleSyncState>('idle');
  /** Release hint (OpenSubtitles hash etc.) for the source actually playing.
   *  Null until Core computes it; subtitle lookup upgrades itself when it
   *  lands, replacing title-ID-matched tracks with release-exact ones. */
  const [subtitleMatch, setSubtitleMatch] = useState<SubtitleReleaseHint | null>(null);
  /** The playing file's name, then the torrent's: subtitle tracks are
   *  ranked against the release they name. */
  const [playingRelease, setPlayingRelease] = useState<(string | null)[]>([]);
  /** Intro/credits windows for the file actually playing — per-source, so a
   *  fallback switch clears the previous file's timings. */
  const [skipSegments, setSkipSegments] = useState<SkipSegments | null>(null);
  /** "Previously on…" / "Coming soon on…" found in the English subtitles. */
  /** The English subtitles' cues, for recap/preview detection and credits. */
  const [englishCues, setEnglishCues] = useState<SubtitleCue[] | null>(null);
  const [resumeAt, setResumeAt] = useState(0);
  /** What Core has on disk for the current session, for the download bar. */
  const [downloadedRanges, setDownloadedRanges] = useState<BufferedRange[] | null>(null);
  /** Core re-encodes the current session's picture. */
  const [reencoding, setReencoding] = useState(false);
  const [episodesOpen, setEpisodesOpen] = useState(false);
  const audioTargetRef = useRef<AudioTarget>(null);
  const [dubCandidates, setDubCandidates] = useState<string[]>([]);
  /** Keep a proven way back even if a remembered release left the catalogue. */
  const dialogueSources = useRef(new Map<string, Stream>());
  const switchAbortRef = useRef<AbortController | null>(null);
  const [startPaused, setStartPaused] = useState(false);
  const soundRef = useRef({ volume: 1, muted: false });
  /** The playing file's audio tracks and the language actually playing. */
  const [playingAudio, setPlayingAudio] = useState<{ tracks: SessionAudioTrack[]; language: string | null } | null>(null);
  const [audioNotice, setAudioNotice] = useState<string | null>(null);
  /** This title's raw Torrentio list, re-ranked when the audio choice changes. */
  const foundRef = useRef<Promise<Stream[]> | null>(null);
  /** False while a dub was asked for but the file only has the original:
   *  that source must not become this episode's remembered pick. */
  const rememberableRef = useRef(true);
  const cacheClearingRef = useRef(false);
  /** The Core playback session currently attached to the player. */
  const sessionRef = useRef<{ connection: LocalEngineConnection; id: string } | null>(null);
  const userPausedRef = useRef(false);
  const beatRef = useRef<() => void>(() => {});
  const pendingRecoveryRef = useRef<{ id: string; failure?: PlayerFailure; gone: boolean } | null>(null);
  const subtitleCandidatesByLangRef = useRef<Map<string, ExternalSubtitle[]>>(new Map());
  const manualOffsetRef = useRef(false);
  const syncAbortRef = useRef<AbortController | null>(null);
  const syncRetryTimerRef = useRef<number | null>(null);
  const runAutoSyncRef = useRef<(reason: SubtitleSyncReason, retryIndex?: number) => Promise<void>>(async () => {});
  const recoveriesRef = useRef<{ key: string; count: number; since: number } | null>(null);
  /** Startup timeline for the `playback_startup` diagnostic. */
  const startupRef = useRef<{
    t0: number;
    firstStartAt: number | null;
    readyAt: number | null;
    session: PlaybackSessionStatus | null;
    reported: boolean;
  }>({ t0: 0, firstStartAt: null, readyAt: null, session: null, reported: true });

  const releaseSession = useCallback(() => {
    switchAbortRef.current?.abort();
    switchAbortRef.current = null;
    const current = sessionRef.current;
    sessionRef.current = null;
    userPausedRef.current = false;
    pendingRecoveryRef.current = null;
    if (current) closeSession(current.connection, current.id);
  }, []);

  useEffect(() => {
    const stopForCacheClear = (baseUrl: string) => {
      if (playbackConnection.current?.baseUrl !== baseUrl) return;
      cacheClearingRef.current = true;
      switchAbortRef.current?.abort();
      playerFlushRef.current?.();
      startAbortRef.current?.abort();
      attemptRef.current += 1;
      setVideoUrl(null);
      setStatus('error');
      setError('Playback stopped to clear storage. Press Retry to start again.');
    };
    return onCacheClear(stopForCacheClear);
  }, []);

  // Caption preferences outlive any single title: the viewer's on/off choice,
  // language, and text size follow them to the next movie or episode.
  const [captionPrefs, setCaptionPrefs] = useState<CaptionPrefs>(() => loadCaptionPrefs());
  const updateCaptionPrefs = useCallback((patch: Partial<CaptionPrefs>) => {
    setCaptionPrefs((current) => {
      const next = { ...current, ...patch };
      saveCaptionPrefs(next);
      return next;
    });
  }, []);

  // Listening to a language other than English means captions by default
  // (English unless the viewer keeps captions in another language).
  const listeningLanguage = playingAudio?.language ?? originalLanguage;
  const foreignAudio = listeningLanguage != null && !isEnglish(listeningLanguage);

  const pickSubtitle = useCallback(
    (id: string | null) => {
      explicitCaptionRef.current = id;
      failedCaptionIds.current.clear();
      setActiveSubtitleId(id);
      manualOffsetRef.current = false;
      setSubtitleOffset(0);
      setSubtitleSyncState('idle');
      if (foreignAudio) saveCaptionsOff(mediaType, mediaId, id === null);
      if (id === null) {
        updateCaptionPrefs({ enabled: false });
        return;
      }
      const track = subtitleTracks.find((entry) => entry.id === id);
      updateCaptionPrefs({ enabled: true, language: track?.language ?? captionPrefs.language });
    },
    [subtitleTracks, captionPrefs.language, updateCaptionPrefs, foreignAudio, mediaType, mediaId],
  );

  const enableCaptions = useCallback(() => {
    // Pick purely by saved language (else English) — prefs.enabled is false
    // right now (that's why the viewer is toggling ON), so it must not gate
    // the choice.
    explicitCaptionRef.current = undefined;
    failedCaptionIds.current.clear();
    setActiveSubtitleId(preferredSubtitleId(subtitleTracks, { ...captionPrefs, enabled: true }));
    updateCaptionPrefs({ enabled: true });
    saveCaptionsOff(mediaType, mediaId, false);
  }, [subtitleTracks, captionPrefs, updateCaptionPrefs, mediaType, mediaId]);

  // When a title's tracks arrive, apply whatever the viewer left behind:
  // captions on means this title opens with captions too, same language.
  // Foreign audio turns captions on in English (or the viewer's caption
  // language) unless they switched them off for this title.
  useEffect(() => {
    const explicit = explicitCaptionRef.current;
    const available = subtitleTracks.filter((track) => !failedCaptionIds.current.has(track.id));
    if (explicit === null || (explicit && available.some((track) => track.id === explicit))) {
      setActiveSubtitleId(explicit);
      return;
    }
    const captionsOff = loadCaptionsOff(mediaType, mediaId);
    // A provider can arrive after the in-file reader has given up, even
    // while the player is paused. Reconsider the newly available tracks.
    const failed = subtitleTracks.find((track) => track.id === explicit && failedCaptionIds.current.has(track.id));
    const fallback = failed && available.find((track) => track.language === failed.language);
    setActiveSubtitleId(fallback?.id ?? defaultSubtitleId(
      available.length ? available : subtitleTracks, captionPrefs, foreignAudio, captionsOff,
    ));
    // Only re-apply when a new title's track list lands or the audio changes.
    // eslint-disable-next-line react-hooks/exhaustive-deps -- captionPrefs intentionally read once per list
  }, [subtitleTracks, foreignAudio]);

  const attemptRef = useRef(0);
  const failedSourcesRef = useRef(new Set<string>());
  /** Sources whose picture failed to decode during this visit: they stay
   *  re-encoded through recoveries and audio switches until the viewer
   *  leaves, while `needsReencode` only covers repeat offenders. */
  const reencodingRef = useRef(new Set<string>());
  const sourceRefreshRef = useRef<Promise<Stream[]> | null>(null);
  /** Cancels the in-flight start sequence (buffer polling included) the
   *  moment a newer attempt begins or the screen unmounts. */
  const startAbortRef = useRef<AbortController | null>(null);
  const targetRef = useRef(STAGE.sources);
  const playbackConnection = useRef<Awaited<ReturnType<typeof core.connect>> | null>(null);
  /** Last position the player reported — lets a source fallback resume in place. */
  const lastPositionRef = useRef(0);
  const activeSourceRef = useRef<Stream | null>(null);
  const activeAutoRef = useRef(false);
  const warmedBackupRef = useRef<string | null>(null);
  const bufferingSinceRef = useRef<number | null>(null);
  /** Only completed playback stalls. The current wait is tracked separately. */
  const stallsRef = useRef<Stall[]>([]);
  /** Core's view of the session as the latest buffering began; a stall
   *  report describes the stall, not the moment after it cleared. */
  const bufferingStatusRef = useRef<Promise<PlaybackSessionStatus | null> | null>(null);
  /** The session `recoverSession` is already handling: the player's error
   *  and a stalled heartbeat can both report the same failure. */
  const recoveringRef = useRef<string | null>(null);
  const activeInfoHashRef = useRef<string | null>(null);
  const activeFileIndexRef = useRef<number>(0);
  const lastDurationRef = useRef(0);
  const saveChainRef = useRef(Promise.resolve());
  const progressWriterRef = useRef<ProgressWriter | null>(null);
  const storageBlockedRef = useRef(false);
  if (!progressWriterRef.current) {
    progressWriterRef.current = new ProgressWriter(async (update) => {
      const connection = playbackConnection.current;
      if (!connection) return;
      await recordPlayback(connection, update);
      if (update.sessionStarted) void refreshLibrary();
    });
  }
  const lastCoreSaveRef = useRef(0);
  const unsavedWatchSeconds = useRef(0);
  const sessionWatch = useRef({ key: '', seconds: 0 });
  const playerFlushRef = useRef<(() => void) | null>(null);
  const claimedReadyKey = useRef<string | null>(null);
  const itemKey = playbackKey(mediaType, mediaId, season, episode);

  useEffect(() => {
    // Parsed by the time the session is ready for it.
    void import('hls.js').catch(() => undefined);
    armWatchSession();
    return () => releaseWatchKeepalive();
  }, []);

  // The fill eases toward whatever ceiling the current stage set, so it keeps
  // creeping while a stage takes its time and never jumps backwards. The timer
  // stops once playback (or an error) ends the loading sequence — it must not
  // wake the main thread for the whole duration of the movie.
  useEffect(() => {
    if (status === 'ready' || status === 'error') return;
    const timer = window.setInterval(() => {
      setProgress((current) => current + (targetRef.current - current) * 0.14);
    }, 220);
    return () => window.clearInterval(timer);
  }, [status]);

  function setStage(target: number) {
    targetRef.current = target;
  }

  async function start(
    list: Stream[],
    startIndex: number,
    auto: boolean,
    resumeFrom?: number,
    opening?: {
      /** Alternatives still loading behind a remembered source. */
      more?: Promise<Stream[]>;
      /** Progress already checked to choose the file for this open. */
      progress?: { connection: LocalEngineConnection; library: CoreLibrarySnapshot };
    },
    /** Whether a starving source may be switched away from; defaults to
     *  `auto`. */
    switchable = auto,
  ): Promise<boolean> {
    const attempt = (attemptRef.current += 1);
    const stale = () => attemptRef.current !== attempt || abort.signal.aborted;
    startAbortRef.current?.abort();
    const abort = new AbortController();
    startAbortRef.current = abort;

    storageBlockedRef.current = false;
    releaseSession();
    setStartPaused(false);
    setAudioNotice(null);
    startupRef.current.firstStartAt ??= performance.now();
    setStatus('starting');
    setError(null);
    setNeedsCore(false);
    setVideoUrl(null);
    bufferingSinceRef.current = null;
    bufferingStatusRef.current = null;
    stallsRef.current = [];
    setDownloadedRanges(null);
    setReencoding(false);
    setVideoDurationHint(null);
    setProgress(0);
    setStage(STAGE.core);

    let connection;
    let resume = resumeFrom ?? 0;
    let savedInfoHash: string | undefined;
    try {
      // Usually the page is already connected; read the library beside the
      // check that Core is still the same one, not after it.
      const known = opening?.progress?.connection ?? (resumeFrom == null ? core.connection : null);
      const early = opening?.progress?.library ?? (known ? getLibrary(known).catch(() => null) : null);
      connection = await core.connect();
      if (stale()) return false;
      if (!connection.sessions) {
        throw new Error('This web build needs an updated Cubo Core. Start the development Core and reconnect.');
      }
      playbackConnection.current = connection;
      if (resumeFrom == null) {
        const local = loadPlayhead(itemKey);
        savedInfoHash = local?.infoHash;
        try {
          const sameCore =
            known?.baseUrl === connection.baseUrl && known.token === connection.token;
          const library = (sameCore ? await early : null) ?? (await getLibrary(connection));
          if (stale()) return false;
          const previous = library.history.find((item) => item.key === itemKey);
          const chosen = pickPlayhead(local, previous ? playheadOf(previous) : null);
          resume = chosen ? playableResume(chosen.positionSeconds, chosen.durationSeconds) : 0;
          lastDurationRef.current = chosen?.durationSeconds ?? 0;
        } catch {
          if (stale()) return false;
          resume = resumeSeconds(local, null);
        }
        if (resume > 0 && !lastDurationRef.current) {
          lastDurationRef.current = local?.durationSeconds ?? 0;
        }
      }
      lastPositionRef.current = resume;
      setResumeAt(resume);
    } catch (reason) {
      if (stale()) return false;
      setNeedsCore(true);
      setStatus('error');
      setError(reason instanceof Error ? reason.message : 'Cubo Core is not connected.');
      return false;
    }
    if (stale()) return false;

    return raceSessions({
      connection,
      list,
      startIndex,
      auto,
      switchable,
      startAtFor: (stream) =>
        resumeFrom != null ? resume : resumeForSource(resume, savedInfoHash, stream.infoHash),
      more: opening?.more,
      abort,
      stale,
    });
  }

  /** A remembered source can start while alternatives load. Cold starts
   *  launch the first two together. Backups join every RACE_STAGGER_MS
   *  while nothing is downloading well, or immediately on failure.
   *  Briefly hold a lower-quality winner while a better one is probing.
   *  Close the rest when the winner is chosen. */
  async function raceSessions({
    connection,
    list,
    startIndex,
    auto,
    switchable,
    startAtFor,
    more,
    abort,
    stale,
    handoff,
  }: {
    connection: LocalEngineConnection;
    list: Stream[];
    startIndex: number;
    auto: boolean;
    switchable: boolean;
    startAtFor: (stream: Stream) => number;
    more?: Promise<Stream[]>;
    abort: AbortController;
    stale: () => boolean;
    handoff?: {
      target: AudioTarget;
      /** Called only once the new session has confirmed the requested dialogue. */
      commit: () => number;
    };
  }): Promise<boolean> {
    type Racer = {
      stream: Stream;
      index: number;
      sessionId: string | null;
      status: PlaybackSessionStatus | null;
      done: boolean;
      abort: AbortController;
    };
    let lastError = 'Could not start playback';
    const audioTarget = handoff ? handoff.target : audioTargetRef.current;
    const audioLanguage = sessionAudioLanguage(audioTarget);
    const dubbing = audioTarget !== null && typeof audioTarget === 'object';
    /** A verified original beats an untagged fallback when a dub is missing. */
    let heldBack: { racer: Racer; ready: PlaybackSessionStatus; startAt: number; since: number } | null = null;
    /** A ready source waiting on a better-quality racer (see QUALITY_HOLD_MS). */
    let qualityHeld: {
      racer: Racer;
      ready: PlaybackSessionStatus;
      startAt: number;
      since: number;
    } | null = null;
    const queue: { stream: Stream; index: number }[] = [];
    const queued = new Set<string>();
    const enqueue = (stream: Stream, index: number) => {
      const key = streamKey(stream);
      if (queued.has(key)) return;
      if (auto && failedSourcesRef.current.has(stream.infoHash)) return;
      if (auto && !isPlaybackSource(stream, audioTarget)) {
        lastError = dubbing
          ? 'No source with English audio is available.'
          : 'No suitable original-language source is available.';
        return;
      }
      queued.add(key);
      queue.push({ stream, index });
    };
    const limit = auto ? list.length : startIndex + 1;
    for (let index = startIndex; index < limit; index += 1) enqueue(list[index], index);

    const maxAttempts = auto ? RACE_MAX_ATTEMPTS : 1;
    const racers = new Set<Racer>();
    let launched = 0;
    let lastLaunch = 0;
    let moreDone = !auto || !more;
    let settled = false;

    return new Promise<boolean>((resolve) => {
      const retire = (racer: Racer) => {
        racer.done = true;
        racer.abort.abort();
        racers.delete(racer);
        if (racer.sessionId) closeSession(connection, racer.sessionId);
      };
      const finish = (result: boolean) => {
        if (settled) return;
        settled = true;
        window.clearInterval(timer);
        abort.signal.removeEventListener('abort', onAbort);
        for (const racer of [...racers]) retire(racer);
        if (heldBack) closeSession(connection, heldBack.ready.id);
        if (qualityHeld) closeSession(connection, qualityHeld.ready.id);
        resolve(result);
      };
      const play = (racer: Racer, ready: PlaybackSessionStatus, startAt: number) => {
        if (heldBack?.ready.id === ready.id) heldBack = null;
        if (qualityHeld?.ready.id === ready.id) qualityHeld = null;
        finish(true);
        // Core may know the title is shorter than the saved progress
        // assumed (the picture ends before the container says). A resume
        // point past the real end means the title was finished.
        const end = ready.durationSeconds ?? 0;
        const resumeAt = handoff ? handoff.commit()
          : end > 0 && startAt >= end - RESUME_END_EPSILON ? 0 : startAt;
        attachSession(connection, racer.stream, racer.index, list.length, auto, switchable, resumeAt, ready, abort, stale);
      };
      const betterRacers = (stream: Stream) =>
        [...racers].filter((racer) => !racer.done && qualityRank(racer.stream) < qualityRank(stream));

      /** Plays the quality-held source once nothing better is left in the
       *  race or its wait is over. */
      const releaseQualityHold = () => {
        if (settled || !qualityHeld || stale()) return;
        const better = betterRacers(qualityHeld.racer.stream);
        const waited = performance.now() - qualityHeld.since;
        const downloading = better.some(
          (racer) => (racer.status?.torrent?.downloadMbps ?? 0) >= RACE_HEALTHY_MBPS,
        );
        const limit = downloading ? QUALITY_HOLD_MAX_MS : QUALITY_HOLD_MS;
        if (better.length > 0 && waited < limit) return;
        shipClientLog(connection, 'info', 'quality_hold_released', {
          name: qualityHeld.racer.stream.name,
          source_title: qualityHeld.racer.stream.title,
          waited_ms: Math.round(waited),
          better_left: better.length,
        });
        play(qualityHeld.racer, qualityHeld.ready, qualityHeld.startAt);
      };

      const onAbort = () => finish(false);
      abort.signal.addEventListener('abort', onAbort);

      const launch = () => {
        if (settled || launched >= maxAttempts) return;
        if (heldBack && queue.length && !isAutomaticSource(queue[0].stream, audioTarget)) return;
        // Leave one attempt for an original when all the dub candidates
        // are dead or mislabeled.
        if (dubbing && !handoff && !heldBack && launched === maxAttempts - 1) {
          const original = queue.findIndex(({ stream }) => !isAutomaticSource(stream, audioTarget));
          if (original > 0) queue.unshift(...queue.splice(original, 1));
        }
        const next = queue.shift();
        if (!next) return;
        launched += 1;
        lastLaunch = performance.now();
        const racer: Racer = {
          ...next,
          sessionId: null,
          status: null,
          done: false,
          abort: new AbortController(),
        };
        racers.add(racer);
        void run(racer);
      };

      const giveUpOrContinue = () => {
        releaseQualityHold();
        if (heldBack && !qualityHeld && !settled && !stale() && moreDone) {
          const competing = [...racers].some(({ stream }) => isAutomaticSource(stream, audioTarget))
            || (launched < maxAttempts && queue.some(({ stream }) => isAutomaticSource(stream, audioTarget)));
          if (!competing) {
            play(heldBack.racer, heldBack.ready, heldBack.startAt);
            return;
          }
        }
        if (settled || racers.size > 0) return;
        if (queue.length > 0 && launched < maxAttempts) {
          launch();
          return;
        }
        if (!moreDone) return;
        if (heldBack && !stale()) {
          play(heldBack.racer, heldBack.ready, heldBack.startAt);
          return;
        }
        if (!stale() && !handoff) {
          setStatus('error');
          setError(lastError);
        }
        finish(false);
      };

      const run = async (racer: Racer) => {
        const { stream } = racer;
        const startAt = startAtFor(stream);
        try {
          const created = await createSession(connection, {
            magnet: buildMagnet(stream),
            mediaKey: itemKey,
            title,
            fileIndex: stream.fileIdx ?? null,
            resumeSeconds: startAt,
            hevc: supportsHevcRemux(),
            audioLanguage,
            originalLanguage,
            transcodeVideo: reencodingRef.current.has(streamKey(stream)) || needsReencode(stream) || needsHevcConversion(stream),
          });
          racer.sessionId = created.id;
          if (racer.done || settled || stale()) {
            closeSession(connection, created.id);
            return;
          }
          const startupGate = createStartupGate(startAt > 0);
          const ready = await waitForSession(connection, created.id, {
            signal: racer.abort.signal,
            acceptReady: (status) => {
              if (handoff) {
                // A wrong track can be rejected as soon as the probe lands.
                // For the right one, keep playing until the replacement has
                // media at the viewer's current position, even on a warm file.
                if (!sessionDialogue(status, audioTarget).matches) return true;
                const lead = status.remux?.readyAheadSeconds;
                if (status.mode === 'hls' && lead != null && lead <= Math.max(0, lastPositionRef.current - startAt)) {
                  return false;
                }
              }
              // A remembered source often has a cached probe but no bytes
              // at the resume point. Keep the race alive during that gap.
              if (!auto) return true;
              const competing = racers.size > 1 || !!qualityHeld || (queue.length > 0 && launched < maxAttempts);
              const decision = startupGate(status, performance.now(), competing, moreDone);
              if (decision === 'skip') throw new Error('No playable segment arrived at the requested position.');
              return decision === 'play';
            },
            onStatus: (sessionStatus) => {
              racer.status = sessionStatus;
              if (!handoff && !stale() && sessionStatus.phase !== 'failed' && sessionStatus.phase !== 'closed') {
                setStage(Math.max(targetRef.current, sessionStage(sessionStatus)));
              }
            },
          });
          if (racer.done || settled || stale()) return;
          if (season != null && episode != null && !matchesEpisode(ready.fileName, '', { season, episode })) {
            throw new Error('The selected file belongs to a different episode.');
          }
          racers.delete(racer);
          racer.done = true;
          const dialogue = sessionDialogue(ready, audioTarget);
          if (handoff ? !dialogue.matches : auto && (!dialogue.acceptable || dialogue.fallback)) {
            const hold = !handoff && dialogue.acceptable;
            shipClientLog(connection, 'info', 'audio_unavailable', {
              name: stream.name,
              wanted: audioLanguage,
              selected: dialogue.language,
              held: hold,
            });
            if (hold && (!heldBack || (dialogue.language && !sessionDialogue(heldBack.ready, audioTarget).language))) {
              if (heldBack) closeSession(connection, heldBack.ready.id);
              heldBack = { racer, ready, startAt, since: heldBack?.since ?? performance.now() };
            } else {
              closeSession(connection, ready.id);
            }
            lastError = 'No suitable dialogue track was found for this title.';
            if (!qualityHeld) launch();
            giveUpOrContinue();
            return;
          }
          if (auto && betterRacers(stream).length > 0) {
            if (!qualityHeld || qualityRank(stream) < qualityRank(qualityHeld.racer.stream)) {
              shipClientLog(connection, 'info', 'quality_hold', {
                name: stream.name,
                source_title: stream.title,
                waiting_for: betterRacers(stream).map((better) => better.stream.name),
              });
              if (qualityHeld) closeSession(connection, qualityHeld.ready.id);
              qualityHeld = {
                racer,
                ready,
                startAt,
                since: qualityHeld?.since ?? performance.now(),
              };
            } else {
              closeSession(connection, ready.id);
            }
            giveUpOrContinue();
            return;
          }
          play(racer, ready, startAt);
        } catch (reason) {
          if (racer.done || settled) return;
          if (stale() || abort.signal.aborted) {
            finish(false);
            return;
          }
          retire(racer);
          lastError = reason instanceof Error ? reason.message : lastError;
          if (reason instanceof InsufficientStorageError) {
            if (!handoff) {
              storageBlockedRef.current = true;
              setStatus('error');
              setError(lastError);
            }
            finish(false);
            return;
          }
          shipClientLog(connection, 'warn', 'source_unusable', {
            name: stream.name,
            source_title: stream.title,
            error: lastError,
          });
          if (!handoff) {
            failedSourcesRef.current.add(stream.infoHash);
            forgetSource(itemKey, stream.infoHash);
          }
          giveUpOrContinue();
        }
      };

      // Leave a healthy header or first segment transfer alone. A stale
      // rate from a previous read must not hold backups indefinitely.
      const timer = window.setInterval(() => {
        releaseQualityHold();
        if (!settled && !qualityHeld && heldBack && performance.now() - heldBack.since >= AUDIO_HOLD_MS) {
          play(heldBack.racer, heldBack.ready, heldBack.startAt);
          return;
        }
        // A playable source is already in hand; no new backups.
        if (settled || qualityHeld || racers.size >= RACE_CONCURRENCY) return;
        if (performance.now() - lastLaunch < RACE_STAGGER_MS) return;
        const healthy = [...racers].some(
          (racer) =>
            (racer.status?.phase === 'probing'
              || (racer.status?.phase === 'ready' && (racer.status.remux?.starvedSeconds ?? 0) < 5))
            && (racer.status.torrent?.downloadMbps ?? 0) >= RACE_HEALTHY_MBPS,
        );
        if (!healthy) launch();
      }, 500);

      if (!moreDone && more) {
        void more
          .then((extra) => {
            extra.forEach((stream, offset) => enqueue(stream, list.length + offset));
          })
          .catch(() => undefined)
          .finally(() => {
            moreDone = true;
            giveUpOrContinue();
          });
      }

      launch();
      // On cold uncached titles (no remembered source racing ahead of `more`),
      // start the top 2 swarms together at t=0 so a stale #1 seeder count
      // never stalls startup for 2+ seconds.
      if (auto && !more && queue.length > 0) launch();
      giveUpOrContinue();
    });
  }

  /** Puts a ready session on screen. */
  function attachSession(
    connection: LocalEngineConnection,
    stream: Stream,
    index: number,
    total: number,
    auto: boolean,
    switchable: boolean,
    startAt: number,
    ready: PlaybackSessionStatus,
    abort: AbortController,
    stale: () => boolean,
  ) {
    lastPositionRef.current = startAt;
    setResumeAt(startAt);
    const sameFile = activeInfoHashRef.current === stream.infoHash
      && activeFileIndexRef.current === (ready.fileIndex ?? stream.fileIdx ?? 0);
    activeInfoHashRef.current = stream.infoHash;
    setActiveKey(streamKey(stream));
    setVideoFps(ready.videoFps ?? null);
    setSubtitleOffset(0);
    setSubtitleSyncState('idle');
    manualOffsetRef.current = false;
    setSubtitleMatch(null);
    setPlayingRelease([ready.fileName ?? null, stream.title.split('\n')[0] || null]);
    setSkipSegments(null);
    sessionRef.current = { connection, id: ready.id };
    const changedAudio = activeAudioIndexRef.current !== ready.audioIndex;
    activeAudioIndexRef.current = ready.audioIndex;
    failedCaptionIds.current.clear();
    if ((!sameFile || changedAudio) && explicitCaptionRef.current !== null) explicitCaptionRef.current = undefined;
    const dialogue = sessionDialogue(ready, audioTargetRef.current);
    const dubLanguage = offersDub(originalLanguage) && dialogue.language === DUB_LANGUAGE ? DUB_LANGUAGE : null;
    const embedded = rankEmbeddedCaptions(ready.embeddedSubtitles ?? [], dubLanguage);
    setFileTracks(embedded.map((track) => ({
      id: `mkv:${track.number}`,
      language: captionLanguage(track.language),
      label: [languageName(track.language) ?? track.language, track.dub && 'Dub', track.hearingImpaired && 'SDH', 'In file']
        .filter(Boolean).join(' · '),
      loadWindow: (position, signal) => sessionSubtitleWindow(connection, ready.id, track.number, position, signal),
    })));
    setReencoding(ready.videoTranscode === true);

    const fileIndex = ready.fileIndex ?? stream.fileIdx ?? 0;
    activeFileIndexRef.current = fileIndex;
    const id = ready.torrentId ?? ready.infoHash ?? '';
    activeSourceRef.current = { ...stream, fileIdx: fileIndex };
    activeAutoRef.current = switchable;
    if (dialogue.language && dialogue.acceptable) {
      dialogueSources.current.set(dialogue.language, activeSourceRef.current);
    }
    const audioTracks = ready.audioTracks ?? [];
    setPlayingAudio({ tracks: audioTracks, language: dialogue.language });
    rememberableRef.current = !dialogue.fallback;
    const wanted = languageName(sessionAudioLanguage(audioTargetRef.current)) ?? 'Requested';
    const selected = languageName(dialogue.language);
    setAudioNotice(dialogue.fallback
      ? selected
        ? `${wanted} audio unavailable. Playing in ${selected}.`
        : `Couldn’t verify ${wanted} audio for this release.`
      : null);
    shipClientLog(connection, 'info', 'stream_selected', {
      index,
      total,
      auto,
      resume: startAt || undefined,
      direct_play: ready.mode === 'direct',
      video_transcode: ready.videoTranscode || undefined,
      name: stream.name,
      source_title: stream.title,
      quality: stream.quality,
      size_bytes: stream.sizeBytes,
      seeders: stream.seeders,
      filename: ready.fileName,
      info_hash: stream.infoHash,
      session: ready.id,
      audio_language: dialogue.language ?? undefined,
      audio_tracks: audioTracks.length || undefined,
    });

    // Release-exact subtitles and intro/credits windows load beside
    // playback; neither ever delays it.
    void getSubtitleMatch(connection, id, fileIndex).then((match) => {
      if (!stale()) setSubtitleMatch(match);
    });
    void getSkipSegments(
      connection,
      {
        torrent: String(id),
        file: fileIndex,
        type: mediaType,
        tmdbId: mediaId,
        imdbId,
        season: season ?? undefined,
        episode: episode ?? undefined,
      },
      abort.signal,
    ).then((segments) => {
      if (!stale()) setSkipSegments(segments);
    });

    startupRef.current.readyAt = performance.now();
    startupRef.current.session = ready;
    setStage(STAGE.ready);
    setProgress(1);
    setVideoUrl(sessionMediaUrl(connection, ready));
    setVideoIsHls(ready.mode === 'hls');
    setVideoDurationHint(ready.durationSeconds ?? null);
    setStatus('ready');
  }

  // `start` closes over fresh state every render; a ref keeps the effect below
  // from restarting playback whenever unrelated state changes.
  const startRef = useRef(start);
  const checkStarvedRef = useRef(checkStarved);
  const recoverSessionRef = useRef(recoverSession);
  useEffect(() => {
    startRef.current = start;
    checkStarvedRef.current = checkStarved;
    recoverSessionRef.current = recoverSession;
  });

  useEffect(() => {
    if (!imdbId) {
      setStatus('error');
      setError('No IMDb ID is available for this title, so no sources can be found.');
      return;
    }

    let cancelled = false;
    setStatus('loading');
    setStage(STAGE.sources);
    setError(null);
    startupRef.current = {
      t0: performance.now(),
      firstStartAt: null,
      readyAt: null,
      session: null,
      reported: false,
    };
    recoveriesRef.current = null;

    void (async () => {
      // A successful source can start without waiting for Torrentio again.
      // Refresh alternatives in parallel for real mid-play failures.
      // A list warmed by the next-episode prefetch is used as is (even if a
      // few minutes old) so the race starts at once; it refreshes behind.
      const streamsQuery = streamQueries.streams(mediaType, imdbId, season, episode);
      const warmed = queryClient.getQueryData(streamsQuery.queryKey);
      if (warmed?.length) void queryClient.prefetchQuery(streamsQuery);
      // Otherwise Torrentio, falling back to this title's last saved list
      // when it is slow or down.
      const foundPromise = (warmed?.length
        ? Promise.resolve(warmed)
        : fetchStreams(mediaType, imdbId, season, episode)
      ).catch(() => [] as Stream[]);
      foundRef.current = foundPromise;
      const connection = await core.connect().catch(() => null);
      if (cancelled) return;
      const choice = loadAudioChoice(mediaType, mediaId);
      setDubCandidates([]);
      if (offersDub(originalLanguage)) {
        void foundPromise.then((found) => {
          if (cancelled) return;
          const dubbed = rankForPlayback(found, null, connection, {
            originalLanguage, audio: audioTargetFor('dub', originalLanguage), season, episode, strictAudio: true,
          });
          setDubCandidates(dubbed.map(streamKey));
        });
      }
      const audio = audioTargetFor(choice, originalLanguage);
      audioTargetRef.current = audio;
      const savedSource = loadSource(itemKey);
      // Only a lower tier depends on this being a real resume. On a deep
      // link Core may have newer progress than the browser (even a finish).
      // Use the opening library read for both the source and the position.
      const local = savedSource && qualityRank(savedSource) > 0 ? loadPlayhead(itemKey) : null;
      const library = connection && local && canStartSavedSource(savedSource, local)
        ? await getLibrary(connection).catch(() => null)
        : null;
      if (cancelled) return;
      const progress = connection && library ? { connection, library } : undefined;
      const watched = library?.history.find((item) => item.key === itemKey);
      const playhead = pickPlayhead(local, watched ? playheadOf(watched) : null);
      const continuity = mediaType === 'tv' ? loadShowSource(mediaId) : null;
      const rank = (found: Stream[], saved: Stream | null, strictAudio = false) =>
        rankForPlayback(found, saved, connection, { originalLanguage, audio, season, episode, continuity, strictAudio }, playhead);
      sourceRefreshRef.current = foundPromise.then((found) => rank(found, savedSource));
      try {
        const preferred = canStartSavedSource(savedSource, playhead) ? rank([], savedSource, true) : [];
        if (preferred.length > 0 && connection) {
          setSources(preferred);
          // Alternatives join the race as soon as Torrentio answers, so a
          // remembered source that went dead costs seconds, not a timeout.
          const alternatives = foundPromise.then((found) =>
            rank(found.filter((stream) => stream.infoHash !== savedSource?.infoHash), null),
          );
          const started = await startRef.current(preferred, 0, true, undefined, { more: alternatives, progress });
          if (cancelled || storageBlockedRef.current) return;
          if (started) {
            void foundPromise.then((found) => {
              if (!cancelled && audioTargetRef.current === audio) setSources(rank(found, savedSource));
            });
            return;
          }
          setStatus('loading');
        }
        const found = await foundPromise;
        if (cancelled) return;
        // A failed remembered torrent must not consume the first retry too.
        const ranked = preferred.length > 0
          ? rank(found.filter((stream) => stream.infoHash !== savedSource?.infoHash), null)
          : rank(found, savedSource);
        setSources(ranked);
        if (connection) {
          shipClientLog(
            connection,
            'info',
            'sources_ranked',
            {
              media_type: mediaType,
              season: season ?? undefined,
              episode: episode ?? undefined,
              found: found.length,
              kept: ranked.length,
              top: ranked.slice(0, 5).map((stream) => ({
                name: stream.name,
                title: stream.title,
                quality: stream.quality,
                size_bytes: stream.sizeBytes,
                seeders: stream.seeders,
              })),
            },
          );
        }
        if (ranked.length === 0) {
          const seasonEpisodes = mediaType === 'tv' && season != null
            ? await queryClient.fetchQuery(tmdbQueries.season(mediaId, season)).catch(() => undefined)
            : undefined;
          if (cancelled) return;
          const airDate = seasonEpisodes?.find((entry) => entry.episodeNumber === episode)
            ?.airDate;
          setStatus('error');
          setError(
            airDate && isUpcomingAirDate(airDate)
              ? "This episode hasn't come out yet."
              : typeof audio === 'object' && audio !== null
                ? 'No suitable English or original-language sources were found for this title.'
                : 'No suitable original-language sources were found for this title.',
          );
          return;
        }
        void startRef.current(ranked, 0, true, undefined, { progress });
      } catch {
        if (cancelled) return;
        setStatus('error');
        setError('Could not load sources for this title.');
      }
    })();

    return () => {
      cancelled = true;
      startAbortRef.current?.abort();
      releaseSession();
    };
    // eslint-disable-next-line react-hooks/exhaustive-deps -- core.connect is stable for a given endpoint
  }, [mediaType, mediaId, imdbId, season, episode]);

  // Tell Core where the viewer is: it paces conversion from this and keeps
  // the session (and its file) alive while the tab is open, even paused.
  useEffect(() => {
    const session = sessionRef.current;
    if (status !== 'ready' || !session) return;
    let request: AbortController | null = null;
    const beat = () => {
      if (sessionRef.current !== session || cacheClearingRef.current) return;
      request?.abort();
      const controller = new AbortController();
      request = controller;
      const current = () => !controller.signal.aborted && sessionRef.current === session;
      const playing = !userPausedRef.current;
      void heartbeatSession(session.connection, session.id, lastPositionRef.current, playing, controller.signal)
        .then((result) => {
          if (!current()) return;
          setDownloadedRanges(result?.ranges ?? null);
          if (playing) void checkStarvedRef.current(session, result?.backupAtSeconds);
        })
        .catch((error) => {
          if (current() && error instanceof SessionGoneError) {
            void recoverSessionRef.current(session, undefined, true);
          } else if (current() && playing) {
            void checkStarvedRef.current(session);
          }
        });
    };
    const onReturn = () => {
      if (!document.hidden) beat();
    };
    beatRef.current = beat;
    beat();
    const interval = window.setInterval(beat, HEARTBEAT_MS);
    document.addEventListener('visibilitychange', onReturn);
    window.addEventListener('pageshow', onReturn);
    return () => {
      request?.abort();
      beatRef.current = () => {};
      window.clearInterval(interval);
      document.removeEventListener('visibilitychange', onReturn);
      window.removeEventListener('pageshow', onReturn);
    };
  }, [status, videoUrl]);

  // Closing the tab ends the session at once instead of after Core's idle
  // timeout (a beacon is the only request that survives unload).
  useEffect(() => {
    const onPageHide = (event: PageTransitionEvent) => {
      // A back/forward-cache restore reuses the same player and refs.
      if (event.persisted) return;
      const session = sessionRef.current;
      if (!session) return;
      navigator.sendBeacon(sessionCloseBeaconUrl(session.connection, session.id));
      sessionRef.current = null;
    };
    window.addEventListener('pagehide', onPageHide);
    return () => window.removeEventListener('pagehide', onPageHide);
  }, []);

  const reportFirstFrame = useCallback(() => {
    const startup = startupRef.current;
    const connection = playbackConnection.current;
    if (startup.reported || !connection) return;
    startup.reported = true;
    const now = performance.now();
    const since = (at: number | null) => (at == null ? undefined : Math.round(at - startup.t0));
    shipClientLog(connection, 'info', 'playback_startup', {
      total_ms: Math.round(now - startup.t0),
      first_start_ms: since(startup.firstStartAt),
      ready_ms: since(startup.readyAt),
      mode: startup.session?.mode,
      resume: lastPositionRef.current || undefined,
      browser: navigator.userAgent,
      core: startup.session?.timeline,
    });
  }, []);

  const reportStall = useCallback(
    (stall: { positionSeconds: number; durationMs: number; buffer: BufferDiagnostics }) => {
      // The player excludes startup, intentional seeks and pauses. A slow
      // first frame must never count against a later, healthy stream.
      const now = performance.now();
      stallsRef.current = [
        ...recentStalls(stallsRef.current, now),
        { start: now - stall.durationMs, end: now },
      ];
      const connection = playbackConnection.current;
      if (!connection) return;
      const base = {
        position: Math.round(stall.positionSeconds),
        duration_ms: Math.round(stall.durationMs),
        ...playerBufferLog(stall.buffer),
      };
      const session = sessionRef.current;
      if (!session) {
        shipClientLog(connection, 'warn', 'playback_stall', base);
        return;
      }
      const atStart = bufferingStatusRef.current
        ?? getSession(session.connection, session.id).catch(() => null);
      void atStart.then((sessionStatus) => {
        shipClientLog(connection, 'warn', 'playback_stall', sessionStatus ? {
          ...base,
          mode: sessionStatus.mode,
          peers: sessionStatus.torrent?.peers,
          download_mbps: sessionStatus.torrent?.downloadMbps,
          finished: sessionStatus.torrent?.finished,
          starved_seconds: sessionStatus.remux?.starvedSeconds ?? undefined,
          core_ready_ahead_seconds: sessionStatus.remux?.readyAheadSeconds,
          core_paused_ahead: sessionStatus.remux?.pausedAhead,
          remux_restarts: sessionStatus.remux?.restarts,
        } : base);
      });
    },
    [],
  );

  const reportBufferError = useCallback(
    (error: { detail: string; positionSeconds: number; buffer: BufferDiagnostics }) => {
      const connection = playbackConnection.current;
      if (!connection) return;
      shipClientLog(connection, 'warn', 'hls_buffer_error', {
        detail: error.detail,
        position: Math.round(error.positionSeconds),
        ...playerBufferLog(error.buffer),
      });
    },
    [],
  );

  // Warm the episode list while the stream resolves so the Episodes drawer
  // opens instantly instead of fetching on click.
  useEffect(() => {
    if (mediaType !== 'tv' || season == null) return;
    void queryClient.prefetchQuery(tmdbQueries.season(mediaId, season));
  }, [mediaType, mediaId, season]);

  // The credits prompt's "Next episode" target: this season's next aired
  // episode, else the premiere of the next season that has aired.
  const currentSeasonEpisodes = useQuery({
    ...tmdbQueries.season(mediaId, season ?? 0),
    enabled: mediaType === 'tv' && season != null,
  });
  const nextEpisode = useMemo(
    () =>
      mediaType === 'tv' && season != null && episode != null
        ? resolveNextEpisode(seasons, currentSeasonEpisodes.data, season, episode, todaySuccessor)
        : null,
    [mediaType, season, episode, currentSeasonEpisodes.data, seasons, todaySuccessor],
  );

  // Episodes narrate their recap and teaser ("Previously on…", "Coming
  // soon on…"); the English subtitles say where both start even when no
  // crowd database has timings for the show. They also say when the story
  // is still going where a crowd database puts the credits.
  const introSegment = skipSegments?.intro ?? null;
  useEffect(() => {
    setEnglishCues(null);
    const track = externalTracks.find((entry) => isEnglish(entry.language));
    if (!track) return;
    let cancelled = false;
    void loadSubtitleCues(track.src).then((cues) => {
      if (!cancelled) setEnglishCues(cues);
    });
    return () => {
      cancelled = true;
    };
  }, [externalTracks]);
  const subtitleRecap = useMemo(
    () =>
      englishCues && mediaType === 'tv' && videoDurationHint
        ? detectRecapPreview(englishCues, videoDurationHint, introSegment)
        : null,
    [englishCues, mediaType, videoDurationHint, introSegment],
  );
  const playerSkips = useMemo(() => {
    const merged = subtitleRecap ? withRecapPreview(skipSegments, subtitleRecap) : skipSegments;
    return englishCues ? withDialogueCredits(merged, englishCues, videoDurationHint ?? 0) : merged;
  }, [skipSegments, subtitleRecap, englishCues, videoDurationHint]);
  const playerRecap = useMemo(() => recapWindow(playerSkips), [playerSkips]);
  const hasNextEpisode = nextEpisode != null;
  const playerEnd = useMemo(() => endWindow(playerSkips, hasNextEpisode), [playerSkips, hasNextEpisode]);

  // Use the actual transition point when known. Keep the next episode
  // close enough that its opening stays in Core's rolling window.
  const handoffAt = playerEnd?.window.start ?? videoDurationHint;
  const warmNextEpisode = useCallback(() => {
    const session = sessionRef.current;
    if (status !== 'ready' || !nextEpisode || !imdbId || !session) return;
    if (userPausedRef.current || bufferingSinceRef.current != null) return;
    const duration = handoffAt || lastDurationRef.current;
    if (duration <= 0 || duration - lastPositionRef.current > NEXT_EPISODE_PREFETCH_SECONDS) return;
    void prefetchTitle(session.connection, {
      mediaType, mediaId, imdbId, title, originalLanguage,
      season: nextEpisode.season,
      episode: nextEpisode.episode,
      audio: audioTargetRef.current,
      nextForSession: session.id,
    });
  }, [status, nextEpisode, imdbId, mediaType, mediaId, title, originalLanguage, handoffAt]);
  useEffect(() => {
    if (status !== 'ready' || !nextEpisode || !imdbId) return;
    warmNextEpisode();
    const timer = window.setInterval(warmNextEpisode, 10_000);
    return () => window.clearInterval(timer);
  }, [status, nextEpisode, imdbId, warmNextEpisode, videoUrl]);

  useEffect(() => {
    if (!imdbId) return;
    let cancelled = false;
    // The exact lookup can arrive before the title list, or return only
    // some languages. Merge either way and retain same-language backups.
    let general: SubtitleTrack[] = [];
    let exact: SubtitleTrack[] = [];
    const publish = () => {
      if (cancelled) return;
      const tracks = [...exact, ...general];
      // Per language, the track timed on the playing release (or the
      // nearest one) comes first, so it is the one the menu keeps.
      const ranked = rankSubtitleTracks(tracks, playingRelease, videoFps);
      const displayNames = new Intl.DisplayNames(['en'], { type: 'language' });
      const candidatesByLang = new Map<string, ExternalSubtitle[]>();
      for (const track of ranked) {
        const candidate = playerSubtitleForTrack(track, displayNames);
        if (!candidate) continue;
        const existing = candidatesByLang.get(candidate.language) ?? [];
        if (existing.length < 4 && !existing.some((entry) => entry.id === candidate.id)) {
          candidatesByLang.set(candidate.language, [...existing, candidate]);
        }
      }
      const cache = readSubtitleSyncCache();
      const prepared: ExternalSubtitle[] = [];
      for (const candidates of candidatesByLang.values()) {
        const choice = pickReleaseTrack(candidates, failedCaptionIds.current, explicitCaptionRef.current, (track) => {
          const key = syncKey(track);
          return key ? timingRef.current.get(key) ?? cache[key] : undefined;
        });
        if (choice) prepared.push(choice);
      }
      subtitleCandidatesByLangRef.current = candidatesByLang;
      // Reserve places for English and the viewer's preferred language
      // without reordering the provider's menu.
      const preferred = captionPrefs.language && captionLanguage(captionPrefs.language);
      const keep = prepared.filter((track) => isEnglish(track.language) || track.language === preferred);
      const others = prepared.filter((track) => !keep.includes(track)).slice(0, MAX_SUBTITLE_LANGUAGES - keep.length);
      setExternalTracks(prepared.filter((track) => keep.includes(track) || others.includes(track)));
    };
    void queryClient.fetchQuery(streamQueries.subtitles(mediaType, imdbId, season, episode))
      .then((tracks) => { general = tracks; publish(); })
      .catch(() => { if (!cancelled && !exact.length) setExternalTracks([]); });
    if (subtitleMatch) {
      void queryClient.fetchQuery(streamQueries.subtitles(mediaType, imdbId, season, episode, subtitleMatch))
        .then((tracks) => { exact = tracks; publish(); })
        .catch(() => undefined);
    }
    return () => {
      cancelled = true;
    };
  }, [mediaType, imdbId, season, episode, subtitleMatch, playingRelease, videoFps]);

  function handleUnavailableSubtitle(id: string) {
    if (id !== activeSubtitleId) return;
    const track = subtitleTracks.find((entry) => entry.id === id);
    if (!track) return;
    failedCaptionIds.current.add(id);
    const alternate = fileTracks.find((entry) => entry.language === track.language && !failedCaptionIds.current.has(entry.id));
    if (alternate && track.loadWindow) {
      explicitCaptionRef.current = alternate.id;
      setActiveSubtitleId(alternate.id);
      return;
    }
    const fallback = subtitleCandidatesByLangRef.current.get(track.language)
      ?.find((entry) => !failedCaptionIds.current.has(entry.id));
    if (!fallback) return;
    explicitCaptionRef.current = fallback.id;
    setExternalTracks((current) => replaceSubtitleTrack(current, fallback));
    setActiveSubtitleId(fallback.id);
  }

  function syncKey(track: PlayerSubtitle) {
    if (!activeInfoHashRef.current) return null;
    return `v2:${activeInfoHashRef.current}:${activeFileIndexRef.current}:${activeAudioIndexRef.current ?? 'default'}:${track.id}`;
  }

  async function runAutoSync(reason: SubtitleSyncReason, retryIndex = 0) {
    if (status !== 'ready' || activeSubtitleId == null) return;
    const session = sessionRef.current;
    if (!session) return;
    if (manualOffsetRef.current && reason !== 'manual') return;
    const activeTrack = subtitleTracks.find((track) => track.id === activeSubtitleId);
    if (!activeTrack) return;

    const cacheKey = syncKey(activeTrack);
    const rankedCandidates = subtitleCandidatesByLangRef.current.get(activeTrack.language) ?? [];

    if (reason === 'enable' && cacheKey) {
      const legacyKey = `${activeInfoHashRef.current}:${activeFileIndexRef.current}:${activeTrack.language}`;
      const cache = readSubtitleSyncCache();
      const legacy = cache[legacyKey];
      const cached = timingRef.current.get(cacheKey) ?? cache[cacheKey] ?? (legacy?.manual ? legacy : null);
      if (cached?.trackId === activeTrack.id && (cached.manual || (!activeTrack.hashMatch && !activeTrack.loadWindow))) {
        setSubtitleOffset(cached.offsetSeconds);
        manualOffsetRef.current = Boolean(cached.manual);
        setSubtitleSyncState(cached.manual ? 'idle' : 'synced');
        return;
      }
    }
    if (activeTrack.loadWindow) return;

    syncAbortRef.current?.abort();
    if (syncRetryTimerRef.current != null) {
      window.clearTimeout(syncRetryTimerRef.current);
      syncRetryTimerRef.current = null;
    }
    const controller = new AbortController();
    syncAbortRef.current = controller;
    const duration = videoDurationHint ?? lastDurationRef.current;
    const exact = activeTrack.hashMatch && reason !== 'manual';
    if (exact) {
      if (rankedCandidates.length < 2) return;
      const cues = await loadSubtitleCues(activeTrack.src);
      if (controller.signal.aborted || !sparseCaptions(cues.length, duration)) return;
    }
    if (reason === 'enable' || reason === 'manual') setSubtitleSyncState('syncing');

    const candidates: ExternalSubtitle[] = [activeTrack];
    for (const candidate of rankedCandidates) {
      if (candidates.length >= 3) break;
      if (!failedCaptionIds.current.has(candidate.id) && !candidates.some((track) => track.id === candidate.id)) candidates.push(candidate);
    }

    const loaded = await Promise.all(
      candidates.map(async (track) => {
        const cues = await loadSubtitleCues(track.src);
        const rescaled = rescaleSubtitleCues(cues, track.fps, videoFps);
        return {
          id: track.id,
          cues: rescaled.map((cue) => ({
            start: cue.start,
            end: cue.end,
            nonSpeech: isNonSpeechCue(cue.text),
          })),
        };
      }),
    );
    if (controller.signal.aborted) return;
    const syncPayload = fullCaptionAlternatives(loaded.filter((track) => track.cues.length > 0), duration);
    const replacement = syncPayload[0] && candidates.find((track) => track.id === syncPayload[0].id);
    if (replacement && replacement.id !== activeTrack.id) {
      failedCaptionIds.current.add(activeTrack.id);
      explicitCaptionRef.current = replacement.id;
      setExternalTracks((current) => replaceSubtitleTrack(current, replacement));
      setActiveSubtitleId(replacement.id);
      return;
    }
    if (exact || syncPayload.length === 0) {
      setSubtitleSyncState((previous) => (previous === 'syncing' ? 'idle' : previous));
      return;
    }

    const result = await syncSessionSubtitles(
      session.connection,
      session.id,
      {
        positionSeconds: lastPositionRef.current,
        maxOffsetSeconds: lastPositionRef.current < 180 ? 120 : 60,
        candidates: syncPayload,
      },
      controller.signal,
    );
    if (controller.signal.aborted) return;

    if (result) {
      const snapped = Math.abs(result.offsetSeconds) < 0.08 ? 0 : Math.round(result.offsetSeconds * 100) / 100;
      const winningTrack = candidates.find((track) => track.id === result.trackId);
      if (!winningTrack) return;
      if (result.trackId !== activeTrack.id) {
        explicitCaptionRef.current = result.trackId;
        setExternalTracks((current) => replaceSubtitleTrack(current, winningTrack));
        setActiveSubtitleId(result.trackId);
      }
      setSubtitleOffset(snapped);
      manualOffsetRef.current = false;
      setSubtitleSyncState('synced');
      const winningKey = syncKey(winningTrack);
      if (winningKey) {
        const entry = { trackId: result.trackId, offsetSeconds: snapped, manual: false, at: Date.now() };
        timingRef.current.set(winningKey, entry);
        writeSubtitleSyncCacheEntry(winningKey, entry);
      }
      shipClientLog(session.connection, 'info', 'subtitle_synced', {
        reason,
        language: activeTrack.language,
        offset_seconds: snapped,
        confidence: Math.round(result.confidence * 100) / 100,
        switched_track: result.trackId !== activeTrack.id,
      });
      return;
    }

    if ((reason === 'enable' || reason === 'retry') && retryIndex < SUBTITLE_SYNC_RETRY_MS.length) {
      const delay = SUBTITLE_SYNC_RETRY_MS[retryIndex];
      syncRetryTimerRef.current = window.setTimeout(() => {
        syncRetryTimerRef.current = null;
        void runAutoSyncRef.current('retry', retryIndex + 1);
      }, delay);
      setSubtitleSyncState('idle');
    } else if (reason === 'manual') {
      setSubtitleSyncState('failed');
    } else {
      setSubtitleSyncState((previous) => (previous === 'syncing' ? 'idle' : previous));
    }
  }
  runAutoSyncRef.current = runAutoSync;

  useEffect(() => {
    manualOffsetRef.current = false;
    setSubtitleOffset(0);
    setSubtitleSyncState('idle');
  }, [activeSubtitleId]);

  const selectedCaption = subtitleTracks.find((track) => track.id === activeSubtitleId);
  useEffect(() => {
    if (status !== 'ready' || !selectedCaption) return;
    void runAutoSyncRef.current('enable');
    return () => {
      syncAbortRef.current?.abort();
      syncAbortRef.current = null;
      if (syncRetryTimerRef.current != null) {
        window.clearTimeout(syncRetryTimerRef.current);
        syncRetryTimerRef.current = null;
      }
    };
  }, [status, selectedCaption, videoFps, videoUrl]);

  const handleManualSubtitleOffset = useCallback(
    (nextOffset: number) => {
      const rounded = Math.round(nextOffset * 100) / 100;
      manualOffsetRef.current = true;
      setSubtitleOffset(rounded);
      setSubtitleSyncState('idle');
      syncAbortRef.current?.abort();
      syncAbortRef.current = null;
      if (syncRetryTimerRef.current != null) {
        window.clearTimeout(syncRetryTimerRef.current);
        syncRetryTimerRef.current = null;
      }
      const activeTrack = subtitleTracks.find((track) => track.id === activeSubtitleId);
      const key = activeTrack && syncKey(activeTrack);
      if (activeSubtitleId != null && key) {
        const entry = { trackId: activeSubtitleId, offsetSeconds: rounded, manual: true, at: Date.now() };
        timingRef.current.set(key, entry);
        writeSubtitleSyncCacheEntry(key, entry);
      }
    },
    [activeSubtitleId, subtitleTracks],
  );

  const savePlaybackProgress = useCallback(
    (
      positionSeconds: number,
      durationSeconds: number,
      watchedDeltaSeconds: number,
      sessionStarted: boolean,
      persistNow = false,
    ) => {
      // Unmount / source teardown can report zero. That must not
      // rewind the last trusted playhead we already persisted. A session
      // start at 0 after resume still needs to reach Core — keep the
      // stored playhead instead of dropping the tick.
      if (lastPositionRef.current > 5 && positionSeconds + 1.5 < lastPositionRef.current) {
        if (!sessionStarted && !persistNow) return;
        positionSeconds = lastPositionRef.current;
        durationSeconds = lastDurationRef.current || durationSeconds;
      }
      if (
        lastPositionRef.current - positionSeconds > BACKWARD_JUMP_LOG_SECONDS
        && playbackConnection.current
      ) {
        shipClientLog(playbackConnection.current, 'warn', 'position_jump_back', {
          from: Math.round(lastPositionRef.current),
          to: Math.round(positionSeconds),
          session_started: sessionStarted,
          persist_now: persistNow,
        });
      }
      lastPositionRef.current = positionSeconds;
      lastDurationRef.current = durationSeconds;
      const progressUpdatedAt = savePlayhead(itemKey, positionSeconds, durationSeconds, activeInfoHashRef.current);
      unsavedWatchSeconds.current += Math.max(0, watchedDeltaSeconds);
      if (sessionWatch.current.key !== itemKey) sessionWatch.current = { key: itemKey, seconds: 0 };
      sessionWatch.current.seconds += Math.max(0, watchedDeltaSeconds);
      const connection = playbackConnection.current;
      if (!connection) return;
      const now = performance.now();
      if (!sessionStarted && !persistNow && now - lastCoreSaveRef.current < CORE_PROGRESS_MS) {
        return;
      }
      lastCoreSaveRef.current = now;
      const update = {
        key: itemKey,
        mediaId,
        mediaType,
        imdbId,
        title,
        subtitle,
        posterPath,
        backdropPath,
        logoPath,
        season: season ?? null,
        episode: episode ?? null,
        positionSeconds,
        durationSeconds,
        progressUpdatedAt,
        progressDeviceId: playheadDeviceId(),
        watchedDeltaSeconds: unsavedWatchSeconds.current,
        sessionWatchSeconds: sessionWatch.current.seconds,
        sessionStarted,
        watchHref: `/watch/${mediaType}/${mediaId}${season != null && episode != null ? `?season=${season}&episode=${episode}` : ''}`,
        detailHref: backHref,
      };
      unsavedWatchSeconds.current = 0;
      saveChainRef.current = progressWriterRef.current!.enqueue(update);

    },
    [
      itemKey,
      mediaId,
      mediaType,
      imdbId,
      title,
      subtitle,
      posterPath,
      backdropPath,
      logoPath,
      season,
      episode,
      backHref,
      refreshLibrary,
    ],
  );

  const recordSeekIntent = useCallback((targetSeconds: number) => {
    stallsRef.current = [];
    if (bufferingSinceRef.current != null) bufferingSinceRef.current = performance.now();
    // Record intentional rewinds before the asynchronous seek starts.
    const from = lastPositionRef.current;
    if (from - targetSeconds > BACKWARD_JUMP_LOG_SECONDS && playbackConnection.current) {
      shipClientLog(playbackConnection.current, 'info', 'seek_back', {
        from: Math.round(from),
        to: Math.round(targetSeconds),
      });
    }
    if (Math.abs(targetSeconds - from) > 90 && !manualOffsetRef.current && activeSubtitleId != null) {
      syncAbortRef.current?.abort();
      if (syncRetryTimerRef.current != null) window.clearTimeout(syncRetryTimerRef.current);
      syncRetryTimerRef.current = window.setTimeout(() => {
        syncRetryTimerRef.current = null;
        void runAutoSyncRef.current('seek');
      }, 3_500);
    }
    lastPositionRef.current = targetSeconds;
    savePlaybackProgress(targetSeconds, lastDurationRef.current || videoDurationHint || 0, 0, false, true);
  }, [activeSubtitleId, itemKey, savePlaybackProgress, videoDurationHint]);

  const persistLastPlayhead = useCallback(() => {
    playerFlushRef.current?.();
    const duration = lastDurationRef.current || videoDurationHint || 0;
    if (lastPositionRef.current > 0 && duration > 0) {
      savePlaybackProgress(lastPositionRef.current, duration, 0, false, true);
    }
  }, [savePlaybackProgress, videoDurationHint]);

  const persistLastPlayheadRef = useRef(persistLastPlayhead);
  persistLastPlayheadRef.current = persistLastPlayhead;
  const refreshLibraryRef = useRef(refreshLibrary);
  refreshLibraryRef.current = refreshLibrary;

  const finishPlayback = useCallback(async () => {
    persistLastPlayhead();
    const idle = progressWriterRef.current?.whenIdle() ?? saveChainRef.current;
    const saved = idle.then(() => refreshLibrary());
    const giveUp = new Promise<void>((resolve) => {
      window.setTimeout(resolve, 1500);
    });
    await Promise.race([saved, giveUp]);
  }, [persistLastPlayhead, refreshLibrary]);

  // Leaving cancels any start sequence still buffering, then waits for the
  // last playhead to reach Core so Continue Watching is current on arrival.
  useEffect(
    () => () => {
      startAbortRef.current?.abort();
      releaseSession();
      persistLastPlayheadRef.current();
      void (progressWriterRef.current?.whenIdle() ?? Promise.resolve()).then(() => {
        void refreshLibraryRef.current();
      });
    },
    [],
  );

  // Back leaves playback for Home from a service catalogue, or returns to
  // the recorded origin from other pages. Direct watch links go to title info.
  const goBack = useCallback(() => {
    void finishPlayback().finally(() => {
      const origin = watchOrigin();
      if (origin?.startsWith('/services/')) navigate('/', { replace: true });
      else navigate(origin ?? backHref);
      resetWindowScroll();
      requestAnimationFrame(resetWindowScroll);
    });
  }, [navigate, backHref, finishPlayback]);

  // The credits prompt's Next episode: flush this episode's progress first,
  // same as any other way of leaving the player.
  const goToNextEpisode = useCallback(() => {
    if (!nextEpisode) return;
    const target = nextEpisode;
    void finishPlayback().finally(() => {
      navigate(`/watch/tv/${mediaId}?season=${target.season}&episode=${target.episode}`, {
        state: { continuedEpisode: true },
      });
    });
  }, [nextEpisode, finishPlayback, navigate, mediaId]);

  // The credits window marks the title watched: persist the playhead at the
  // end so a movie leaves Continue Watching and a show's resume resolves to
  // the next episode. Reporting the end is idempotent — the stale-position
  // guard keeps later ticks at the end too.
  const markDoneAtCredits = useCallback(() => {
    const duration = lastDurationRef.current || videoDurationHint || 0;
    if (duration <= 0) return;
    savePlaybackProgress(duration, duration, 0, false, true);
  }, [videoDurationHint, savePlaybackProgress]);

  // Once this episode is actually loaded — even if play() never starts —
  // touch its history row so the title button reads Continue Sx Ex.
  useEffect(() => {
    if (status !== 'ready' || mediaType !== 'tv') return;
    if (season == null || episode == null) return;
    if (claimedReadyKey.current === itemKey) return;
    claimedReadyKey.current = itemKey;
    // start() already reconciled Core and local progress. A second library
    // fetch here can arrive after a seek and overwrite the user's new time.
    savePlaybackProgress(
      lastPositionRef.current,
      lastDurationRef.current || videoDurationHint || 1,
      0,
      false,
      true,
    );
  }, [status, mediaType, season, episode, itemKey, videoDurationHint, savePlaybackProgress]);

  useEffect(() => {
    const onKeyDown = (event: KeyboardEvent) => {
      if (event.key !== 'Escape') return;
      if (document.fullscreenElement) return;
      goBack();
    };
    window.addEventListener('keydown', onKeyDown);
    return () => window.removeEventListener('keydown', onKeyDown);
  }, [goBack]);

  function backups(list = sources) {
    return playbackBackups(list, activeSourceRef.current?.infoHash, failedSourcesRef.current, audioTargetRef.current);
  }

  // A source died mid-play. Start a fresh race at the last position.
  function failOver() {
    const failed = activeSourceRef.current;
    if (failed) {
      failedSourcesRef.current.add(failed.infoHash);
      forgetSource(itemKey, failed.infoHash);
    }
    const remaining = backups();
    if (playbackConnection.current) {
      shipClientLog(
        playbackConnection.current,
        'warn',
        'source_failed',
        {
          failed_name: failed?.name,
          failed_title: failed?.title,
          next_index: remaining.length ? sources.indexOf(remaining[0]) : undefined,
          total: sources.length,
          resume_at: lastPositionRef.current || undefined,
        },
      );
    }
    if (remaining.length > 0) {
      void start(remaining, 0, true, lastPositionRef.current);
    } else {
      // A remembered source can fail before its alternatives have
      // arrived. Wait for that existing lookup before giving up.
      const attempt = attemptRef.current;
      void (sourceRefreshRef.current ?? Promise.resolve(sources)).then((available) => {
        if (attemptRef.current !== attempt || startAbortRef.current?.signal.aborted) return;
        const alternatives = backups(available);
        if (alternatives.length > 0) {
          setSources(alternatives);
          void start(alternatives, 0, true, lastPositionRef.current);
        } else {
          setStatus('error');
          setError('None of the suitable sources could be played in this browser.');
        }
      });
    }
  }

  // A remembered or top-ranked source can be alive but useless: one peer
  // trickling far below the video's bitrate leaves the viewer on a spinner
  // indefinitely, at startup or mid-play, or stopping every few seconds.
  // An advancing playhead can prepare one alternative. Only switch during
  // a confirmed wait with no playable lead and an eligible alternative.
  //
  // While the viewer waits it also asks whether Core has given up on the
  // source: Core fails a session after two minutes without data, but
  // hls.js keeps retrying its segment and never tells the page (The
  // Outsider S01E02, 2026-10-22: eight minutes on a dead session). A
  // failed session recovers like a player error.
  async function checkStarved(session: { connection: LocalEngineConnection; id: string }, backupAt?: number) {
    if (userPausedRef.current || cacheClearingRef.current) return;
    const since = bufferingSinceRef.current;
    if (since == null) {
      // Only prepare a fallback. The current release keeps playing, even
      // if this request completes before its swarm starts sending again.
      if (!backupAt || !activeAutoRef.current || warmedBackupRef.current === session.id) return;
      const [backup] = backups();
      if (!backup) return;
      warmedBackupRef.current = session.id;
      void prefetchSource(session.connection, {
        magnet: buildMagnet(backup),
        mediaKey: itemKey,
        title,
        fileIndex: backup.fileIdx,
        resumeSeconds: Math.max(0, backupAt - 1),
        hevc: supportsHevcRemux(),
        transcodeVideo: needsHevcConversion(backup),
      });
      return;
    }
    const history = stallsRef.current;
    const sessionStatus = await getSession(session.connection, session.id).catch(() => null);
    if (sessionRef.current !== session || userPausedRef.current || bufferingSinceRef.current !== since
      || history !== stallsRef.current || cacheClearingRef.current) return;
    if (sessionStatus?.phase === 'failed') {
      void recoverSession(session);
      return;
    }
    if (!activeAutoRef.current || !backups().length) return;
    const torrent = sessionStatus?.torrent;
    if (!torrent || torrent.finished) return;
    const duration = sessionStatus?.durationSeconds || lastDurationRef.current;
    const fileBytes = sessionStatus.fileBytes || activeSourceRef.current?.sizeBytes || torrent.totalBytes;
    if (!duration || !fileBytes) return;
    // downloadMbps is rqbit's MiB/s.
    const neededMbps = fileBytes / duration / (1024 * 1024);
    const now = performance.now();
    const stalls = [...history, { start: since, end: null }];
    const reason = starvationReason(stalls, now, torrent.downloadMbps, neededMbps, sessionStatus.remux);
    if (!reason) return;
    bufferingSinceRef.current = null;
    stallsRef.current = [];
    shipClientLog(session.connection, 'warn', 'source_starved', {
      download_mbps: torrent.downloadMbps,
      needed_mbps: neededMbps,
      peers: torrent.peers,
      waited_ms: Math.round(now - since),
      stalled_ms: Math.round(stalledWithin(stalls, now)),
      core_ready_ahead_seconds: sessionStatus.remux?.readyAheadSeconds,
      position: Math.round(lastPositionRef.current) || undefined,
      stuck: reason === 'stuck' || undefined,
    });
    failOver();
  }

  // A session-backed player gave up. Ask Core before blaming the source:
  // Core restarting (session unknown) or a player-side hiccup on a healthy
  // session resumes the same source in place; only a source Core itself
  // failed moves down the list.
  async function recoverSession(
    session: { connection: LocalEngineConnection; id: string },
    failure?: PlayerFailure,
    gone = false,
  ) {
    if (sessionRef.current?.id !== session.id || cacheClearingRef.current || recoveringRef.current === session.id) return;
    if (userPausedRef.current) {
      pendingRecoveryRef.current = { id: session.id, failure, gone };
      return;
    }
    recoveringRef.current = session.id;
    const attempt = attemptRef.current;
    let sessionStatus: PlaybackSessionStatus | null = null;
    if (!gone) {
      try {
        sessionStatus = await getSession(session.connection, session.id);
      } catch (reason) {
        gone = reason instanceof SessionGoneError;
      }
    }
    if (attemptRef.current !== attempt || sessionRef.current?.id !== session.id) return;
    if (userPausedRef.current) {
      recoveringRef.current = null;
      pendingRecoveryRef.current = { id: session.id, failure, gone };
      return;
    }
    shipClientLog(session.connection, 'warn', 'session_error', {
      gone,
      phase: sessionStatus?.phase,
      code: sessionStatus?.error?.code,
      error: sessionStatus?.error?.message,
      starved_seconds: sessionStatus?.remux?.starvedSeconds ?? undefined,
      position: lastPositionRef.current || undefined,
      player_decode: failure?.decode || undefined,
      player_error: failure?.detail,
      video_transcode: sessionStatus?.videoTranscode || undefined,
    });
    // The browser could not decode this file's picture. Restarting it as
    // is fails the same way, so the same source comes back re-encoded.
    const active = activeSourceRef.current;
    if (failure?.decode && sessionStatus?.phase === 'ready' && !sessionStatus.videoTranscode && active) {
      reencodingRef.current.add(streamKey(active));
      rememberReencode(active);
      const index = sources.findIndex((stream) => streamKey(stream) === streamKey(active));
      if (index >= 0) {
        void start(sources, index, activeAutoRef.current, lastPositionRef.current);
        return;
      }
    }
    const healthy = gone || (sessionStatus?.phase === 'ready' && !failure?.decode);
    const now = Date.now();
    const key = activeKey ?? '';
    const recoveries =
      recoveriesRef.current?.key === key && now - recoveriesRef.current.since < RECOVERY_WINDOW_MS
        ? recoveriesRef.current
        : { key, count: 0, since: now };
    if (healthy && recoveries.count < RECOVERY_LIMIT) {
      recoveriesRef.current = { ...recoveries, count: recoveries.count + 1 };
      const index = sources.findIndex((stream) => streamKey(stream) === activeKey);
      // An expired session says nothing about source health. Reopen the
      // exact file and keep the viewer's manual/automatic selection policy.
      const list = index < 0 && active ? [active, ...sources] : sources;
      void start(list, Math.max(0, index), activeAutoRef.current, lastPositionRef.current);
      return;
    }
    failOver();
  }

  const originalCode = audioCode(originalLanguage);
  const activeAudio = playingAudio?.language === DUB_LANGUAGE ? 'dub'
    : playingAudio?.language === originalCode ? 'original' : undefined;

  // Keep the playing session (and its heartbeat) until the replacement is
  // ready with the requested dialogue. A failed switch is non-destructive.
  async function switchAudio(next: AudioChoice) {
    const current = sessionRef.current;
    const active = activeSourceRef.current;
    if (!current || !active) return;
    if (next === activeAudio) {
      // Choosing the playing language again cancels a pending change.
      switchAbortRef.current?.abort();
      switchAbortRef.current = null;
      setAudioNotice(null);
      return;
    }
    const target = audioTargetFor(next, originalLanguage);
    const wanted = sessionAudioLanguage(target);
    if (!wanted) return;
    const sameFile = hasDialogue(playingAudio?.tracks ?? [], wanted);
    const { connection } = current;
    switchAbortRef.current?.abort();
    const abort = new AbortController();
    switchAbortRef.current = abort;
    const unavailable = `${languageName(wanted) ?? 'Requested'} audio couldn’t be started. Keeping the current audio.`;
    setAudioNotice(`Switching to ${languageName(wanted) ?? 'original'} audio…`);
    const timer = window.setTimeout(() => {
      if (switchAbortRef.current !== abort) return;
      abort.abort();
      setAudioNotice(unavailable);
    }, AUDIO_SWITCH_MS);
    try {
      const discovered = foundRef.current ?? Promise.resolve([] as Stream[]);
      // A confirmed track on this file needs no discovery, even on a cold resume.
      const ranked = sameFile ? [active] : rankForPlayback(
        (await discovered).filter((stream) => (stream.infoHash !== active.infoHash
          || (stream.fileIdx != null && stream.fileIdx !== active.fileIdx))
          && !failedSourcesRef.current.has(stream.infoHash)),
        dialogueSources.current.get(wanted) ?? null, connection,
        { originalLanguage, audio: target, season, episode, strictAudio: true },
      );
      if (abort.signal.aborted || sessionRef.current !== current) return;
      if (!ranked.length) {
        setAudioNotice(unavailable);
        return;
      }
      playerFlushRef.current?.();
      const started = await raceSessions({
        connection,
        list: ranked,
        startIndex: 0,
        auto: !sameFile,
        switchable: sameFile ? activeAutoRef.current : true,
        startAtFor: () => lastPositionRef.current,
        abort,
        stale: () => abort.signal.aborted,
        handoff: {
          target,
          commit: () => {
            // The viewer may have paused, resumed or sought during discovery.
            playerFlushRef.current?.();
            const paused = userPausedRef.current;
            const position = lastPositionRef.current;
            switchAbortRef.current = null;
            startAbortRef.current?.abort();
            startAbortRef.current = abort;
            attemptRef.current += 1;
            releaseSession();
            userPausedRef.current = paused;
            setStartPaused(paused);
            setDownloadedRanges(null);
            bufferingSinceRef.current = null;
            bufferingStatusRef.current = null;
            stallsRef.current = [];
            recoveriesRef.current = null;
            audioTargetRef.current = target;
            saveAudioChoice(mediaType, mediaId, next);
            setSources(ranked);
            const refreshed = discovered.then((found) => rankForPlayback(
              found, sameFile ? active : null, connection, { originalLanguage, audio: target, season, episode },
            ));
            sourceRefreshRef.current = refreshed;
            void refreshed.then((list) => {
              if (abort.signal.aborted) return;
              setSources(sameFile ? [active, ...list.filter((stream) => stream.infoHash !== active.infoHash)] : list);
            });
            shipClientLog(connection, 'info', 'audio_switched', {
              choice: next, same_file: sameFile, position: Math.round(position), paused,
            });
            return position;
          },
        },
      });
      if (!started && !abort.signal.aborted) setAudioNotice(unavailable);
    } finally {
      window.clearTimeout(timer);
      if (switchAbortRef.current === abort) switchAbortRef.current = null;
    }
  }

  useEffect(() => {
    if (!audioNotice || (switchAbortRef.current && !switchAbortRef.current.signal.aborted)) return;
    const timer = window.setTimeout(() => setAudioNotice(null), AUDIO_NOTICE_MS);
    return () => window.clearTimeout(timer);
  }, [audioNotice]);

  const originalName = languageName(originalLanguage) ?? 'Original';
  const audioOptions = offersDub(originalLanguage)
    && (hasDialogue(playingAudio?.tracks ?? [], DUB_LANGUAGE)
      || dialogueSources.current.has(DUB_LANGUAGE) || dubCandidates.some((key) => key !== activeKey))
    ? [
        { value: 'original', label: `${originalName} (original)` },
        { value: 'dub', label: 'English' },
      ]
    : undefined;

  const backdrop = backdropUrl(backdropPath, 'w780');
  const busy = status === 'loading' || status === 'starting';

  return (
    <div className="fixed inset-0 flex flex-col bg-black">
      {videoUrl && status === 'ready' ? (
        <div className="relative min-h-0 flex-1">
          <VideoPlayer
          key={videoUrl}
          startPaused={startPaused}
          soundRef={soundRef}
          fullscreenTargetRef={fullscreenTargetRef}
          topRightControls={(() => {
            const hasEpisodes = mediaType === 'tv' && season != null && episode != null && Boolean(seasons?.length);
            if (!hasEpisodes) return null;
            return (
              <>
                <PlayerEpisodes
                  showId={mediaId}
                  seasons={seasons!}
                  season={season!}
                  episode={episode!}
                  open={episodesOpen}
                  onOpen={() => setEpisodesOpen(true)}
                  onClose={() => setEpisodesOpen(false)}
                  onNavigate={() => {
                    playerFlushRef.current?.();
                    setEpisodesOpen(false);
                  }}
                />
              </>
            );
          })()}
          menuOpen={episodesOpen}
          src={videoUrl}
          hls={videoIsHls}
          durationHint={videoDurationHint}
          title={title}
          subtitle={subtitle}
          logoPath={logoPath}
          backHref={backHref}
          onBack={goBack}
          onPickSubtitle={pickSubtitle}
          onSubtitleUnavailable={handleUnavailableSubtitle}
          onEnableCaptions={enableCaptions}
          captionSize={captionPrefs.size}
          onPickCaptionSize={(size: CaptionSize) => updateCaptionPrefs({ size })}
          captionColor={captionPrefs.color}
          onPickCaptionColor={(color: CaptionColor) => updateCaptionPrefs({ color })}
          subtitles={subtitleTracks}
          activeSubtitleId={activeSubtitleId}
          subtitleOffset={subtitleOffset}
          onSubtitleOffsetChange={handleManualSubtitleOffset}
          subtitleSyncState={subtitleSyncState}
          onResyncSubtitles={() => {
            manualOffsetRef.current = false;
            void runAutoSync('manual');
          }}
          videoFps={videoFps}
          initialTime={resumeAt}
          onPlaybackProgress={savePlaybackProgress}
          downloadedRanges={downloadedRanges}
          reencoding={reencoding}
          onUserPauseChange={(paused) => {
            userPausedRef.current = paused;
            const pending = pendingRecoveryRef.current;
            const session = sessionRef.current;
            if (!paused && session && pending?.id === session.id) {
              pendingRecoveryRef.current = null;
              void recoverSession(session, pending.failure, pending.gone);
            } else {
              beatRef.current();
            }
          }}
          onPlaying={() => {
            if (activeSourceRef.current && rememberableRef.current) {
              rememberSource(itemKey, activeSourceRef.current);
              if (mediaType === 'tv') rememberShowSource(mediaId, activeSourceRef.current);
            }
            reportFirstFrame();
          }}
          flushRef={playerFlushRef}
          introWindow={playerSkips?.intro ?? null}
          recapWindow={playerRecap}
          skipRecapOnEntry={continuedEpisode}
          introAutoSkipEligible={introAutoSkipEligible(mediaType, episode)}
          creditsWindow={playerEnd?.window ?? null}
          creditsKind={playerEnd?.kind ?? 'credits'}
          onNextEpisode={nextEpisode ? goToNextEpisode : undefined}
          onCreditsReached={markDoneAtCredits}
          sections={playerSkips?.sections}
          onSeekIntent={recordSeekIntent}
          audioOptions={audioOptions}
          activeAudio={activeAudio}
          onPickAudio={(value) => void switchAudio(value === 'dub' ? 'dub' : 'original')}
          onError={(failure) => {
            if (cacheClearingRef.current) return;
            const session = sessionRef.current;
            if (session) {
              void recoverSession(session, failure);
              return;
            }
            failOver();
          }}
          onStall={reportStall}
          onBufferError={reportBufferError}
          onBuffering={(buffering) => {
            if (buffering && bufferingSinceRef.current == null) {
              const session = sessionRef.current;
              bufferingStatusRef.current = session
                ? getSession(session.connection, session.id).catch(() => null)
                : null;
              if (session && warmedBackupRef.current === session.id) {
                // Recheck at the current playhead once a real wait is
                // visible instead of adding up to a heartbeat of latency.
                const at = performance.now();
                bufferingSinceRef.current = at;
                window.setTimeout(() => {
                  if (sessionRef.current === session && bufferingSinceRef.current === at) beatRef.current();
                }, 1_100);
              }
            }
            bufferingSinceRef.current = buffering ? bufferingSinceRef.current ?? performance.now() : null;
            if (!buffering) warmNextEpisode();
          }}
          />
          {audioNotice ? (
            <div
              role="status"
              className="pointer-events-none absolute left-1/2 top-6 z-30 -translate-x-1/2 rounded-full bg-black/75 px-5 py-2.5 text-center text-sm text-white shadow-2xl backdrop-blur-md"
            >
              {audioNotice}
            </div>
          ) : null}
        </div>
      ) : (
        <div className="relative flex min-h-0 flex-1 items-center justify-center overflow-hidden px-6">
          {backdrop ? (
            <img
              src={backdrop}
              alt=""
              className="absolute inset-0 h-full w-full scale-105 object-cover opacity-20 blur-2xl"
            />
          ) : null}
          <div className="absolute inset-0 bg-linear-to-t from-black via-black/60 to-black/80" />

          <button
            type="button"
            onClick={goBack}
            aria-label="Go back"
            className="absolute left-6 top-6 z-50 flex cursor-pointer items-center text-white transition-colors hover:text-white/80 sm:left-10 sm:top-10"
          >
            <IoIosArrowBack size={26} className="drop-shadow-[0_1px_2px_rgba(0,0,0,0.8)]" />
          </button>

          <div className="relative flex w-full max-w-xl flex-col items-center text-center">
            <LogoLoader
              title={title}
              progress={busy ? Math.min(progress, 1) : null}
              logoPath={logoPath}
            />

            {busy ? (
              audioNotice ? <p className="mt-9 text-sm leading-6 text-white/70">{audioNotice}</p> : null
            ) : (
              <>
                <p className="mt-9 leading-7 text-white/80">{error}</p>
                <div className="mt-6 flex flex-wrap items-center justify-center gap-3">
                  {needsCore ? (
                    <button
                      type="button"
                      onClick={core.openSettings}
                      className="flex h-12 cursor-pointer items-center justify-center rounded-full bg-white px-7 font-semibold text-black transition-colors hover:bg-white/85"
                    >
                      Core settings
                    </button>
                  ) : null}
                  {sources.length > 0 ? (
                    <button
                      type="button"
                      onClick={() => {
                        cacheClearingRef.current = false;
                        failedSourcesRef.current.clear();
                        void start(sources, 0, true);
                      }}
                      className="flex h-12 cursor-pointer items-center justify-center rounded-full bg-control px-7 font-semibold text-white transition-colors hover:bg-control-hover"
                    >
                      Try again
                    </button>
                  ) : null}
                  <Link
                    href={backHref}
                    className="flex h-12 cursor-pointer items-center justify-center rounded-full bg-control px-7 font-semibold text-white transition-colors hover:bg-control-hover"
                  >
                    Back to details
                  </Link>
                </div>
              </>
            )}
          </div>
        </div>
      )}

    </div>
  );
}

function PlayerEpisodes({
  showId,
  seasons,
  season,
  episode,
  open,
  onOpen,
  onClose,
  onNavigate,
}: {
  showId: number;
  seasons: SeasonSummary[];
  season: number;
  episode: number;
  open: boolean;
  onOpen: () => void;
  onClose: () => void;
  onNavigate: () => void;
}) {
  const triggerRef = useRef<HTMLButtonElement>(null);
  const drawerRef = useRef<HTMLDialogElement>(null);
  const wasOpenRef = useRef(false);
  const [selectedSeason, setSelectedSeason] = useState(season);
  const { library } = useCore();
  // Ungated: the current season is usually warm from the mount prefetch, and
  // switching seasons in the drawer fetches that season on demand.
  const episodes = useQuery(tmdbQueries.season(showId, selectedSeason));

  useEffect(() => setSelectedSeason(season), [season]);

  useDrawerDialog(drawerRef, open);
  useEffect(() => {
    if (!open && wasOpenRef.current) triggerRef.current?.focus();
    wasOpenRef.current = open;
  }, [open]);

  return (
    <>
      <button
        type="button"
        ref={triggerRef}
        aria-label="Episodes"
        aria-haspopup="dialog"
        aria-expanded={open}
        onClick={onOpen}
        className="pointer-events-auto absolute right-4 top-4 z-20 flex h-10 cursor-pointer w-10 items-center justify-center rounded-full bg-black/55 text-white backdrop-blur-md transition-colors hover:bg-black/80 sm:right-6 sm:top-6"
      >
        <LuGalleryVerticalEnd size={21} />
      </button>
      {createPortal(
        <dialog
          ref={drawerRef}
          data-player-episodes
          data-side="right"
          onCancel={(event) => { event.preventDefault(); onClose(); }}
          onClick={(event) => {
            if (event.target === event.currentTarget) onClose();
          }}
          className="drawer-dialog fixed inset-0 m-0 h-dvh max-h-none w-full max-w-none cursor-auto border-0 bg-transparent p-0 text-white backdrop:bg-black/40"
          role="dialog"
          aria-label="Episodes"
        >
          <section className="drawer-panel ml-auto flex h-dvh w-full max-w-md flex-col overflow-hidden bg-panel shadow-[-24px_0_80px_rgba(0,0,0,0.55)]">
            <div className="flex shrink-0 items-center justify-between border-b border-white/10 px-5 py-5">
              <div className="flex min-w-0 items-center gap-3">
                <h2 className="text-lg font-semibold">Episodes</h2>
                {seasons.length > 1 ? (
                  <Dropdown
                    value={selectedSeason}
                    options={seasons.map((entry) => ({
                      value: entry.seasonNumber,
                      label: entry.name || `Season ${entry.seasonNumber}`,
                    }))}
                    onChange={setSelectedSeason}
                    ariaLabel="Season"
                  />
                ) : null}
              </div>
              <button
                type="button"
                aria-label="Close episodes"
                onClick={onClose}
                className="flex h-10 w-10 shrink-0 items-center justify-center rounded-full bg-control hover:bg-control-hover"
              >
                <IoClose size={22} />
              </button>
            </div>
            <div className="min-h-0 flex-1 overflow-y-auto p-3">
              {episodes.error ? <p className="px-3 py-4 text-faint">Could not load that season.</p> : null}
              {episodes.isPending ? <p className="px-3 py-4 text-faint">Loading episodes…</p> : null}
              <ul className="m-0 list-none space-y-2 p-0">
                {(episodes.data ?? []).map((entry: Episode) => (
                  <EpisodeRow
                    key={entry.id}
                    showId={showId}
                    episode={entry}
                    compact
                    active={entry.seasonNumber === season && entry.episodeNumber === episode}
                    watched={historyForEpisode(
                      library?.history,
                      showId,
                      entry.seasonNumber,
                      entry.episodeNumber,
                    )}
                    onNavigate={onNavigate}
                  />
                ))}
              </ul>
            </div>
          </section>
        </dialog>,
        document.body,
      )}
    </>
  );
}

const MAX_SUBTITLE_LANGUAGES = 18;

function playerSubtitleForTrack(track: SubtitleTrack, displayNames: Intl.DisplayNames): ExternalSubtitle | null {
  let label: string | undefined;
  try {
    label = displayNames.of(track.language);
  } catch {
    // Skip language codes that cannot be presented clearly to viewers.
  }
  if (!label || label.toLowerCase() === track.language.toLowerCase()) return null;
  return {
    id: track.id,
    src: apiUrl(`/api/subtitle-file?url=${encodeURIComponent(track.url)}&enc=2`),
    language: captionLanguage(track.language),
    label,
    hashMatch: track.hashMatch,
    fps: track.hashMatch ? undefined : track.fps,
  };
}

function replaceSubtitleTrack(tracks: ExternalSubtitle[], candidate: ExternalSubtitle): ExternalSubtitle[] {
  const index = tracks.findIndex((track) => track.language === candidate.language);
  if (index === -1) return [...tracks, candidate];
  const next = [...tracks];
  next[index] = candidate;
  return next;
}
