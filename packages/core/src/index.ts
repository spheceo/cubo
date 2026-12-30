export type MediaType = 'movie' | 'tv';

export interface MediaSummary {
  id: number;
  mediaType: MediaType;
  title: string;
  overview: string;
  posterPath: string | null;
  backdropPath: string | null;
  releaseDate: string;
  voteAverage: number;
  voteCount?: number;
  /** TMDB genre ids. Absent when the provider can't supply them. */
  genreIds?: number[];
  /** TMDB's popularity score, for ordering lists merged from several
   *  queries; absent when the provider has none. */
  popularity?: number;
}

export interface SeasonSummary {
  seasonNumber: number;
  name: string;
  episodeCount: number;
  airDate: string;
  posterPath: string | null;
}

export interface Episode {
  id: number;
  seasonNumber: number;
  episodeNumber: number;
  name: string;
  overview: string;
  stillPath: string | null;
  airDate: string;
  runtime: number | null;
  voteAverage: number;
}

export interface UpcomingEpisode {
  seasonNumber: number;
  episodeNumber: number;
  name: string;
  airDate: string;
}

export interface MediaDetails extends MediaSummary {
  imdbId: string | null;
  /** ISO 639-1 language of the title's original audio. */
  originalLanguage: string | null;
  originCountry?: string;
  /** Transparent title treatment (logo) from TMDB, when one exists. */
  logoPath: string | null;
  genres: string[];
  runtime: number | null;
  numberOfSeasons: number | null;
  seasons: SeasonSummary[];
  /** Next episode TMDB/Cinemeta says has not aired yet. */
  nextEpisode: UpcomingEpisode | null;
  /** Most recent episode that has aired, when known. */
  lastEpisode: UpcomingEpisode | null;
  /** TMDB production status ("Returning Series", "Ended", "Canceled", …);
   *  null when the provider does not say. */
  status: string | null;
}

export interface Stream {
  name: string;
  title: string;
  filename: string | null;
  infoHash: string;
  fileIdx: number | null;
  quality: string | null;
  sizeBytes: number | null;
  seeders: number | null;
  /** Tracker URLs from Torrentio (`tracker:` prefix stripped) — used to build magnet links. */
  trackers: string[];
}

export interface SubtitleTrack {
  id: string;
  url: string;
  language: string;
  /** The release the track was timed on ("Show.S02E01.HDTV.x264-LOL"),
   *  when the provider says. */
  release?: string;
  /** The provider matched the track to the playing file's hash. */
  hashMatch?: boolean;
  fps?: number;
}

export interface LibraryItem {
  key: string;
  mediaId: number;
  mediaType: MediaType;
  imdbId: string | null;
  title: string;
  subtitle: string | null;
  posterPath: string | null;
  backdropPath: string | null;
  logoPath: string | null;
  season: number | null;
  episode: number | null;
  positionSeconds: number;
  durationSeconds: number;
  progress: number;
  completed: boolean;
  lastWatchedAt: number;
  /** Client observation time, so delayed requests cannot undo a newer seek. */
  progressUpdatedAt?: number | null;
  progressDeviceId?: string | null;
  watchHref: string;
  detailHref: string;
}

export interface WatchLaterItem {
  key: string;
  mediaId: number;
  mediaType: MediaType;
  imdbId: string | null;
  title: string;
  posterPath: string | null;
  backdropPath: string | null;
  watchHref: string;
  detailHref: string;
  savedAt: number;
}

export interface WatchAnalytics {
  totalWatchSeconds: number;
  playSessions: number;
  titlesStarted: number;
  titlesCompleted: number;
  lastWatchedAt: number | null;
}

export interface CachePreferences {
  maxBytes: number;
  directory?: string | null;
}

export interface CacheEntry {
  torrentId: number | null;
  infoHash: string;
  mediaKey: string | null;
  title: string | null;
  /** Absolute paths of the downloaded files on the Core machine. */
  files: string[];
  lastAccessedAt: number;
}

export interface CoreLibrarySnapshot {
  version: number;
  history: LibraryItem[];
  hiddenContinueWatching?: string[];
  watchLater: WatchLaterItem[];
  analytics: WatchAnalytics;
  cache: CachePreferences;
  cacheEntries: CacheEntry[];
}

export interface CuboClientConfig {
  baseUrl?: string;
  /** Metadata source: 'tmdb' (default; needs TMDB_API_KEY server-side) or
   *  'cinemeta' (keyless Stremio catalog service). */
  metadataProvider?: 'tmdb' | 'cinemeta';
  /** Core answered this path from its cache with something past its fresh
   *  time, and is fetching the next answer now. */
  onStale?: (path: string) => void;
}

export interface CuboClient {
  tmdb: {
    trending(mediaType: MediaType, timeWindow?: 'day' | 'week'): Promise<MediaSummary[]>;
    collection(
      mediaType: MediaType,
      collection: 'popular' | 'top_rated' | 'current',
    ): Promise<MediaSummary[]>;
    discover(query: DiscoverQuery): Promise<DiscoverPage>;
    /** Titles related to a given title — TMDB recommendations + similar,
     *  merged and deduped. Powers "surprise me based on what you watched". */
    related(mediaType: MediaType, id: number): Promise<MediaSummary[]>;
    details(mediaType: MediaType, id: number): Promise<MediaDetails>;
    season(id: number, seasonNumber: number): Promise<Episode[]>;
    search(query: string): Promise<MediaSummary[]>;
    /** Every streaming service TMDB knows, in any country, most prominent
     *  first. Empty when the metadata source cannot say. */
    providers(): Promise<WatchProvider[]>;
    /** Countries TMDB has availability data for. */
    providerRegions(): Promise<WatchRegion[]>;
  };
  streams: {
    get(mediaType: MediaType, imdbId: string, season?: number, episode?: number): Promise<Stream[]>;
  };
  subtitles: {
    get(
      mediaType: MediaType,
      imdbId: string,
      season?: number,
      episode?: number,
      release?: SubtitleReleaseHint | null,
    ): Promise<SubtitleTrack[]>;
  };
}

