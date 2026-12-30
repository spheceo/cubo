/**
 * Source ranking for playback and previews. Part of the verified-working
 * playback pipeline (see docs/playback.md): direct-play files outrank remux-needing
 * files within a quality tier so the ffmpeg converter stays a fallback.
 */
import { matchesEpisode, type Stream } from '@cubo/core';
import { isBrowserPlayableStream, isPlayableStream } from './media-compatibility';

export { matchesEpisode };

// 4K rarely plays smoothly over a torrent bridge, so 1080p leads the order.
const QUALITY_RANK: Record<string, number> = {
  '1080p': 0,
  '720p': 1,
  '2160p': 2,
  '480p': 3,
};

const AUDIO_LANGUAGE_HINTS: [string, RegExp][] = [
  ['en', /\b(?:eng|english)\b/i],
  ['fr', /\b(?:fre|fra|french|truefrench|vff|vfq)\b/i],
  ['es', /\b(?:spa|spanish|castellano|latino)\b/i],
  ['de', /\b(?:ger|deu|german|deutsch)\b/i],
  ['it', /\b(?:ita|italian)\b/i],
  ['pt', /\b(?:por|portuguese|brazilian)\b/i],
  ['ru', /\b(?:rus|russian)\b/i],
  ['ja', /\b(?:jpn|jap|japanese)\b/i],
  ['ko', /\b(?:kor|korean)\b/i],
  ['hi', /\b(?:hin|hindi)\b/i],
  ['zh', /\b(?:chi|zho|chinese|mandarin)\b/i],
  ['ar', /\b(?:ara|arabic)\b/i],
];
const ORIGINAL_AUDIO_RE = /\b(?:original[ ._-]?(?:audio|language))\b/i;
const MULTI_AUDIO_RE = /\b(?:multi|dual[ ._-]?audio)\b/i;
/** Dual/multi-audio markers, including the bare scene tag `DUAL` and the
 *  abbreviated `DUAL-AU`. Only the dub ranking reads the bare forms. */
const DUAL_AUDIO_RE = /\b(?:multi|dual(?:[ ._-]?au(?:dio)?)?)\b/i;
/** Language names that describe subtitles, not audio: "(EN subs)",
 *  "Sub (Rus Eng)", "Eng Subs". Removed before looking for a dub's
 *  language in the release name. */
const SUBTITLE_MENTION_RE =
  /\b(?:en|eng|english|multi)[ ._-]*(?:subs?|subtitles?|captions?|cc|sdh)\b|\bm?sub(?:title)?s?[ ._:-]*(?:\([^)\n]*\)|(?:en|eng|english)\b)|\b(?:msubs?|esubs?)\b/gi;
/** Named dubs (DUBLADO = Portuguese dubbed, etc.). Checked before flags —
 *  Torrentio often stamps 🇬🇧 on a dub because English subs are present. */
const DUBBED_AUDIO_RE = /\b(?:dublado|dublada|dublagem|dubbed|dubbing)\b/i;
/** Release tags for subtitles burned into the picture. Underscores are
 *  separators too, as in `Show_1080p_HC_ENGLISH`. */
const HARDSUB_RE =
  /(?:^|[\W_])(?:hc(?:[ ._-]*subs?)?|(?:hard(?:coded)?|burn(?:ed|t)[ ._-]*in)[ ._-]*sub(?:title)?s?|[a-z]*subbed|korsubs?|vostfr|napisy)(?=$|[\W_])/i;
const CJK_HARDSUB_RE = /内嵌|內嵌|硬字幕/;
const CJK_CAPTION_RE = /中英|双字|雙字|中字|[简簡繁][中体體]/;
// The xingfan Nocturne previews used CHS&ENG for Chinese/English captions.
const CJK_DUAL_CAPTION_RE = /(^|[\W_])(?:ch[st][ ._-]*[&+][ ._-]*eng|eng[ ._-]*[&+][ ._-]*ch[st])(?=$|[\W_])/gi;
const SOFT_SUB_RE = /(?:^|[\W_])soft[ ._-]*sub(?:title)?s?(?=$|[\W_])|外挂|外掛|内封|內封/i;

/** Scripts that mark a release made for another audience, and the
 *  languages written in each. A title in Cyrillic or Chinese is a Russian
 *  or Chinese release even when Torrentio also stamps 🇬🇧 on it (that flag
 *  often only means English subtitles are included). */
