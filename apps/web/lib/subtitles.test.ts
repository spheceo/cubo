import { strict as assert } from 'node:assert';
import { test } from 'node:test';
import { createClient } from '@cubo/core';
import {
  fullCaptionAlternatives,
  isNonSpeechCue,
  cueLookup,
  loadSubtitleCues,
  parseSubtitleCues,
  pickReleaseTrack,
  rankSubtitleTracks,
  releaseTraits,
  rescaleSubtitleCues,
} from './subtitles';

test('a full dialogue alternative displaces an unlabelled signs-only file, even if the sparse file was first', () => {
  const track = (length: number, end: number) => ({ cues: Array.from({ length }, () => ({ end })) });
  const sparse = track(11, 3046);
  const full = track(508, 3047);
  assert.deepEqual(fullCaptionAlternatives([sparse, full], 3120), [full]);
  assert.deepEqual(fullCaptionAlternatives([full, sparse], 3120), [full]);
  assert.deepEqual(fullCaptionAlternatives([sparse], 3120), [sparse]);
  const short = track(240, 480);
  assert.deepEqual(fullCaptionAlternatives([sparse, short], 3120), [sparse, short]);
  assert.deepEqual(fullCaptionAlternatives([sparse, full], 600), [sparse, full]);
});

test('the external list excludes forced tracks even when the provider attaches the label to a group', async () => {
  const original = globalThis.fetch;
  const plain = { lang: 'eng', url: 'https://subs.test/file', movieReleaseName: 'Series.S03E01.WEB-GROUP' };
  globalThis.fetch = (async () => Response.json({ subtitles: [
    { ...plain, id: 'dialogue', season: 3, episode: 1 },
    { ...plain, id: 'partial', subtitleFileName: 'Series.S03E01.WEB-GROUPforced.srt' },
    { ...plain, id: 'signs', subtitleFileName: 'Series.S03E01.Signs.and.Songs.srt' },
    { ...plain, id: 'wrong', season: 3, episode: 2 },
    { ...plain, id: 'wrong-file', subtitleFileName: 'Series.S03E02.1080p.srt' },
    { ...plain, id: 'forced', movieReleaseName: 'Series.S03E01.WEB-GROUP-en-forced' },
    { ...plain, id: 'title', movieReleaseName: 'Forced.Entry.1080p' },
  ] })) as typeof fetch;
  try {
    const results = await createClient().subtitles.get('tv', 'tt1234567', 3, 1);
    assert.deepEqual(results.map((track) => track.id), ['dialogue', 'title']);
  } finally {
    globalThis.fetch = original;
  }
});

test('ASS drawings never turn into coordinate lists in the dialogue', () => {
  const cues = parseSubtitleCues(
    '00:00:00.000 --> 00:00:02.000\n{\\p1}m 1 1 l 2 2\n\n00:00:03.000 --> 00:00:04.000\n{\\p1}m 2 2 l 4 4{\\p0}Hello',
  );
  assert.deepEqual(cues, [{ start: 3, end: 4, text: 'Hello' }]);
});

test('a saved release can be restored without overriding exact timing or an explicit choice', () => {
  const tracks = [{ id: 'first' }, { id: 'synced' }, { id: 'exact', hashMatch: true }];
  const failed = new Set<string>();
  const timing = ({ id }: { id: string }) => id === 'synced' ? { trackId: id, at: 1 } : undefined;
  assert.equal(pickReleaseTrack(tracks.slice(0, 2), failed, null, timing)?.id, 'synced');
  assert.equal(pickReleaseTrack(tracks, failed, null, timing)?.id, 'exact');
  assert.equal(pickReleaseTrack(tracks, failed, 'first', timing)?.id, 'first');
  assert.equal(pickReleaseTrack(tracks, failed, null, ({ id }) =>
    id === 'synced' ? { trackId: id, at: 1, manual: true } : undefined)?.id, 'synced');
  failed.add('first');
  failed.add('exact');
  assert.equal(pickReleaseTrack(tracks, failed, 'first', timing)?.id, 'synced');
  failed.add('synced');
  assert.equal(pickReleaseTrack(tracks, failed, null, timing), undefined);
});