export type DiscoverSort = 'popular' | 'rating' | 'newest';

export interface DiscoverQuery {
  mediaType: MediaType;
  sortBy?: DiscoverSort;
  genreIds?: number[];
  minVote?: number;
  /** Vote-count floors keep one-vote wonders and empty-rated junk out of
   *  rating sorts; a ceiling surfaces acclaimed but little-known titles. */
  minVoteCount?: number;
  maxVoteCount?: number;
  yearFrom?: number;
  yearTo?: number;
  /** ISO dates (YYYY-MM-DD) bounding the release date; win over the years. */
  releasedAfter?: string;
  releasedBefore?: string;
  /** Only titles included with any of these services' subscriptions in
   *  `region` (TMDB provider ids; needs `region`). */
  providerIds?: number[];
  region?: string;
  page?: number;
}

export interface DiscoverPage {
  results: MediaSummary[];
  page: number;
  totalPages: number;
  /** Matches across every page, uncapped. */
  totalResults: number;
}

export interface WatchProvider {
  /** The service's lowest TMDB id; stable, so it addresses the service. */
  id: number;
  /** Every TMDB id listed under this name. TMDB splits some services by
   *  country (Amazon Prime Video is 9 in a few, 119 everywhere else). */
  ids: number[];
  name: string;
  logoPath: string | null;
  /** How prominent TMDB rates the service in each country it operates in
   *  (lower leads); the keys are the countries. */
  priorities: Record<string, number>;
  /** Prominence across countries (lower leads). */
  priority: number;
}

export interface WatchRegion {
  code: string;
  name: string;
}

export interface Genre {
  id: number;
  name: string;
}

/** Canonical TMDB genre ids — stable across years, so they're baked in
 *  instead of fetched. Cinemeta's `genre=` extra takes names, which this
 *  table also provides. */
export const MOVIE_GENRES: Genre[] = [
  { id: 28, name: 'Action' },
  { id: 12, name: 'Adventure' },
  { id: 16, name: 'Animation' },
  { id: 35, name: 'Comedy' },
  { id: 80, name: 'Crime' },
  { id: 99, name: 'Documentary' },
  { id: 18, name: 'Drama' },
  { id: 10751, name: 'Family' },
  { id: 14, name: 'Fantasy' },
  { id: 36, name: 'History' },
  { id: 27, name: 'Horror' },
  { id: 10402, name: 'Music' },
  { id: 9648, name: 'Mystery' },
  { id: 10749, name: 'Romance' },
  { id: 878, name: 'Science Fiction' },
  { id: 10770, name: 'TV Movie' },
  { id: 53, name: 'Thriller' },
  { id: 10752, name: 'War' },
  { id: 37, name: 'Western' },
];

export const TV_GENRES: Genre[] = [
  { id: 10759, name: 'Action & Adventure' },
  { id: 16, name: 'Animation' },
  { id: 35, name: 'Comedy' },
  { id: 80, name: 'Crime' },
  { id: 99, name: 'Documentary' },
  { id: 18, name: 'Drama' },
  { id: 10751, name: 'Family' },
  { id: 10762, name: 'Kids' },
  { id: 9648, name: 'Mystery' },
  { id: 10763, name: 'News' },
  { id: 10764, name: 'Reality' },
  { id: 10765, name: 'Sci-Fi & Fantasy' },
  { id: 10766, name: 'Soap' },
  { id: 10767, name: 'Talk' },
  { id: 10768, name: 'War & Politics' },
  { id: 37, name: 'Western' },
];

export function genresFor(mediaType: MediaType): Genre[] {
  return mediaType === 'movie' ? MOVIE_GENRES : TV_GENRES;
}

function genreNameFor(mediaType: MediaType, id: number): string | null {
  return genresFor(mediaType).find((genre) => genre.id === id)?.name ?? null;
}

/** Identifies the EXACT release being played, so subtitle providers can
 *  machine-match a synced track instead of guessing by title ID alone. */
export interface SubtitleReleaseHint {
  videoHash?: string;
  videoSize?: number;
  filename?: string;
}

export type TmdbListItemRaw = {
  id: number;
  title?: string;
  name?: string;
  overview?: string;
  poster_path?: string | null;
  backdrop_path?: string | null;
  release_date?: string;
  first_air_date?: string;
  vote_average?: number;
  vote_count?: number;
  popularity?: number;
  genre_ids?: number[];
};

export type TmdbDetailsRaw = TmdbListItemRaw & {
  imdb_id?: string | null;
  original_language?: string | null;
  origin_country?: string[];
  external_ids?: { imdb_id?: string | null };
  genres?: { id?: number; name: string }[];
  runtime?: number | null;
  episode_run_time?: number[];
  number_of_seasons?: number | null;
  seasons?: TmdbSeasonRaw[];
  images?: { logos?: TmdbImageRaw[] };
  next_episode_to_air?: TmdbEpisodeRaw | null;
  last_episode_to_air?: TmdbEpisodeRaw | null;
  status?: string | null;
};

export type TmdbImageRaw = {
  file_path?: string;
  iso_639_1?: string | null;
  width?: number;
};

export type TmdbSeasonRaw = {
  season_number?: number;
  name?: string;
  episode_count?: number;
  air_date?: string | null;
  poster_path?: string | null;
};

export type TmdbEpisodeRaw = {
  id: number;
  season_number?: number;
  episode_number?: number;
  name?: string;
  overview?: string;
  still_path?: string | null;
  air_date?: string | null;
  runtime?: number | null;
  vote_average?: number;
};

export type TmdbListResponse = {
  results?: TmdbListItemRaw[];
};