const SCRIPT_LANGUAGES: [RegExp, string[]][] = [
  [/[\u0400-\u04ff]/, ['ru', 'uk', 'bg', 'sr', 'mk', 'be', 'kk']],
  [/[\u3040-\u30ff\u3400-\u9fff\uac00-\ud7af]/, ['zh', 'ja', 'ko', 'cn']],
  [/[\u0600-\u06ff]/, ['ar', 'fa', 'ur']],
  [/[\u0590-\u05ff]/, ['he']],
  [/[\u0e00-\u0e7f]/, ['th']],
  [/[\u0900-\u097f]/, ['hi', 'mr', 'ne']],
  [/[\u0370-\u03ff]/, ['el']],
];

/** Voice-over dubs (multi/dual/single-voice) and the studios that make
 *  them. Russian/Ukrainian releases lay these over the original audio. */
const VOICEOVER_RE =
  /\b(?:[mda]vo|hdrezka|hdrs|lostfilm|newstudio|alexfilm|jaskier|baibako|amedia|coldfilm|tvshows|kerob|kubik)\b|дубляж|многоголос|двухголос|одноголос|кураж|кубик/i;
const VOICEOVER_LANGUAGES = ['ru', 'uk'];

/** A release that also carries the original track: "+ Original +",
 *  "Оригинал", "Orig". */
const ORIGINAL_TRACK_RE = /\b(?:original|orig)\b|оригинал/i;

/** In-theatre captures and pre-release screeners (CAM/CAMRip, TELESYNC/TS,
 *  TELECINE/TC, HDTS/HDTO, SCREENER/DVDSCR …). Torrentio labels these
 *  "1080p" based on the file's pixel dimensions, so quality alone cannot
 *  tell them apart from real releases; a camcorder pointed at a screen must
 *  never win an auto-pick over a genuine web/bluray rip. */
const CAPTURED_RELEASE_RE =
  /\b(?:cam(?:rip)?|telesync|telecine|ts|hdts|hdto|tc|screener|scr|dvdscr|bdscr|workprint)\b/i;

/** Stereoscopic 3D encodes (3D, SBS/HSBS/Full-SBS, OU/HOU/TAB, MVC). Both
 *  eyes are packed into one frame, so a flat screen shows the picture split
 *  in two. Torrentio still labels them "1080p"; they rank last and are
 *  never an automatic pick. */
const STEREO_3D_RE =
  /\b(?:3d|(?:half|full|h)?[ ._-]?sbs|(?:half|full|h)[ ._-]?ou|(?:half|full|h)?[ ._-]?tab|mvc)\b/i;

/** RiffTrax releases can default to commentary even when they also carry
 *  the feature soundtrack and Torrentio labels them English. */
const ALTERNATE_SOUNDTRACK_RE =
  /(?:^|[\W_])(?:rifftrax|commentary[ ._-]+only)(?=$|[\W_])/i;

/** Accessibility editions: a narrator describing the action (audio
 *  description) or a signer burned into the corner of the picture. Release
 *  groups post them beside the plain episode ("… with Audio Description",
 *  "… with ASL") and nothing else tells them apart. The words are specific
 *  enough not to catch titles such as "Signs" or "Ad Astra"; a bare "AD" or
 *  "Signed" only counts as a bracketed tag. */
const ACCESSIBILITY_RE = new RegExp(
  '(?:^|[\\W_])(?:'
    + 'audio[ ._-]*(?:descriptions?|described)|described[ ._-]+(?:audio|video)'
    + '|descriptive[ ._-]+(?:audio|video|narration)'
    + '|(?:american|british|australian|irish)?[ ._-]*sign[ ._-]+language|sign[ ._-]+(?:interpreted|interpreter)'
    + '|bsl|auslan|(?:with|in|\\+)[ ._-]+asl|asl[ ._-]+(?:version|edition|interpreted|interpretation|signed)'
    + '|signed[ ._-]+(?:version|edition)|(?:bbc|itv|repeat)[ ._-]+signed'
    + ')(?=$|[\\W_])|[[(](?:ad|asl|signed)[\\])]',
  'i',
);

/** Audio-described and signed releases are never offered: not to automatic
 *  playback, previews or prefetch, and not in the source list. */
