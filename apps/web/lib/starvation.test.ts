import { strict as assert } from 'node:assert';
import { test } from 'node:test';
import { createStartupGate, needsStartupBuffer, raceReadiness, recentStalls, starvationReason, stalledTooLong, stalledWithin, stuckAtPlayhead, type Stall } from './starvation';

test('a transfer that slows just before verification gets extra headroom without delaying a steady racer', () => {
  const opening = (rate: number, lead = 0, pieces = 0) => ({
    mode: 'hls', timeline: { readyMs: 51_000, downloadedBytesAtReady: 32 * 1024 * 1024 },
    torrent: { downloadMbps: rate, pieceBytes: 16 * 1024 * 1024, progressBytes: (2 + pieces) * 16 * 1024 * 1024 },
    remux: { readyAheadSeconds: lead, starvedSeconds: 0 },
  });
  const uneven = createStartupGate();
  const steady = createStartupGate();
  for (const gate of [uneven, steady]) assert.equal(gate(opening(0.64), 0, false, true), 'wait');
  // About 47 of 48 MiB downloaded. Attaching here would skip all the
  // first-segment checks even though verification is seconds away.
  assert.equal(uneven(opening(0.32), 23_000, false, true), 'wait');
  for (const gate of [uneven, steady]) {
    assert.equal(gate(opening(0.64, 0, 1), 27_000, false, true), 'wait');
    assert.equal(gate(opening(0.64, 24.88, 2), 53_000, false, true), 'wait');
  }
  assert.equal(steady(opening(0.64, 24.88, 2), 58_000, false, true), 'play');
  assert.equal(uneven(opening(0.64, 24.88, 2), 58_000, false, true), 'wait');
  assert.equal(uneven(opening(0.64, 24.88, 2), 70_000, false, true), 'wait');
  assert.equal(uneven(opening(0.64, 24.88, 2), 71_000, false, true), 'play');
});

test('a cached probe still leaves room for discovery and cannot hold a race indefinitely', () => {
  const candidate = createStartupGate();
  const cold = { mode: 'hls', remux: { readyAheadSeconds: 0 }, torrent: { downloadMbps: 0 } };
  assert.equal(candidate(cold, 100, false, false), 'wait');
  assert.equal(candidate(cold, 20_100, true, true), 'skip');
  assert.equal(createStartupGate()(cold, 100, false, true), 'play');
});

test('a slow 16 MiB piece with only 11 playable seconds gets time to fill the gap', () => {
  const torrent = { downloadMbps: 0.64, pieceBytes: 16 * 1024 * 1024 };
  const partial = { mode: 'hls', torrent, remux: { readyAheadSeconds: 11, starvedSeconds: 1 } };
  assert.equal(needsStartupBuffer({ ...partial, remux: { readyAheadSeconds: 0, starvedSeconds: 1 } }, 100, 0), true);
  assert.equal(needsStartupBuffer(partial, 25_000, 0), true);
  assert.equal(needsStartupBuffer(partial, 40_000, 15_000), true);
  assert.equal(needsStartupBuffer(partial, 42_000, 17_000), false);
  assert.equal(needsStartupBuffer({ ...partial, remux: { readyAheadSeconds: 35, starvedSeconds: 0 } }, 26_000, 1_000), false);
});

test('a resume near the end of a verified piece covers the next verification even past 20 seconds', () => {
  const pieceBytes = 16 * 1024 * 1024;
  const nearEdge = {
    mode: 'hls', torrent: { downloadMbps: 0.64, pieceBytes, progressBytes: 3 * pieceBytes },
    timeline: { downloadedBytesAtReady: 2 * pieceBytes },
    remux: { readyAheadSeconds: 3.585, starvedSeconds: 20 },
  };
  assert.equal(needsStartupBuffer(nearEdge, 45_000, 20_000), true);
  assert.equal(needsStartupBuffer(nearEdge, 49_500, 24_500), false);
  const slower = { ...nearEdge, torrent: { ...nearEdge.torrent, downloadMbps: 0.42 } };
  assert.equal(needsStartupBuffer(slower, 68_000, 30_000), false, 'never delay playable video indefinitely');
});

test('a single unusual rate sample cannot undo measured progress across large pieces', () => {
  const pieceBytes = 16 * 1024 * 1024;
  for (const downloadMbps of [0, 0.37, 0.62, 2.5]) {
    const session = {
      mode: 'hls', torrent: { pieceBytes, downloadMbps, progressBytes: 3 * pieceBytes },
      timeline: { readyMs: 55_000, downloadedBytesAtReady: 2 * pieceBytes },
      remux: { readyAheadSeconds: 0, starvedSeconds: 31 },
    };
    // At 40:39 this piece was verified in 25 s. The first segment
    // needed the next piece as well. A single 0.37 MiB/s reading
    // at 31 s used to attach immediately, bypassing the safety margin.
    assert.equal(needsStartupBuffer(session, 31_000, 0), true);
    assert.equal(needsStartupBuffer(session, 60_000, 0), false);
    // At 40:57 the first segment arrived in 25 s with just 3.6 s left.
    const ready = { ...session, remux: { readyAheadSeconds: 3.6, starvedSeconds: 10 } };
    assert.equal(needsStartupBuffer(ready, 35_000, 10_000), true);
    assert.equal(needsStartupBuffer(ready, 55_000, 30_000), false);
  }
});