type TorrentioStreamRaw = {
  name?: string;
  title?: string;
  infoHash?: string;
  fileIdx?: number | null;
  behaviorHints?: { filename?: string; videoSize?: number };
  sources?: string[];
};

type SubtitleRaw = {
  id?: string;
  url?: string;
  lang?: string;
  /** How the provider found it: `h` by file hash, `i` by IMDb id. */
  m?: string;
  movieReleaseName?: string;
  subtitleFileName?: string;
  fpsMilli?: number;
  season?: number;
  episode?: number;
};

/** A catalogue can return files from sibling episodes. Trust a specific
 * filename over a pack title. An unnumbered file or a range is inconclusive. */
export function matchesEpisode(
  filename: string | null | undefined,
  title: string,
  episode?: { season: number; episode: number } | null,
): boolean {
  if (!episode) return true;
  for (const name of [filename?.split(/[/\\]/).pop(), title.split('\n')[0]]) {
    if (!name) continue;
    const matches = [...name.matchAll(/(?:^|[^a-z0-9])(?:s(\d{1,3})[ ._-]*e(\d{1,4})|(\d{1,2})x(\d{1,3}))(?!\d)/gi)];
    if (!matches.length) continue;
    const [match] = matches;
    const rest = name.slice(match.index! + match[0].length);
    if (matches.length > 1 || /^(?:[ ._-]*e\d+|\s*[-–+&]\s*\d{1,3}(?![a-z0-9]))/i.test(rest)) return true;
    return Number(match[1] ?? match[3]) === episode.season && Number(match[2] ?? match[4]) === episode.episode;
  }
  return true;
}

/** Some providers append "forced" directly to a release group. These
 * tracks cover signs or short foreign passages only. Match release tags
 * and suffixes so a movie title like "Forced Entry" stays eligible. */
function partialCaptions(value?: string): boolean {
  if (!value) return false;
  const name = value.replace(/\.(?:srt|vtt|ass|ssa)(?:\.gz)?$/i, '').replace(/[\W_]+/g, ' ').trim();
  return /\b(?:forced(?: only| subs?| subtitles?)?|foreign parts(?: only)?|signs(?: (?:and )?songs| only))$/i.test(name)
    || /\b(?:s\d+e\d+|\d{3,4}p|webrip|bluray)\b.+forced$/i.test(name);
}

function subtitleForEpisode(track: SubtitleRaw, season?: number, episode?: number): boolean {
  if (season != null && track.season != null && track.season > 0 && Number(track.season) !== season) return false;
  if (episode != null && track.episode != null && track.episode > 0 && Number(track.episode) !== episode) return false;
  return season == null || episode == null
    || matchesEpisode(track.subtitleFileName, track.movieReleaseName ?? '', { season, episode });
}

// ---------------------------------------------------------------------------
// Cinemeta — Stremio's public, keyless metadata service. Used as the default
// metadata provider so the app runs without a TMDB key at all.
//
// Shape of the integration (verified against the live service):
//   catalogs  /catalog/{movie|series}/top[/{extra}].json   extras: search, genre, skip
//   meta      /meta/{movie|series}/{imdb_id}.json          IMDb ids only — no tmdb: prefix
//
// Cinemeta metas carry BOTH ids (id = tt…, moviedb_id = numeric). The app
// routes by the numeric id, so every catalog/search result is remembered in a
// tmdb→imdb map; details() resolves through it. A cold deep link to an id no
// catalog page mentioned cannot be resolved without a key — that limitation
// is inherent to going keyless.
// ---------------------------------------------------------------------------

const CINEMETA_BASE = 'https://v3-cinemeta.strem.io';

type CinemetaVideo = {
  name?: string;
  season?: number;
  episode?: number;
  released?: string;
  thumbnail?: string | null;
  overview?: string | null;
};

type CinemetaMeta = {
  id?: string;
  moviedb_id?: number | string;
  imdb_id?: string | null;
  name?: string;
  description?: string;
  poster?: string | null;
  background?: string | null;
  logo?: string | null;
  genres?: string[];
  runtime?: string;
  releaseInfo?: string;
  imdbRating?: number | string;
  videos?: CinemetaVideo[];
};

type CinemetaCatalogResponse = { metas?: CinemetaMeta[] };
type CinemetaMetaResponse = { meta?: CinemetaMeta };

function firstYear(releaseInfo?: string): string {
  return releaseInfo?.match(/\d{4}/)?.[0] ?? '';
}

function parseRuntimeMinutes(runtime?: string): number | null {
  const minutes = runtime?.match(/(\d+)\s*min/)?.[1];
  return minutes ? Number(minutes) : null;
}

/** Cinemeta names TV shows 'series', not 'tv'. */
function cineType(mediaType: MediaType): 'movie' | 'series' {
  return mediaType === 'tv' ? 'series' : 'movie';
}

class CinemetaMetadata {
  /** Numeric route ids are TMDB ids; this bridges them to IMDb ids. */
  private bridge = new Map<string, string>();
  private metaCache = new Map<string, CinemetaMeta>();

  private trackPair(mediaType: MediaType, numericId: number, imdbId: string): void {
    if (Number.isSafeInteger(numericId) && numericId > 0 && imdbId.startsWith('tt')) {
      this.bridge.set(`${mediaType}:${numericId}`, imdbId);
    }
  }

  /** Records the tmdb→imdb pair when the meta carries both ids. */
  private remember(mediaType: MediaType, meta: CinemetaMeta): void {
    const tmdbId = Number(meta.moviedb_id);
    if (Number.isFinite(tmdbId) && tmdbId > 0 && meta.id) {
      this.trackPair(mediaType, tmdbId, meta.id);
    }
  }