export function isAccessibilityRelease(stream: Stream): boolean {
  return ACCESSIBILITY_RE.test(streamHint(stream));
}

/** Torrentio marks stream languages with country-flag emoji — a far stronger
 *  dub signal than release-name tokens, since English-original releases
 *  almost never say "English" while dubs often carry only a flag. */
const FLAG_LANGUAGES: Record<string, string> = {
  '🇬🇧': 'en',
  '🇺🇸': 'en',
  '🇫🇷': 'fr',
  '🇪🇸': 'es',
  '🇲🇽': 'es',
  '🇩🇪': 'de',
  '🇮🇹': 'it',
  '🇵🇹': 'pt',
  '🇧🇷': 'pt',
  '🇷🇺': 'ru',
  '🇯🇵': 'ja',
  '🇰🇷': 'ko',
  '🇮🇳': 'hi',
  '🇨🇳': 'zh',
  '🇸🇦': 'ar',
  '🇳🇱': 'nl',
  '🇵🇱': 'pl',
  '🇹🇷': 'tr',
};

function flaggedLanguages(hint: string): Set<string> {
  const found = new Set<string>();
  for (const [flag, code] of Object.entries(FLAG_LANGUAGES)) {
    if (hint.includes(flag)) found.add(code);
  }
  return found;
}

/** Quality tier in playback preference order; lower is better. */
export function qualityRank(stream: Stream): number {
  return QUALITY_RANK[stream.quality?.toLowerCase() ?? ''] ?? 4;
}

/** 0 = proper release, 1 = cinema capture / screener. Checked across name,
 *  title and filename: Torrentio carries the release type in `name`
 *  ("Torrentio\nCAM") while `quality` still reads "1080p". */
function capturedReleaseRank(stream: Stream): number {
  const hint = `${stream.name} ${stream.title} ${stream.filename ?? ''}`;
  return CAPTURED_RELEASE_RE.test(hint) ? 1 : 0;
}

/** 0 = flat picture, 1 = stereoscopic 3D. Sorted ahead of audio language:
 *  a split frame is unwatchable whatever the soundtrack. */
function stereo3dRank(stream: Stream): number {
  const hint = `${stream.name} ${stream.title} ${stream.filename ?? ''}`;
  return STEREO_3D_RE.test(hint) ? 1 : 0;
}

/** Below this many seeders a swarm is near-dead: Wayward Pines' 4-seeder
 *  WEB-DL delivered 0.19 Mbps against the 0.87 it needed while a 54-seeder
 *  pack of the same episode sat lower in the list. */
const WEAK_SWARM_SEEDERS = 12;

/** 0 = a usable swarm (or an unknown count), 1 = near-dead. Seeder counts
 *  are stale tracker scrapes, so this only separates the nearly empty from
 *  the rest; among usable swarms seeders still never outrank the release. */
export function weakSwarmRank(stream: Stream): number {
  return stream.seeders != null && stream.seeders < WEAK_SWARM_SEEDERS ? 1 : 0;
}

/** Buckets seeders so "plenty" sources compete on bitrate instead of raw swarm size. */
function seederBucket(seeders: number | null): number {
  const value = seeders ?? 0;
  if (value >= 50) return 2;
  if (value >= 10) return 1;
  return 0;
}

/** Made for another language's audience: written in a script the native
 *  language does not use, or carrying a Russian-style voice-over. */
function isForeignRelease(hint: string, native: string): boolean {
  const foreignScript = SCRIPT_LANGUAGES.some(
    ([script, languages]) => script.test(hint) && !languages.includes(native),
  );
  return foreignScript || (VOICEOVER_RE.test(hint) && !VOICEOVER_LANGUAGES.includes(native));
}

/** The audio the viewer wants: the title's original language (a bare
 *  ISO 639-1 code, or null when unknown), or a dub of it. */
export type AudioTarget = string | null | { dub: string; original: string | null };

/** Dub mode: how sure the release carries the dub's audio. 0 = the name
 *  says so ("GER-ENG", "English German"), 1 = a flag suggests it,
 *  2 = an unlabelled dual/multi-audio release, 3 = original audio only or
 *  another audience's release. Core picks the dub track inside the file and
 *  falls back to the original when the guess was wrong. */
