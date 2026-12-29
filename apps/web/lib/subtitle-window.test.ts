import { strict as assert } from 'node:assert';
import { test } from 'node:test';
import { watchSubtitleWindow, type SubtitleWindow } from './subtitle-window';
import type { SubtitleCue } from './subtitles';

const settle = () => new Promise((resolve) => setTimeout(resolve, 0));

test('paused seeking aborts stale reads and a previous episode cannot repaint captions', async () => {
  const video = Object.assign(new EventTarget(), { currentTime: 1, readyState: 1, paused: true, duration: 120 });
  const requests: { at: number; signal: AbortSignal; resolve: (window: SubtitleWindow) => void }[] = [];
  const painted: SubtitleCue[][] = [];
  const dispose = watchSubtitleWindow(
    video as HTMLVideoElement,
    (at, signal) => new Promise((resolve) => requests.push({ at, signal, resolve })),
    () => 0.5,
    (cues) => painted.push(cues),
    () => assert.fail('Available pieces reported missing'),
  );
  assert.equal(requests[0].at, 0.5);
  video.currentTime = 51;
  video.dispatchEvent(new Event('seeking'));
  video.dispatchEvent(new Event('seeked'));
  assert.equal(requests[0].signal.aborted, true);
  assert.equal(requests[1].at, 50.5);
  requests[1].resolve({ startSeconds: 40, endSeconds: 80, cues: [{ start: 50, end: 52, text: '{\\an8}New\\Nline' }] });
  requests[0].resolve({ startSeconds: 0, endSeconds: 30, cues: [{ start: 0, end: 2, text: 'Old' }] });
  await settle();
  assert.deepEqual(painted.at(-1), [{ start: 50, end: 52, text: 'New\nline', align: 8 }]);
  video.currentTime = 65;
  video.dispatchEvent(new Event('timeupdate'));
  assert.equal(requests.length, 2);
  video.currentTime = 76;
  video.dispatchEvent(new Event('timeupdate'));
  assert.equal(requests.length, 3);
  dispose();
  requests[2].resolve({ startSeconds: 65, endSeconds: 105, cues: [] });
  await settle();
  assert.equal(requests[2].signal.aborted, true);
  assert.equal(painted.at(-1)?.[0].text, 'New\nline');
});