  /** Public because catalog/search mapping lives outside the class.
   *  Search results carry no moviedb_id, so callers pass an id derived
   *  from the IMDb number instead. */
  trackId(mediaType: MediaType, meta: CinemetaMeta, forcedNumericId?: number): void {
    const imdb = meta.id?.startsWith('tt') ? meta.id : meta.imdb_id ?? null;
    if (!imdb) return;
    const tmdbId = Number(meta.moviedb_id);
    this.trackPair(
      mediaType,
      Number.isFinite(tmdbId) && tmdbId > 0 ? tmdbId : (forcedNumericId ?? NaN),
      imdb,
    );
  }

  async catalog(
    mediaType: MediaType,
    extra?: string,
  ): Promise<CinemetaMeta[]> {
    const suffix = extra ? `/${extra}` : '';
    const data = await getJson<CinemetaCatalogResponse>(
      `${CINEMETA_BASE}/catalog/${cineType(mediaType)}/top${suffix}.json`,
    );
    return data.metas ?? [];
  }

  async resolveImdb(mediaType: MediaType, id: number): Promise<string> {
    const cached = this.bridge.get(`${mediaType}:${id}`);
    if (cached) return cached;
    // Route ids are scoped to movie/TV. Fetch only the matching catalog;
    // the same numeric TMDB id can refer to two different titles.
    for (const meta of await this.catalog(mediaType)) {
      cinemetaSummary(this, meta, mediaType);
    }
    const imdb = this.bridge.get(`${mediaType}:${id}`);
    if (!imdb) {
      throw new Error('This title is not in the connected catalog right now.');
    }
    return imdb;
  }

  async meta(mediaType: MediaType, id: number): Promise<CinemetaMeta> {
    const imdb = await this.resolveImdb(mediaType, id);
    const cacheKey = `${mediaType}:${imdb}`;
    const cached = this.metaCache.get(cacheKey);
    if (cached) return cached;
    const data = await getJson<CinemetaMetaResponse>(
      `${CINEMETA_BASE}/meta/${cineType(mediaType)}/${imdb}.json`,
    );
    const meta = data.meta;
    if (!meta) throw new Error('The catalog has no record of this title.');
    this.remember(mediaType, meta);
    this.metaCache.set(cacheKey, meta);
    return meta;
  }
}

/** Maps one Cinemeta meta to the app's summary shape. Items without any
 *  usable id (no moviedb_id AND a too-short IMDb number) are dropped. */
function cinemetaSummary(
  provider: CinemetaMetadata,
  meta: CinemetaMeta,
  mediaType: MediaType,
): MediaSummary | null {
  const imdb = meta.id?.startsWith('tt') ? meta.id : meta.imdb_id ?? null;
  let numericId = Number(meta.moviedb_id);
  if (!Number.isFinite(numericId) || numericId <= 0) {
    // Search metas lack moviedb_id — fall back to the IMDb number so the
    // title still routes, and register that exact pairing for details().
    const digits = imdb?.replace(/\D/g, '') ?? '';
    if (digits.length < 6) return null;
    numericId = Number(digits);
  }
  if (!imdb) return null;
  provider.trackId(mediaType, meta, numericId);
  return {
    id: numericId,
    mediaType,
    title: meta.name ?? '',
    overview: meta.description ?? '',
    posterPath: meta.poster ?? null,
    backdropPath: meta.background ?? null,
    releaseDate: firstYear(meta.releaseInfo),
    voteAverage: Number(meta.imdbRating) || 0,
    genreIds: (meta.genres ?? [])
      .map((name) => genresFor(mediaType).find((genre) => genre.name === name)?.id)
      .filter((id): id is number => id != null),
  };
}

function cinemetaDetails(
  routeId: number,
  mediaType: MediaType,
  meta: CinemetaMeta,
): MediaDetails {
  const videos = meta.videos ?? [];
  const seasonNumbers = [
    ...new Set(videos.map((video) => video.season).filter((s): s is number => s != null)),
  ].sort((a, b) => a - b);

  return {
    ...normalizeSummary(
      {
        id: Number(meta.moviedb_id) || routeId,
        title: meta.name ?? '',
        overview: meta.description ?? '',
        poster_path: meta.poster ?? null,
        backdrop_path: meta.background ?? null,
        release_date: firstYear(meta.releaseInfo),
        vote_average: Number(meta.imdbRating) || 0,
        genre_ids: (meta.genres ?? [])
          .map((name) => genresFor(mediaType).find((genre) => genre.name === name)?.id)
          .filter((id): id is number => id != null),
      },
      mediaType,
    ),
    imdbId: meta.imdb_id ?? meta.id ?? null,
    originalLanguage: null,
    logoPath: meta.logo ?? null,
    genres: meta.genres ?? [],
    runtime: parseRuntimeMinutes(meta.runtime),
    numberOfSeasons: mediaType === 'tv' ? seasonNumbers.length || null : null,
    seasons:
      mediaType === 'tv'
        ? seasonNumbers.map((seasonNumber) => ({
            seasonNumber,
            name: `Season ${seasonNumber}`,
            episodeCount: videos.filter((video) => video.season === seasonNumber).length,
            airDate: '',
            posterPath: null,
          }))
        : [],
    nextEpisode: upcomingFromVideos(videos),
    lastEpisode: mediaType === 'tv' ? airedFromVideos(videos) : null,
    status: null,
  };
}

/** English logos first, then language-neutral ones; PNG beats SVG for the fill mask. */
function pickLogo(logos: TmdbImageRaw[]): string | null {
  const usable = logos.filter((logo) => Boolean(logo.file_path));
  const score = (logo: TmdbImageRaw) =>
    (logo.iso_639_1 === 'en' ? 0 : logo.iso_639_1 ? 2 : 1) +
    (logo.file_path?.endsWith('.svg') ? 0.5 : 0);
  return [...usable].sort((a, b) => score(a) - score(b))[0]?.file_path ?? null;
}

