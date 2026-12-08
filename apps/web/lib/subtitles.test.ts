import { strict as assert } from 'node:assert';
import { test } from 'node:test';
import {
  isNonSpeechCue,
  parseSubtitleCues,
  rankSubtitleTracks,
  releaseTraits,
  rescaleSubtitleCues,
} from './subtitles';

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