function dubLanguageRank(hint: string, spoken: string, dub: string, original: string | null): number {
  if (isForeignRelease(hint, dub)) return 3;
  const dubHint = AUDIO_LANGUAGE_HINTS.find(([code]) => code === dub)?.[1];
  if (dubHint?.test(spoken)) return 0;

  const dual = DUAL_AUDIO_RE.test(spoken);
  const originalHint = AUDIO_LANGUAGE_HINTS.find(([code]) => code === original)?.[1];
  // "German" alone in the name: the original track only, whatever flags
  // Torrentio adds for bundled subtitles.
  if (!dual && originalHint?.test(spoken)) return 3;
  const flags = flaggedLanguages(hint);
  const subtitlesExplainFlag = spoken !== hint;
  const otherFlags = [...flags].some((code) => code !== dub && code !== original);
  // Two tracks, one original language and no competing language named:
  // frequently the only clue to a real dub. A long list of country flags
  // alone usually describes the captions.
  if (flags.has(dub) && !subtitlesExplainFlag) return 1;
  if (otherFlags) return 3;
  if (dual) return original && (flags.has(original) || originalHint?.test(spoken)) ? 1 : 2;
  if (DUBBED_AUDIO_RE.test(hint)) return 1;
  return 3;
}

function audioLanguageRank(stream: Stream, target: AudioTarget): number {
  const release = streamHint(stream);
  if (HARDSUB_RE.test(release) || CJK_HARDSUB_RE.test(release)) return 3;
  const hint = release.replace(CJK_DUAL_CAPTION_RE, '$1 ');
  if ((CJK_CAPTION_RE.test(release) || hint !== release) && !SOFT_SUB_RE.test(release)) return 3;
  if (target !== null && typeof target === 'object') {
    const normalized = hint.replaceAll('_', ' ');
    const spoken = normalized.replace(SUBTITLE_MENTION_RE, ' ');
    return dubLanguageRank(normalized, spoken, target.dub.toLowerCase(), target.original?.toLowerCase() ?? null);
  }
  const nativeLanguage = target;
  if (DUBBED_AUDIO_RE.test(hint)) return 3;
  if (!nativeLanguage) return 1;
  const native = nativeLanguage.toLowerCase();
  if (ORIGINAL_AUDIO_RE.test(hint)) return 0;

  const nativeHint = AUDIO_LANGUAGE_HINTS.find(([code]) => code === native);
  const nativeTag = new RegExp(`[\\[(]${native}[\\])]`, 'i');
  // A foreign release (Russian voice-over pack, Chinese site rip) only
  // qualifies when it says it also carries the original track; Core then
  // picks that track. Otherwise it is a dub, whatever its flags say.
  const foreign = isForeignRelease(hint, native);
  const declaresNative =
    ORIGINAL_TRACK_RE.test(hint) || nativeHint?.[1].test(hint) === true || nativeTag.test(hint);
  if (foreign && !declaresNative) return 3;

  // Flags are authoritative when present: a release flagged only with
  // foreign languages is a dub even if its name carries no language tokens.
  // A UK flag next to other flags is usually subs on a dual/foreign
  // release, not proof of exclusive original audio — don't let that
  // outrank a flagless YTS / web-dl.
  const flags = flaggedLanguages(hint);
  if (flags.size > 0) {
    if (!flags.has(native)) return 3;
    if (foreign) return 2;
    return flags.size === 1 ? 0 : 1;
  }
  if (foreign) return 2;

  if (nativeHint?.[1].test(hint)) return 0;
  if (MULTI_AUDIO_RE.test(hint)) return 2;
  if (AUDIO_LANGUAGE_HINTS.some(([code, pattern]) => code !== native && pattern.test(hint))) {
    return 3;
  }
  return 1;
}

/** What the current setup can play: `transcode` when the connected Core has
 *  ffmpeg, `hevc` when this browser decodes copy-remuxed HEVC. */
export interface PlaybackCapabilities {
  transcode: boolean;
  hevc: boolean;
}

/** Season + episode being requested, so season packs can be ranked below
 *  single-episode releases of the same quality. */
export interface EpisodeHint {
  season: number;
  episode: number;
}

/** A complete-season dump is almost never under 8 GB; a single 1080p
 *  episode rarely is. Used only when the name does not already say. */
const SEASON_PACK_SIZE_BYTES = 8 * 1024 * 1024 * 1024;

/** Blu-ray remuxes and other 1080p dumps above this sit last and are
 *  skipped by auto-pick. A 2–4 GB rip starts; a 30 GB remux fills the disk. */