export function normalizeSummary(item: TmdbListItemRaw, mediaType: MediaType): MediaSummary {
  return {
    id: item.id,
    mediaType,
    title: item.title ?? item.name ?? '',
    overview: item.overview ?? '',
    posterPath: item.poster_path ?? null,
    backdropPath: item.backdrop_path ?? null,
    releaseDate: item.release_date ?? item.first_air_date ?? '',
    voteAverage: item.vote_average ?? 0,
    voteCount: item.vote_count,
    genreIds: item.genre_ids,
    popularity: item.popularity,
  };
}

export function normalizeDetails(item: TmdbDetailsRaw, mediaType: MediaType): MediaDetails {
  return {
    ...normalizeSummary(item, mediaType),
    imdbId: item.external_ids?.imdb_id ?? item.imdb_id ?? null,
    originalLanguage: item.original_language ?? null,
    originCountry: item.origin_country?.[0],
    logoPath: pickLogo(item.images?.logos ?? []),
    genres: (item.genres ?? []).map((genre) => genre.name),
    genreIds: item.genre_ids ?? item.genres?.flatMap(({ id }) => id == null ? [] : [id]),
    runtime: item.runtime ?? item.episode_run_time?.[0] ?? null,
    numberOfSeasons: item.number_of_seasons ?? null,
    seasons: (item.seasons ?? [])
      .filter((season) => (season.season_number ?? 0) > 0 && (season.episode_count ?? 0) > 0)
      .map((season) => ({
        seasonNumber: season.season_number ?? 0,
        name: season.name ?? '',
        episodeCount: season.episode_count ?? 0,
        airDate: season.air_date ?? '',
        posterPath: season.poster_path ?? null,
      })),
    // Keep the provider's calendar dates. The browser may already be a
    // day ahead of Core, or a late broadcast may land on the following day.
    nextEpisode: episodeFromTmdb(item.next_episode_to_air),
    lastEpisode: episodeFromTmdb(item.last_episode_to_air),
    status: item.status ?? null,
  };
}

function episodeFromTmdb(episode: TmdbEpisodeRaw | null | undefined): UpcomingEpisode | null {
  if (!episode?.air_date || (episode.season_number ?? 0) < 1) return null;
  return {
    seasonNumber: episode.season_number ?? 0,
    episodeNumber: episode.episode_number ?? 0,
    name: episode.name ?? '',
    airDate: episode.air_date,
  };
}

function airedFromVideos(videos: CinemetaVideo[]): UpcomingEpisode | null {
  const aired = videos
    .filter((video) => (video.season ?? 0) > 0 && (video.episode ?? 0) > 0 && video.released)
    .map((video) => ({
      seasonNumber: video.season ?? 0,
      episodeNumber: video.episode ?? 0,
      name: video.name ?? '',
      airDate: video.released!.slice(0, 10),
    }))
    .filter((episode) => parseCalendarDate(episode.airDate) && !isUpcomingDate(episode.airDate))
    .sort(
      (left, right) =>
        left.seasonNumber - right.seasonNumber || left.episodeNumber - right.episodeNumber,
    );
  return aired[aired.length - 1] ?? null;
}

function upcomingFromVideos(videos: CinemetaVideo[]): UpcomingEpisode | null {
  const upcoming = videos
    .filter((video) => (video.season ?? 0) > 0 && (video.episode ?? 0) > 0 && video.released)
    .map((video) => ({
      seasonNumber: video.season ?? 0,
      episodeNumber: video.episode ?? 0,
      name: video.name ?? '',
      airDate: video.released!.slice(0, 10),
    }))
    .filter((episode) => isUpcomingDate(episode.airDate))
    .sort((left, right) => left.airDate.localeCompare(right.airDate));
  return upcoming[0] ?? null;
}

function isUpcomingDate(airDate: string): boolean {
  const parsed = parseCalendarDate(airDate);
  if (!parsed) return false;
  const today = new Date();
  today.setHours(0, 0, 0, 0);
  return parsed.getTime() >= today.getTime();
}

function parseCalendarDate(value: string): Date | null {
  const match = /^(\d{4})-(\d{2})-(\d{2})/.exec(value);
  if (!match) return null;
  const date = new Date(Number(match[1]), Number(match[2]) - 1, Number(match[3]));
  return Number.isNaN(date.getTime()) ? null : date;
}

export function normalizeEpisode(episode: TmdbEpisodeRaw): Episode {
  return {
    id: episode.id,
    seasonNumber: episode.season_number ?? 0,
    episodeNumber: episode.episode_number ?? 0,
    name: episode.name ?? '',
    overview: episode.overview ?? '',
    stillPath: episode.still_path ?? null,
    airDate: episode.air_date ?? '',
    runtime: episode.runtime ?? null,
    voteAverage: episode.vote_average ?? 0,
  };
}

const QUALITY_RE = /\b(2160p|1080p|720p|480p)\b/i;
const SEEDERS_RE = /👤\s*(\d+)/;
const SIZE_RE = /💾\s*([\d.]+)\s*(TB|GB|MB)/i;

function toStream(raw: TorrentioStreamRaw): Stream {
  const name = raw.name ?? '';
  const title = raw.title ?? '';
  const qualityMatch = QUALITY_RE.exec(`${name} ${title}`);

  return {
    name,
    title,
    filename: raw.behaviorHints?.filename ?? null,
    infoHash: raw.infoHash ?? '',
    fileIdx: raw.fileIdx ?? null,
    quality: qualityMatch ? qualityMatch[1] : null,
    sizeBytes: raw.behaviorHints?.videoSize ?? parseTitleSize(title),
    seeders: parseSeeders(title),
    trackers: (raw.sources ?? [])
      .filter((source) => source.startsWith('tracker:'))
      .map((source) => source.slice('tracker:'.length)),
  };
}

function parseSeeders(title: string): number | null {
  const match = SEEDERS_RE.exec(title);
  return match ? Number(match[1]) : null;
}