test('a quick start, finished converter or fast peer needs no extra buffer', () => {
  const torrent = { downloadMbps: 0.64, pieceBytes: 16 * 1024 * 1024 };
  const live = { mode: 'hls', torrent, remux: { readyAheadSeconds: 2, starvedSeconds: 0 } };
  assert.equal(needsStartupBuffer(live, 100, 0), false);
  assert.equal(needsStartupBuffer({ ...live, mode: 'direct' }, 25_000, 0), false);
  assert.equal(needsStartupBuffer({ ...live, remux: { readyAheadSeconds: 2, starvedSeconds: null } }, 25_000, 0), false);
  for (const downloadMbps of [0, 0.01, 3.2]) {
    assert.equal(needsStartupBuffer({ ...live, torrent: { ...torrent, downloadMbps } }, 25_000, 0), false);
  }
  assert.equal(needsStartupBuffer({ ...live, torrent: { downloadMbps: 0.64 } }, 25_000, 0), false);
});

test('a slow opening straddling two pieces must verify new data for extra time', () => {
  const unit = 16 * 1024 * 1024;
  const torrent = { downloadMbps: 0.64, pieceBytes: unit, progressBytes: 2 * unit };
  const session = { mode: 'hls', torrent, timeline: { downloadedBytesAtReady: 2 * unit },
    remux: { readyAheadSeconds: 0, starvedSeconds: 42 } };
  assert.equal(needsStartupBuffer(session, 42_000, 0), false);
  const progressing = { ...session, torrent: { ...torrent, progressBytes: 3 * unit } };
  assert.equal(needsStartupBuffer(progressing, 42_000, 0), true);
  assert.equal(needsStartupBuffer(progressing, 60_000, 0), false);
  const boundary = { ...session, torrent: { ...torrent, downloadMbps: 0.74, progressBytes: 4 * unit },
    remux: { readyAheadSeconds: 22, starvedSeconds: 3 } };
  // Two pieces took 50 seconds even though the latest burst suggests 21.6 s per piece.
  assert.equal(needsStartupBuffer(boundary, 53_000, 3_000), true);
  assert.equal(needsStartupBuffer(boundary, 56_000, 6_000), false);
});

test('a brief gap between a slow index and the first read does not disable startup buffering', () => {
  const opening = { mode: 'hls', timeline: { readyMs: 52_000 }, remux: { readyAheadSeconds: 0, starvedSeconds: 0 } };
  for (const downloadMbps of [0, 0.35]) {
    const status = { ...opening, torrent: { downloadMbps, pieceBytes: 16 * 1024 * 1024 } };
    assert.equal(needsStartupBuffer(status, 100, 0), true);
    assert.equal(needsStartupBuffer(status, 20_000, 0), false);
    assert.equal(needsStartupBuffer({ ...status, timeline: { readyMs: 12 } }, 100, 0), false);
    assert.equal(needsStartupBuffer({ ...status, remux: { readyAheadSeconds: 12, starvedSeconds: 1 } }, 100, 0), false);
  }
});

test('a cached probe alone cannot cancel a playable HLS backup', () => {
  const cold = { mode: 'hls', remux: { readyAheadSeconds: 0 }, torrent: { downloadMbps: 0 } };
  assert.equal(raceReadiness(cold, 0, true), 'wait');
  assert.equal(raceReadiness(cold, 19_999, true), 'wait');
  assert.equal(raceReadiness(cold, 20_000, true), 'skip');
  assert.equal(raceReadiness(cold, 20_000, false), 'play', 'still the only candidate');
  const downloading = { ...cold, torrent: { downloadMbps: 1.5 } };
  assert.equal(raceReadiness(downloading, 20_000, true), 'wait');
  assert.equal(raceReadiness(downloading, 40_000, true), 'skip');
  assert.equal(raceReadiness({ mode: 'hls', remux: { readyAheadSeconds: 1 } }, 0, true), 'play');
  assert.equal(raceReadiness({ mode: 'direct' }, 0, true), 'play');
  assert.equal(raceReadiness({ mode: 'hls' }, 0, true), 'play', 'older Core');
});

test('one long wait on the loader is starvation', () => {
  assert.equal(stalledTooLong([{ start: 0, end: null }], 19_000), false);
  assert.equal(stalledTooLong([{ start: 0, end: null }], 20_000), true);
});