export const AUTO_PLAY_MAX_BYTES = 12 * 1024 * 1024 * 1024;

/** Multi-title movie dumps (MCU saga, "Coleccion Volumen 4", "Marvel Films
 *  (2008 to 2021)"). One file inside a pack has a weak swarm for that
 *  piece range — even when the file itself is a direct-play MP4. */
const COLLECTION_PACK_RE =
  /\b(?:colecci[oó]n|collection|cinematic[ ._-]?universe|complete[ ._-]?(?:saga|collection|series|set)|infinity[ ._-]?saga|phase[ ._-]?[ivxl]+|volumen[ ._-]?\d+|marvel[ ._-]?films|great[ ._-]?films|films\s+\d{1,2}|[12]\d{3}\s*(?:[–—-]|to)\s*[12]\d{3})\b/i;

const TITLE_SIZE_RE = /💾\s*([\d.]+)\s*(TB|GB|MB)/i;

function streamHint(stream: Stream): string {
  return `${stream.name} ${stream.title} ${stream.filename ?? ''}`;
}

function episodeToken(season: number, episode: number): RegExp {
  return new RegExp(
    `(?:s0*${season}[ ._-]?e0*${episode}|${season}x0*${episode})(?:\\D|$)`,
    'i',
  );
}

function seasonPackToken(season: number): RegExp {
  return new RegExp(
    `(?:\\bcomplete\\b|\\bseason[ ._-]*0*${season}\\b|\\bs0*${season}\\b(?![ ._-]?e\\d))`,
    'i',
  );
}

/** 0 = this episode, 1 = unknown, 2 = season pack / complete dump.
 *  Size used to prefer a 2 GB S02E01 over a 26 GB "S02 COMPLETE". */
export function seasonPackRank(stream: Stream, episode?: EpisodeHint | null): number {
  if (!episode) return 0;
  const hint = streamHint(stream);
  // Torrentio can name the pack in its title and the selected episode in
  // filename. The filename does not turn the surrounding torrent into a
  // single-episode release; explicit pack metadata must win.
  if (seasonPackToken(episode.season).test(hint)) return 2;
  if (episodeToken(episode.season, episode.episode).test(hint)) return 0;
  if (streamSizeBytes(stream) >= SEASON_PACK_SIZE_BYTES) return 2;
  return 1;
}

/** 0 = single title, 2 = multi-movie collection / saga dump. */
export function collectionPackRank(stream: Stream): number {
  return COLLECTION_PACK_RE.test(streamHint(stream)) ? 2 : 0;
}

function packRank(stream: Stream, episode?: EpisodeHint | null): number {
  return Math.max(seasonPackRank(stream, episode), collectionPackRank(stream));
}

/** Prefer Core's videoSize, then the 💾 line Torrentio prints in `title`. */
export function streamSizeBytes(stream: Stream): number {
  if (stream.sizeBytes && stream.sizeBytes > 0) return stream.sizeBytes;
  const match = TITLE_SIZE_RE.exec(stream.title);
  if (!match) return 0;
  const value = Number(match[1]);
  if (!Number.isFinite(value)) return 0;
  const unit = match[2].toUpperCase();
  const multiplier =
    unit === 'TB' ? 1024 ** 4 : unit === 'GB' ? 1024 ** 3 : 1024 ** 2;
  return Math.round(value * multiplier);
}

/** 0 = normal rip, 1 = too large for auto-start (unknown size stays 0). */
export function oversizedRank(stream: Stream): number {
  const size = streamSizeBytes(stream);
  return size >= AUTO_PLAY_MAX_BYTES ? 1 : 0;
}

export function isOversizedStream(stream: Stream): boolean {
  return oversizedRank(stream) === 1;
}

/** Playable streams, best first: original-language audio (a dubbed release
 *  should never win the auto-pick), then real releases over cinema captures,
 *  then preferred quality, then a usable swarm over a near-dead one, then a
 *  single title over a collection/season
 *  pack (a pack MP4 still has a weak swarm for that one file), then a
 *  normal-sized rip over a 12 GB+ remux, then direct-play files (fully
 *  seekable, no converter), then a healthy swarm, then the larger file
 *  (higher bitrate). When the connected Core can transcode, MKV and
 *  exotic-audio sources join the pool as the fallback within each tier. */