function parseTitleSize(title: string): number | null {
  const match = SIZE_RE.exec(title);
  if (!match) return null;
  const value = Number(match[1]);
  if (!Number.isFinite(value)) return null;
  const unit = match[2].toUpperCase();
  const multiplier =
    unit === 'TB' ? 1024 ** 4 : unit === 'GB' ? 1024 ** 3 : 1024 ** 2;
  return Math.round(value * multiplier);
}

/** Alternates two ranked lists (movie, show, movie, …) so neither media type
 *  buries the other in mixed search results. */
function interleave<T>(left: T[], right: T[]): T[] {
  const merged: T[] = [];
  const length = Math.max(left.length, right.length);
  for (let index = 0; index < length; index += 1) {
    if (left[index]) merged.push(left[index]);
    if (right[index]) merged.push(right[index]);
  }
  return merged;
}

async function getJson<T>(url: string, onStale?: () => void): Promise<T> {
  const res = await fetch(url);
  if (res.headers.get('x-cubo-stale')) onStale?.();
  if (!res.ok) {
    let detail = '';
    try {
      const body = (await res.json()) as { error?: unknown };
      if (body && typeof body.error === 'string') detail = body.error;
    } catch {
      // Non-JSON error bodies fall through to the generic message.
    }
    throw new Error(detail || `Request failed (${res.status} ${res.statusText}): ${url}`);
  }
  return (await res.json()) as T;
}