test('a trickling source that stops at every segment is starvation too', () => {
  // Shark Tank S14E06 from one peer: ~10 s stops between 8 s of playback.
  const stalls: Stall[] = [];
  let at = 0;
  for (let i = 0; i < 4; i += 1) {
    stalls.push({ start: at, end: at + 10_000 });
    at += 18_000;
  }
  assert.equal(stalledWithin(stalls, at), 40_000);
  assert.equal(stalledTooLong(stalls, at), false);
  stalls.push({ start: at, end: null });
  assert.equal(stalledTooLong(stalls, at + 200), false);
  assert.equal(starvationReason(stalls, at + 3_000, 0.25, 1), 'slow');
});

test('a long startup followed by uninterrupted playback never fails over on an idle swarm', () => {
  const closed = [{ start: 0, end: 33_834 }];
  // The December 29 report: 50 seconds of normal play after startup.
  assert.equal(starvationReason(closed, 84_000, 0, 0.595), null);
  assert.equal(starvationReason(closed, 84_000, 0, 0.595, { readyAheadSeconds: 96 }), null);
});

test('a converter with media ready or paused at its lead is not starved', () => {
  const wait = [{ start: 0, end: null }];
  assert.equal(starvationReason(wait, 23_000, 0, 1, { readyAheadSeconds: 8 }), null);
  assert.equal(starvationReason(wait, 41_000, 0, 1, { pausedAhead: true }), null);
  assert.equal(starvationReason(wait, 23_000, 0, 1, { readyAheadSeconds: 0 }), 'slow');
  assert.equal(starvationReason(wait, 23_000, 3, 1, { readyAheadSeconds: 0 }), null);
  assert.equal(starvationReason(wait, 41_000, 3, 1, { readyAheadSeconds: 0 }), 'stuck');
  assert.equal(starvationReason(wait, 23_000, 0, 1), 'slow');
});

test('use the converter wait only after playback actually runs dry', () => {
  const outage = { readyAheadSeconds: 0.1, starvedSeconds: 33 };
  const wait = [{ start: 40_000, end: null }];
  assert.equal(starvationReason([], 41_000, 0, 1, outage), null);
  assert.equal(starvationReason(wait, 40_800, 0, 1, outage), null);
  assert.equal(starvationReason(wait, 41_000, 0, 1, outage), 'slow');
  assert.equal(starvationReason(wait, 41_000, 0.2, 1, outage), null);
  assert.equal(starvationReason(wait, 41_000, 0, 1, { ...outage, readyAheadSeconds: 8 }), null);
  assert.equal(starvationReason(wait, 41_000, 0, 1, { ...outage, starvedSeconds: 13 }), null);
});

test('the odd hiccup is not', () => {
  const stalls: Stall[] = [
    { start: 0, end: 12_000 },
    { start: 50_000, end: 62_000 },
  ];
  assert.equal(stalledTooLong(stalls, 70_000), false);
  // Stops older than the window no longer count.
  assert.equal(stalledWithin([{ start: 0, end: 30_000 }], 150_000), 0);
  assert.deepEqual(recentStalls([{ start: 0, end: 30_000 }, { start: 140_000, end: null }], 150_000), [
    { start: 140_000, end: null },
  ]);
});

test('a stall Core cannot feed moves on even when the swarm looks fast', () => {
  const open: Stall[] = [{ start: 0, end: null }];
  assert.equal(stuckAtPlayhead(open, 39_000, 0.4), false);
  assert.equal(stuckAtPlayhead(open, 40_000, 0.4), true);
  assert.equal(stuckAtPlayhead(open, 40_000, undefined), true);
  // Core has segments ready: the wait is elsewhere, not the swarm.
  assert.equal(stuckAtPlayhead(open, 60_000, 12), false);
  assert.equal(stuckAtPlayhead([{ start: 0, end: 50_000 }], 60_000, 0), false);
});

test('a cold resume two seconds from a segment boundary covers a three-second transfer', () => {
  const pieceBytes = 16 * 1024 * 1024;
  const start = {
    mode: 'hls', timeline: { downloadedBytesAtReady: 2 * pieceBytes, readyMs: 6674 },
    torrent: { downloadMbps: 4.94, pieceBytes, progressBytes: 2 * pieceBytes },
    remux: { readyAheadSeconds: 0, starvedSeconds: 0 },
  };
  const partial = { ...start, torrent: { ...start.torrent, progressBytes: 3 * pieceBytes },
    remux: { readyAheadSeconds: 2.108, starvedSeconds: 0 } };
  const gate = createStartupGate(true);
  assert.equal(gate(start, 0, false, true), 'wait');
  assert.equal(gate(partial, 3300, false, true), 'wait');
  assert.equal(gate(partial, 5300, false, true), 'play');
  assert.equal(needsStartupBuffer(partial, 35_000, 10_000, false, true), true, 'slow measured piece');
  assert.equal(createStartupGate(false)(start, 0, false, true), 'play');
  assert.equal(createStartupGate(true)(partial, 0, false, true), 'play', 'cached start');
  assert.equal(needsStartupBuffer({ ...partial, remux: { readyAheadSeconds: 7, starvedSeconds: 0 } },
    3300, 0, false, true), false);
});