export function rankStreams(
  streams: Stream[],
  capabilities: PlaybackCapabilities,
  nativeLanguage: AudioTarget = null,
  episode?: EpisodeHint | null,
): Stream[] {
  return streams
    .filter((stream) => isPlayableStream(stream, capabilities.transcode, capabilities.hevc))
    .sort((a, b) => {
      const by3d = stereo3dRank(a) - stereo3dRank(b);
      if (by3d !== 0) return by3d;
      // Separate genuine original-language releases (0 or 1) from multi-audio
      // foreign rips (2) and dubs/hardsubs (3) before swarm health, but never
      // let a weak (<15 seeder) single-flag torrent outrank a 100-seeder
      // clean release just because of an extra subtitle flag.
      const langA = audioLanguageRank(a, nativeLanguage);
      const langB = audioLanguageRank(b, nativeLanguage);
      const byLangTier = (langA <= 1 ? 0 : langA) - (langB <= 1 ? 0 : langB);
      if (byLangTier !== 0) return byLangTier;
      const byCapture = capturedReleaseRank(a) - capturedReleaseRank(b);
      if (byCapture !== 0) return byCapture;
      const byQuality = qualityRank(a) - qualityRank(b);
      if (byQuality !== 0) return byQuality;
      const bySwarm = weakSwarmRank(a) - weakSwarmRank(b);
      if (bySwarm !== 0) return bySwarm;
      const byLanguage = langA - langB;
      if (byLanguage !== 0) return byLanguage;
      const byPack = packRank(a, episode) - packRank(b, episode);
      if (byPack !== 0) return byPack;
      const bySizeClass = oversizedRank(a) - oversizedRank(b);
      if (bySizeClass !== 0) return bySizeClass;
      const byDirect =
        Number(isBrowserPlayableStream(b)) - Number(isBrowserPlayableStream(a));
      if (byDirect !== 0) return byDirect;
      const byBucket = seederBucket(b.seeders) - seederBucket(a.seeders);
      if (byBucket !== 0) return byBucket;
      const bySize = streamSizeBytes(b) - streamSizeBytes(a);
      if (bySize !== 0) return bySize;
      return (b.seeders ?? 0) - (a.seeders ?? 0);
    });
}

/** Direct-play preview sources only. Prefer a healthy 720p/1080p swarm and,
 * among similarly available files, the smaller download so playback starts
 * quickly. Preview never enters Core's ffmpeg remux path. */
export function rankPreviewStreams(
  streams: Stream[],
  nativeLanguage: AudioTarget = null,
  episode?: EpisodeHint | null,
): Stream[] {
  const direct = streams.filter(
    (stream) => matchesEpisode(stream.filename, stream.title, episode)
      && isBrowserPlayableStream(stream) && isAutomaticSource(stream, nativeLanguage),
  );
  const goodQuality = direct.filter((stream) =>
    ['720p', '1080p'].includes(stream.quality?.toLowerCase() ?? ''),
  );
  const candidates = goodQuality.length > 0 ? goodQuality : direct;

  return candidates.sort((a, b) => {
    const byLanguage =
      audioLanguageRank(a, nativeLanguage) - audioLanguageRank(b, nativeLanguage);
    if (byLanguage !== 0) return byLanguage;
    const byCapture = capturedReleaseRank(a) - capturedReleaseRank(b);
    if (byCapture !== 0) return byCapture;
    const byPack = packRank(a, episode) - packRank(b, episode);
    if (byPack !== 0) return byPack;
    const bySizeClass = oversizedRank(a) - oversizedRank(b);
    if (bySizeClass !== 0) return bySizeClass;
    const byBucket = seederBucket(b.seeders) - seederBucket(a.seeders);
    if (byBucket !== 0) return byBucket;
    const byQuality = qualityRank(a) - qualityRank(b);
    if (byQuality !== 0) return byQuality;
    const bySeeders = (b.seeders ?? 0) - (a.seeders ?? 0);
    if (bySeeders !== 0) return bySeeders;
    const bySize =
      (streamSizeBytes(a) || Number.MAX_SAFE_INTEGER) -
      (streamSizeBytes(b) || Number.MAX_SAFE_INTEGER);
    if (bySize !== 0) return bySize;
    return qualityRank(a) - qualityRank(b);
  });
}