export function createClient(config?: CuboClientConfig): CuboClient {
  const baseUrl = (config?.baseUrl ?? '').replace(/\/$/, '');

  const request = <T>(path: string) =>
    getJson<T>(`${baseUrl}${path}`, () => config?.onStale?.(path));

  // --- TMDB over the deployed proxy. Requires a server-side key; kept as the
  // rollback path while Cinemeta is under evaluation. ---
  const tmdbOverProxy = {
    async trending(mediaType: MediaType, timeWindow: 'day' | 'week' = 'week') {
      const data = await request<TmdbListResponse>(
        `/api/tmdb/trending/${mediaType}/${timeWindow}`,
      );
      return (data.results ?? []).map((item) => normalizeSummary(item, mediaType));
    },
    async details(mediaType: MediaType, id: number) {
      // No `credits` in append_to_response: cast is not rendered anywhere,
      // and omitting it keeps every cached details payload small.
      const data = await request<TmdbDetailsRaw>(
        `/api/tmdb/${mediaType}/${id}?append_to_response=external_ids,images&include_image_language=en,null`,
      );
      return normalizeDetails(data, mediaType);
    },
    async season(id: number, seasonNumber: number) {
      const data = await request<{ episodes?: TmdbEpisodeRaw[] }>(
        `/api/tmdb/tv/${id}/season/${seasonNumber}`,
      );
      return (data.episodes ?? []).map(normalizeEpisode);
    },
      async collection(mediaType: MediaType, collection: 'popular' | 'top_rated' | 'current') {
        const endpoint =
          collection === 'current'
            ? mediaType === 'movie'
              ? 'now_playing'
              : 'on_the_air'
            : collection;
        const data = await request<TmdbListResponse>(`/api/tmdb/${mediaType}/${endpoint}`);
        return (data.results ?? [])
          .filter((item) => item.poster_path || item.backdrop_path)
          .map((item) => normalizeSummary(item, mediaType));
      },
      async discover(query: DiscoverQuery) {
        const sortBy = query.sortBy ?? 'popular';
        const dateKey =
          query.mediaType === 'movie' ? 'primary_release_date' : 'first_air_date';
        const params = new URLSearchParams({
          sort_by: {
            popular: 'popularity.desc',
            rating: 'vote_average.desc',
            newest: `${dateKey}.desc`,
          }[sortBy],
          include_adult: 'false',
          page: String(query.page ?? 1),
        });
        if (query.genreIds?.length) params.set('with_genres', query.genreIds.join(','));
        if (query.minVote) params.set('vote_average.gte', String(query.minVote));
        if (query.minVoteCount) params.set('vote_count.gte', String(query.minVoteCount));
        if (query.maxVoteCount) params.set('vote_count.lte', String(query.maxVoteCount));
        if (query.yearFrom) params.set(`${dateKey}.gte`, `${query.yearFrom}-01-01`);
        if (query.yearTo) params.set(`${dateKey}.lte`, `${query.yearTo}-12-31`);
        if (query.releasedAfter) params.set(`${dateKey}.gte`, query.releasedAfter);
        if (query.releasedBefore) params.set(`${dateKey}.lte`, query.releasedBefore);
        if (query.providerIds?.length && query.region) {
          params.set('with_watch_providers', query.providerIds.join('|'));
          params.set('watch_region', query.region);
          params.set('with_watch_monetization_types', 'flatrate');
        }
        // A rating sort with no vote floor is topped by 10.0/1-vote titles.
        if (sortBy === 'rating' && !query.minVoteCount) params.set('vote_count.gte', '200');
        const data = await request<
          TmdbListResponse & { page?: number; total_pages?: number; total_results?: number }
        >(`/api/tmdb/discover/${query.mediaType}?${params}`);
        return {
          results: (data.results ?? [])
            .filter((item) => item.poster_path || item.backdrop_path)
            .map((item) => normalizeSummary(item, query.mediaType)),
          page: data.page ?? 1,
          // TMDB caps discover at 500 pages even when more matches exist.
          totalPages: Math.min(data.total_pages ?? 1, 500),
          totalResults: data.total_results ?? 0,
        };
      },
      async providers() {
        type Raw = {
          provider_id: number;
          provider_name: string;
          logo_path: string | null;
          display_priority?: number;
          display_priorities?: Record<string, number>;
        };
        const lists = await Promise.all(
          (['movie', 'tv'] as const).map((mediaType) =>
            request<{ results?: Raw[] }>(`/api/tmdb/watch/providers/${mediaType}`),
          ),
        );
        const byName = new Map<string, WatchProvider>();
        for (const raw of lists.flatMap((list) => list.results ?? [])) {
          const key = raw.provider_name.trim().toLowerCase();
          const known = byName.get(key);
          const priority = raw.display_priority ?? Number.MAX_SAFE_INTEGER;
          if (!known) {
            byName.set(key, {
              id: raw.provider_id,
              ids: [raw.provider_id],
              name: raw.provider_name,
              logoPath: raw.logo_path,
              priorities: { ...raw.display_priorities },
              priority,
            });
            continue;
          }
          if (!known.ids.includes(raw.provider_id)) known.ids.push(raw.provider_id);
          known.ids.sort((a, b) => a - b);
          known.id = known.ids[0];
          if (priority < known.priority) {
            known.priority = priority;
            known.logoPath = raw.logo_path ?? known.logoPath;
          }
          for (const [region, value] of Object.entries(raw.display_priorities ?? {})) {
            known.priorities[region] = Math.min(known.priorities[region] ?? value, value);
          }
        }
        return [...byName.values()].sort((a, b) => a.priority - b.priority);
      },
      async providerRegions() {
        const data = await request<{
          results?: { iso_3166_1: string; english_name: string; native_name?: string }[];
        }>('/api/tmdb/watch/providers/regions');
        return (data.results ?? [])
          .map((raw) => ({ code: raw.iso_3166_1, name: raw.english_name }))
          .sort((a, b) => a.name.localeCompare(b.name));
      },
      async related(mediaType: MediaType, id: number) {
        const lists = await Promise.allSettled([
          request<TmdbListResponse>(`/api/tmdb/${mediaType}/${id}/recommendations`),
          request<TmdbListResponse>(`/api/tmdb/${mediaType}/${id}/similar`),
        ]);
        if (lists[0].status === 'rejected' && lists[1].status === 'rejected') throw lists[0].reason;
        const seen = new Set<number>();
        return lists.flatMap((list) => list.status === 'fulfilled' ? list.value.results ?? [] : [])
          .filter((item) => (item.poster_path || item.backdrop_path) && item.id !== id)
          .map((item) => normalizeSummary(item, mediaType))
          .filter((item) => (seen.has(item.id) ? false : (seen.add(item.id), true)));
      },
      async search(query: string) {
        const q = encodeURIComponent(query);
        const [movies, shows] = await Promise.all([
          request<TmdbListResponse>(`/api/tmdb/search/movie?query=${q}`),
          request<TmdbListResponse>(`/api/tmdb/search/tv?query=${q}`),
        ]);
        return interleave(
          (movies.results ?? []).map((item) => normalizeSummary(item, 'movie')),
          (shows.results ?? []).map((item) => normalizeSummary(item, 'tv')),
        );
      },
  };

  // --- Cinemeta: the keyless default ---
  const cinemeta = new CinemetaMetadata();

  const tmdbOverCinemeta = {
    async trending(mediaType: MediaType) {
      const metas = await cinemeta.catalog(mediaType);
      return metas
        .map((meta) => cinemetaSummary(cinemeta, meta, mediaType))
        .filter((item): item is MediaSummary => item !== null);
    },
    async collection(
      mediaType: MediaType,
      _collection: 'popular' | 'top_rated' | 'current',
    ) {
      // Cinemeta's lean manifest exposes a single ranked catalog, so every
      // collection maps onto it for now.
      return tmdbOverCinemeta.trending(mediaType);
    },
    async discover(query: DiscoverQuery) {
      // Cinemeta's `top` catalog takes only `genre` and `skip` extras, so
      // rating/year filters and non-popularity sorts run client-side on the
      // returned page — good enough for the keyless fallback.
      const pageSize = 20;
      const page = query.page ?? 1;
      const genreName =
        query.genreIds?.length === 1 ? genreNameFor(query.mediaType, query.genreIds[0]) : null;
      const extras = [
        genreName ? `genre=${encodeURIComponent(genreName)}` : null,
        page > 1 ? `skip=${(page - 1) * pageSize}` : null,
      ]
        .filter(Boolean)
        .join('&');
      const metas = await cinemeta.catalog(query.mediaType, extras || undefined);
      let items = metas
        .map((meta) => cinemetaSummary(cinemeta, meta, query.mediaType))
        .filter(
          (item): item is MediaSummary => item !== null && Boolean(item.posterPath || item.backdropPath),
        );
      if (query.minVote) items = items.filter((item) => item.voteAverage >= query.minVote!);
      if (query.yearFrom) {
        items = items.filter((item) => Number(item.releaseDate.slice(0, 4)) >= query.yearFrom!);
      }
      if (query.yearTo) {
        items = items.filter((item) => Number(item.releaseDate.slice(0, 4)) <= query.yearTo!);
      }
      const sortBy = query.sortBy ?? 'popular';
      if (sortBy === 'rating') items = [...items].sort((a, b) => b.voteAverage - a.voteAverage);
      if (sortBy === 'newest') {
        items = [...items].sort((a, b) => b.releaseDate.localeCompare(a.releaseDate));
      }
      return {
        results: items.slice(0, pageSize),
        page,
        totalPages: metas.length >= pageSize ? page + 1 : page,
        totalResults: items.length,
      };
    },
    async related(mediaType: MediaType, id: number) {
      // No recommendations endpoint on Cinemeta — approximate "related" with
      // catalog titles sharing the watched title's genres.
      const meta = await cinemeta.meta(mediaType, id);
      const wanted = new Set(
        (meta.genres ?? [])
          .map((name) => genresFor(mediaType).find((genre) => genre.name === name)?.id)
          .filter((genreId): genreId is number => genreId != null),
      );
      const genreName = meta.genres?.[0];
      const metas = await cinemeta.catalog(
        mediaType,
        genreName ? `genre=${encodeURIComponent(genreName)}` : undefined,
      );
      return metas
        .map((entry) => cinemetaSummary(cinemeta, entry, mediaType))
        .filter(
          (item): item is MediaSummary =>
            item !== null &&
            item.id !== id &&
            Boolean(item.posterPath || item.backdropPath) &&
            (item.genreIds ?? []).some((genreId) => wanted.has(genreId)),
        );
    },
    async details(mediaType: MediaType, id: number) {
      const meta = await cinemeta.meta(mediaType, id);
      return cinemetaDetails(id, mediaType, meta);
    },
    async season(showId: number, seasonNumber: number) {
      const meta = await cinemeta.meta('tv', showId);
      const videos = meta.videos ?? [];
      return videos
        .filter((video) => video.season === seasonNumber)
        .map((video, index): Episode => {
          const episodeNumber = video.episode ?? index + 1;
          return {
            id: seasonNumber * 100000 + episodeNumber,
            seasonNumber,
            episodeNumber,
            name: video.name ?? `Episode ${episodeNumber}`,
            overview: video.overview ?? '',
            stillPath: video.thumbnail ?? null,
            airDate: video.released?.slice(0, 10) ?? '',
            runtime: null,
            voteAverage: 0,
          };
        });
    },
    async search(query: string) {
      const q = encodeURIComponent(query);
      const [movies, shows] = await Promise.all([
        getJson<CinemetaCatalogResponse>(`${CINEMETA_BASE}/catalog/movie/search=${q}.json`),
        getJson<CinemetaCatalogResponse>(`${CINEMETA_BASE}/catalog/series/search=${q}.json`),
      ]);
      return interleave(
        (movies.metas ?? [])
          .map((meta) => cinemetaSummary(cinemeta, meta, 'movie'))
          .filter((item): item is MediaSummary => item !== null),
        (shows.metas ?? [])
          .map((meta) => cinemetaSummary(cinemeta, meta, 'tv'))
          .filter((item): item is MediaSummary => item !== null),
      );
    },
    // Cinemeta has no availability data, so there are no services to show.
    async providers() {
      return [];
    },
    async providerRegions() {
      return [];
    },
  };

  return {
    tmdb:
      config?.metadataProvider === 'cinemeta' ? tmdbOverCinemeta : tmdbOverProxy,
    streams: {
      async get(mediaType, imdbId, season, episode) {
        const addonType = mediaType === 'tv' ? 'series' : 'movie';
        const id =
          mediaType === 'tv' && season != null && episode != null
            ? `${imdbId}:${season}:${episode}`
            : imdbId;
        const data = await request<{ streams?: TorrentioStreamRaw[] }>(
          `/api/torrentio/stream/${addonType}/${id}.json`,
        );
        return (data.streams ?? []).map(toStream);
      },
    },
    subtitles: {
      async get(
        mediaType: MediaType,
        imdbId: string,
        season?: number,
        episode?: number,
        release?: SubtitleReleaseHint | null,
      ) {
        const addonType = mediaType === 'tv' ? 'series' : 'movie';
        const id =
          mediaType === 'tv' && season != null && episode != null
            ? `${imdbId}:${season}:${episode}`
            : imdbId;
        const params = new URLSearchParams();
        if (release?.videoHash) params.set('videoHash', release.videoHash);
        if (release?.videoSize != null) params.set('videoSize', String(release.videoSize));
        if (release?.filename) params.set('filename', release.filename);
        const search = params.toString();
        const data = await request<{ subtitles?: SubtitleRaw[] }>(
          `/api/subtitles/subtitles/${addonType}/${id}.json${search ? `?${search}` : ''}`,
        );
        return (data.subtitles ?? [])
          .filter((track) => track.id && track.url && track.lang)
          .filter((track) => !partialCaptions(track.movieReleaseName) && !partialCaptions(track.subtitleFileName))
          .filter((track) => mediaType !== 'tv' || subtitleForEpisode(track, season, episode))
          .map((track) => ({
            id: track.id as string,
            url: track.url as string,
            language: track.lang as string,
            release: track.movieReleaseName || track.subtitleFileName || undefined,
            hashMatch: track.m === 'h',
            ...(typeof track.fpsMilli === 'number' &&
            Number.isFinite(track.fpsMilli) &&
            track.fpsMilli >= 10_000 &&
            track.fpsMilli <= 240_000
              ? { fps: track.fpsMilli / 1000 }
              : {}),
          }));
      },
    },
  };
}