test('ASS override tags are stripped from cue text', () => {
  const [cue] = parseSubtitleCues(
    "WEBVTT\n\n00:00:01.000 --> 00:00:03.000\n{\\an8}wrong, and I'm starting to realise\\Nhow difficult {\\i1}this{\\i0} game is.\n",
  );
  assert.equal(cue?.text, "wrong, and I'm starting to realise\nhow difficult this game is.");
});

test('ASS \\anN placement is kept on the cue', () => {
  const cues = parseSubtitleCues(
    'WEBVTT\n\n00:00:01.000 --> 00:00:02.000\n{\\an8}top line\n\n00:00:03.000 --> 00:00:04.000\n{\\an2}bottom line\n\n00:00:05.000 --> 00:00:06.000\nplain line\n',
  );
  assert.equal(cues[0]?.align, 8);
  assert.equal(cues[1]?.align, undefined);
  assert.equal(cues[2]?.align, undefined);
});

test('release traits name the group and source', () => {
  assert.deepEqual(releaseTraits('Season 2/Under.the.Dome.S02E01.720p.BluRay.x264-DEMAND.mkv'), {
    group: 'demand',
    source: 'bluray',
  });
  assert.deepEqual(releaseTraits('Under.the.Dome.S02E01.HDTV.x264-LOL'), { group: 'lol', source: 'hdtv' });
  assert.deepEqual(releaseTraits('Show.S01E01.1080p.AMZN.WEB-DL'), { group: null, source: 'web' });
  assert.deepEqual(releaseTraits('Movie (2010) 1080p WEBRip x265-RARBG [eztv]'), { group: 'rarbg', source: 'web' });
  assert.deepEqual(releaseTraits(null), { group: null, source: null });
});

const DOME = [
  { id: 'lol', release: 'Under.the.Dome.S02E01.HDTV.x264-LOL' },
  { id: 'krissz', release: 'Under.the.Dome.S02E01.WEB-DL.x264.Hun.Eng-Krissz' },
  { id: 'demand', release: 'Under.the.Dome.S02E01.BDRip.x264-DEMAND' },
  { id: 'none' },
];

test('the track from the playing release group comes first', () => {
  const ranked = rankSubtitleTracks(DOME, ['Under.the.Dome.S02E01.720p.BluRay.x264-DEMAND.mkv']);
  assert.equal(ranked[0]?.id, 'demand');
});

test('without a group match, the same kind of source beats an HDTV capture', () => {
  const ranked = rankSubtitleTracks(DOME, ['Under.the.Dome.S02E01.1080p.WEB-DL.DD5.1.H.264-NTb.mkv']);
  assert.deepEqual(ranked.map((track) => track.id), ['krissz', 'demand', 'lol', 'none']);
});

test('the torrent name fills in what the file name leaves out', () => {
  const ranked = rankSubtitleTracks(DOME, ['episode01.mkv', 'Under.the.Dome.S02.720p.BluRay.x264-DEMAND']);
  assert.equal(ranked[0]?.id, 'demand');
});

test('a hash match beats every name match, and nothing known keeps the provider order', () => {
  const tracks = [...DOME, { id: 'hash', hashMatch: true }];
  assert.equal(rankSubtitleTracks(tracks, ['Under.the.Dome.S02E01.720p.BluRay.x264-DEMAND.mkv'])[0]?.id, 'hash');
  assert.deepEqual(rankSubtitleTracks(DOME, [null]).map((track) => track.id), ['lol', 'krissz', 'demand', 'none']);
  const competingHashes = [
    { id: 'hash-a', hashMatch: true, release: 'Under.the.Dome.S02E01.BDRip.x264-DEMAND' },
    { id: 'hash-b', hashMatch: true },
  ];
  assert.deepEqual(
    rankSubtitleTracks(competingHashes, ['Under.the.Dome.S02E01.720p.BluRay.x264-DEMAND.mkv']).map(
      (track) => track.id,
    ),
    ['hash-a', 'hash-b'],
  );
});