/** Sources for Core's preview-clip builder. Unlike browser-only previews,
 *  Core can cut a tiny clip from MKV/MP4 and re-encode it, so swarm health
 *  leads container convenience: a well-seeded H.264 MKV starts sooner than a
 *  nearly dead direct-play MP4. HEVC joins only when nothing lighter is
 *  available. */
export function rankFastPreviewStreams(
  streams: Stream[],
  nativeLanguage: AudioTarget = null,
  episode?: EpisodeHint | null,
): Stream[] {
  const matching = streams.filter((stream) => matchesEpisode(stream.filename, stream.title, episode));
  const fast = matching.filter(
    (stream) => isPlayableStream(stream, true, false) && isAutomaticSource(stream, nativeLanguage),
  );
  const playable = fast.length > 0
    ? fast
    : matching.filter(
        (stream) => isPlayableStream(stream, true, true) && isAutomaticSource(stream, nativeLanguage),
      );
  const goodQuality = playable.filter((stream) =>
    ['720p', '1080p'].includes(stream.quality?.toLowerCase() ?? ''),
  );
  const candidates = goodQuality.length > 0 ? goodQuality : playable;

  return candidates.sort((a, b) => {
    const langA = audioLanguageRank(a, nativeLanguage);
    const langB = audioLanguageRank(b, nativeLanguage);
    const byLangTier = (langA <= 1 ? 0 : langA) - (langB <= 1 ? 0 : langB);
    if (byLangTier !== 0) return byLangTier;
    const byCapture = capturedReleaseRank(a) - capturedReleaseRank(b);
    if (byCapture !== 0) return byCapture;
    const bySwarm = weakSwarmRank(a) - weakSwarmRank(b);
    if (bySwarm !== 0) return bySwarm;
    const byPack = packRank(a, episode) - packRank(b, episode);
    if (byPack !== 0) return byPack;
    const bySizeClass = oversizedRank(a) - oversizedRank(b);
    if (bySizeClass !== 0) return bySizeClass;
    const byBucket = seederBucket(b.seeders) - seederBucket(a.seeders);
    if (byBucket !== 0) return byBucket;
    // Among healthy swarms, prefer smaller 720p/compact rips so the 20 s
    // preview clip downloads ~2x faster.
    const bySize =
      (streamSizeBytes(a) || Number.MAX_SAFE_INTEGER) -
      (streamSizeBytes(b) || Number.MAX_SAFE_INTEGER);
    if (bySize !== 0) return bySize;
    const bySeeders = (b.seeders ?? 0) - (a.seeders ?? 0);
    if (bySeeders !== 0) return bySeeders;
    return Number(isBrowserPlayableStream(b)) - Number(isBrowserPlayableStream(a));
  });
}

export function streamKey(stream: Stream): string {
  return `${stream.infoHash}:${stream.fileIdx ?? 'auto'}`;
}

/** The first playable source can win from the middle of the list. Prefer
 * the following candidates, then revisit earlier racers that never failed.
 * Preparing and choosing a backup must agree about this order. */
export function playbackBackups(
  sources: Stream[],
  activeHash: string | undefined,
  failed: ReadonlySet<string>,
  audio: AudioTarget,
): Stream[] {
  const index = sources.findIndex((source) => source.infoHash === activeHash);
  const ordered = index < 0 ? sources : [...sources.slice(index + 1), ...sources.slice(0, index)];
  return ordered.filter((source) => source.infoHash !== activeHash
    && !failed.has(source.infoHash) && isPlaybackSource(source, audio));
}

/** English is a preference. Preserve a clean original as a fallback. */
export function isPlaybackSource(stream: Stream, audio: AudioTarget): boolean {
  return isAutomaticSource(stream, audio)
    || (audio !== null && typeof audio === 'object' && isAutomaticSource(stream, audio.original));
}

/** Automatic playback needs the feature soundtrack and a proper flat-picture
 * release. Untagged audio is eligible because most releases omit the language. */
export function isAutomaticSource(stream: Stream, nativeLanguage: AudioTarget): boolean {
  return !isOversizedStream(stream)
    && capturedReleaseRank(stream) === 0
    && stereo3dRank(stream) === 0
    && !ALTERNATE_SOUNDTRACK_RE.test(streamHint(stream))
    && !isAccessibilityRelease(stream)
    && audioLanguageRank(stream, nativeLanguage) < 3;
}