export function posterUrl(
  path: string | null,
  size: 'w185' | 'w342' | 'w500' | 'original' = 'w500',
): string {
  if (!path) return '';
  // Providers that hand back ready-to-use URLs pass through untouched.
  return path.startsWith('http') ? path : `https://image.tmdb.org/t/p/${size}${path}`;
}

export function backdropUrl(
  path: string | null,
  size: 'w780' | 'w1280' | 'original' = 'w1280',
): string {
  if (!path) return '';
  return path.startsWith('http') ? path : `https://image.tmdb.org/t/p/${size}${path}`;
}

export function logoUrl(path: string | null, size: 'w300' | 'w500' | 'original' = 'w500'): string {
  if (!path) return '';
  return path.startsWith('http') ? path : `https://image.tmdb.org/t/p/${size}${path}`;
}

export function stillUrl(
  path: string | null,
  size: 'w300' | 'w780' | 'w1280' | 'original' = 'w300',
): string {
  if (!path) return '';
  return path.startsWith('http') ? path : `https://image.tmdb.org/t/p/${size}${path}`;
}

export function titleHref(item: Pick<MediaSummary, 'id' | 'mediaType'>): string {
  return `/${item.mediaType}/${item.id}`;
}

export function watchHref(
  item: Pick<MediaSummary, 'id' | 'mediaType'>,
  season?: number,
  episode?: number,
): string {
  const base = `/watch/${item.mediaType}/${item.id}`;
  return season != null && episode != null ? `${base}?season=${season}&episode=${episode}` : base;
}