test('rescaleSubtitleCues retimes standard frame-rate mismatches', () => {
  const cues = [{ start: 10, end: 12, text: 'hello', align: 8 }];
  const scaled = rescaleSubtitleCues(cues, 23.976, 25);
  const ratio = 23.976 / 25;
  assert.notEqual(scaled, cues);
  assert.ok(Math.abs((scaled[0]?.start ?? 0) - 10 * ratio) < 1e-9);
  assert.ok(Math.abs((scaled[0]?.end ?? 0) - 12 * ratio) < 1e-9);
  assert.equal(scaled[0]?.text, 'hello');
  assert.equal(scaled[0]?.align, 8);
  assert.equal(cues[0]?.start, 10);
});

test('rescaleSubtitleCues leaves matching, missing, and extreme rates untouched', () => {
  const cues = [{ start: 10, end: 12, text: 'hello' }];
  assert.equal(rescaleSubtitleCues(cues, null, 25), cues);
  assert.equal(rescaleSubtitleCues(cues, 24.999, 25), cues);
  assert.equal(rescaleSubtitleCues(cues, 10, 25), cues);
});

test('a matching frame rate ranks ahead of a mismatched one', () => {
  const tracks = [
    { id: 'mismatch', fps: 25 },
    { id: 'match', fps: 23.98 },
    { id: 'unknown' },
  ];
  assert.deepEqual(
    rankSubtitleTracks(tracks, [null], 23.976).map((track) => track.id),
    ['match', 'unknown', 'mismatch'],
  );
  assert.deepEqual(
    rankSubtitleTracks(tracks, [null]).map((track) => track.id),
    ['mismatch', 'match', 'unknown'],
  );
});

test('isNonSpeechCue spots lyrics, sound effects, and subtitler credits', () => {
  assert.equal(isNonSpeechCue('♪ never gonna give you up ♪'), true);
  assert.equal(isNonSpeechCue('[DOOR SLAMS]'), true);
  assert.equal(isNonSpeechCue('  (indistinct chatter)  '), true);
  assert.equal(isNonSpeechCue('Synced by example\nOpenSubtitles.org'), true);
  assert.equal(isNonSpeechCue('A line of dialogue'), false);
  assert.equal(isNonSpeechCue('[DOOR SLAMS]\nWhat was that?'), false);
});

test('overlapping dialogue and signs stay visible across nested cues, gaps and rewinds', () => {
  const lookup = cueLookup([
    { start: 0, end: 20, text: 'Sign', align: 8 },
    { start: 1, end: 4, text: 'First' },
    { start: 2, end: 3, text: 'Second' },
    { start: 4, end: 5, text: 'Third' },
  ]);
  const lines = (time: number) => lookup(time).map((c) => c.text).sort();
  assert.deepEqual(lines(0), ['Sign']);
  assert.deepEqual(lines(2.1), ['First\nSecond', 'Sign']);
  assert.equal(lookup(2.2), lookup(2.3));
  assert.deepEqual(lines(3), ['First', 'Sign']);
  assert.deepEqual(lines(4), ['Sign', 'Third']);
  assert.deepEqual(lines(13), ['Sign']);
  assert.deepEqual(lines(20), []);
  assert.deepEqual(lines(2.4), ['First\nSecond', 'Sign']);
  assert.deepEqual(lines(-1), []);
});

test('empty tracks retry and a long series does not retain every episode in memory', async () => {
  const original = globalThis.fetch;
  let calls = 0;
  globalThis.fetch = (async () => new Response(++calls === 1 ? '' : '00:00:01.000 --> 00:00:02.000\nLine')) as typeof fetch;
  try {
    assert.deepEqual(await loadSubtitleCues('/episode0'), []);
    const first = await loadSubtitleCues('/episode0');
    assert.equal(first[0].text, 'Line');
    assert.equal(await loadSubtitleCues('/episode0'), first);
    for (let i = 1; i <= 8; i++) await loadSubtitleCues(`/episode${i}`);
    assert.notEqual(await loadSubtitleCues('/episode0'), first);
    assert.equal(calls, 11);
  } finally {
    globalThis.fetch = original;
  }
});
