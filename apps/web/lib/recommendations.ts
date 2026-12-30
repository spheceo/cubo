import type { LibraryItem, MediaDetails, MediaSummary, MediaType } from '@cubo/core';

export interface Seed {
  item: LibraryItem;
  weight: number;
}

export interface SeedCatalog extends Seed {
  details?: MediaDetails;
  related?: MediaSummary[];
}

const DAY = 86_400_000;
const MAX_SEEDS = 4;

export const titleKey = (item: { mediaType: MediaType; id: number }) =>
  `${item.mediaType}:${item.id}`;

function historyKey(item: LibraryItem) {
  return `${item.mediaType}:${item.mediaId}`;
}

/** Aggregate by title before ranking. Sampling a pilot is weak evidence,
 * finishing it is stronger, and the 50th episode carries little extra weight.
 * Hiding a card affects visibility only, so use the original history here. */
export function recommendationSeeds(history: LibraryItem[], now: number): Seed[] {
  const titles = new Map<string, { item: LibraryItem; watched: number }>();
  for (const item of history) {
    if (item.positionSeconds < 120 || item.durationSeconds <= 0 || item.progress < 0.2) continue;
    const key = historyKey(item);
    const title = titles.get(key) ?? { item, watched: 0 };
    if (item.lastWatchedAt > title.item.lastWatchedAt) title.item = item;
    const days = Math.max(0, now - item.lastWatchedAt) / DAY;
    title.watched += Math.min(1, item.progress) ** 2 * 2 ** (-days / 60);
    titles.set(key, title);
  }
  return [...titles.values()].map(({ item, watched }) => ({
    item,
    weight: (1 - Math.exp(-watched)) * 2 ** (-Math.max(0, now - item.lastWatchedAt) / (60 * DAY)),
  })).filter(({ weight }) => weight >= 0.12)
    .sort((a, b) => b.weight - a.weight || b.item.lastWatchedAt - a.item.lastWatchedAt)
    .slice(0, MAX_SEEDS);
}

// Binary cosine similarity. Two shared genres matter more for a focused
// mystery than for a show carrying eight different tags.
function overlap<T>(left: Set<T>, right: Set<T>) {
  if (!left.size || !right.size) return 0;
  let common = 0;
  for (const value of left) if (right.has(value)) common++;
  return common / Math.sqrt(left.size * right.size);
}

const STOP_WORDS = new Set((
  'with from that this their there these those about after before where which under around through ' +
  'while finds world lives first other together people himself herself have they when into more each ' +
  'them must will then than life find make only what years young becomes takes come over'
).split(' '));

function terms(text: string) {
  // Short roots let a synopsis saying “mysterious” meet one saying
  // “mystery”. Limit vocabulary to the current catalogue response.
  const words = text.toLowerCase().match(/\p{L}{4,}/gu) ?? [];
  return new Set(words.filter((word) => !STOP_WORDS.has(word)).map((word) => word.slice(0, 6)));
}

function quality(item: MediaSummary) {
  // Shrink small samples toward an ordinary rating, so a single 10/10
  // cannot push an obscure release to the front.
  const votes = Math.max(0, item.voteCount ?? 50);
  const average = item.voteAverage > 0 ? Math.min(10, item.voteAverage) : 6;
  return Math.max(0, (average - 5) / 5) * (votes / (votes + 100));
}

export function recommend(
  history: LibraryItem[],
  sources: SeedCatalog[],
  trending: MediaSummary[],
  today: string,
) {
  const seen = new Set(history.map(historyKey));
  const pool = new Map<string, MediaSummary>();
  const seeds = sources.map(({ item, weight, related, details }) => {
    const ranks = new Map<string, number>();
    for (const candidate of related ?? []) {
      const key = titleKey(candidate);
      if (!ranks.has(key)) ranks.set(key, ranks.size);
      pool.set(key, candidate);
    }
    return {
      item, weight, ranks,
      genres: new Set(details?.genreIds),
      words: terms(details?.overview ?? ''),
    };
  });
  for (const title of trending) pool.set(titleKey(title), title);

  const unseen = (title: MediaSummary) => !seen.has(titleKey(title)) && !!title.title.trim()
    && !!(title.backdropPath || title.posterPath) && !!title.releaseDate && title.releaseDate <= today;
  const ranked = [...pool.values()].filter(unseen).flatMap((title) => {
    const genres = new Set(title.genreIds);
    const words = terms(title.overview);
    const matches = seeds.map((seed) => {
      if (seed.item.mediaType !== title.mediaType) return 0;
      const rank = seed.ranks.get(titleKey(title));
      const tagMatch = overlap(genres, seed.genres);
      const textMatch = overlap(words, seed.words);
      // A common broad genre alone isn't enough to claim a connection.
      if (rank == null && (tagMatch < 0.65 || textMatch < 0.08)) return 0;
      const provider = rank == null ? 0 : 1 / (1 + rank / 10);
      return seed.weight * (0.45 * provider + 0.3 * tagMatch + 0.25 * Math.min(1, 5 * textMatch));
    });
    // Reward agreement without letting several weak matches displace
    // a close one, or endlessly amplifying popular titles.
    const best = Math.max(0, ...matches);
    const rest = matches.reduce((sum, value) => sum + value, 0) - best;
    const score = (best + 0.35 * rest) * (1 + 0.35 * quality(title));
    return score > 0 ? [{ title, matches, score }] : [];
  }).sort((a, b) => b.score - a.score || a.title.id - b.title.id);

  // Only credit a specific watched title for recommendations it contributed to.
  const rows = seeds.flatMap(({ item }, index) => {
    const matches = ranked.filter((entry) => entry.matches[index] > 0);
    if (!matches.length) return [];
    matches.sort((a, b) => (b.matches[index] - a.matches[index]) + (b.score - a.score));
    return [{ seed: item, titles: matches.map(({ title }) => title) }];
  });
  return { picks: ranked.map(({ title }) => title), rows, fallback: trending.filter(unseen) };
}
