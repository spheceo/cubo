import { cleanSubtitleCue, type SubtitleCue } from './subtitles';

export type SubtitleWindow = {
  startSeconds: number | null;
  endSeconds: number | null;
  cues: SubtitleCue[];
};

export type LoadSubtitleWindow = (position: number, signal: AbortSignal) => Promise<SubtitleWindow>;

/** Follow the media clock, including a seek while paused. Quiet scenes
 *  are valid windows. Missing pieces are retried, and a late response
 *  from a previous position or episode must never repaint the player. */
export function watchSubtitleWindow(
  video: HTMLVideoElement,
  load: LoadSubtitleWindow,
  offset: () => number,
  paint: (cues: SubtitleCue[]) => void,
  unavailable: () => void,
) {
  let request: AbortController | null = null;
  let retry: ReturnType<typeof setTimeout> | undefined;
  let misses = 0;
  let start = Infinity;
  let end = -Infinity;
  let retained: SubtitleCue[] = [];
  let stopped = false;
  const current = () => Math.max(0, video.currentTime - offset());

  function refresh() {
    if (stopped || request || retry || video.seeking || !video.readyState || video.ended) return;
    const position = current();
    if (position >= start && (end > position + 6 || end >= video.duration - 0.2)) return;
    const controller = new AbortController();
    request = controller;
    void load(position, controller.signal).then((window) => {
      if (controller.signal.aborted) return;
      const { startSeconds, endSeconds } = window;
      if (startSeconds === null || endSeconds === null || endSeconds < position - 0.5 || startSeconds > position + 1) {
        throw new Error('Subtitle pieces are still buffering');
      }
      start = Math.max(0, startSeconds - 1);
      end = endSeconds;
      misses = 0;
      const cues = window.cues.map(cleanSubtitleCue).filter((cue): cue is SubtitleCue => cue != null);
      // A long cue can begin before the look-behind of the next window.
      retained = [...retained.filter((cue) => cue.start < startSeconds && cue.end > position), ...cues];
      paint(retained);
    }).catch(() => {
      if (controller.signal.aborted) return;
      if (++misses >= 4) unavailable();
    }).finally(() => {
      if (controller.signal.aborted) return;
      request = null;
      if (misses || end < current() + 6) {
        retry = setTimeout(() => {
          retry = undefined;
          if (misses && (!video.paused || misses < 4)) refresh();
        }, misses ? 750 : 1_000);
      }
    });
  }
  function cancel() {
    request?.abort();
    request = null;
    clearTimeout(retry);
    retry = undefined;
  }
  function onSeek() {
    cancel();
    misses = 0;
    if (current() < start || current() > end) {
      start = Infinity;
      end = -Infinity;
      retained = [];
      paint([]);
    }
    refresh();
  }
  video.addEventListener('seeking', cancel);
  video.addEventListener('seeked', onSeek);
  video.addEventListener('loadedmetadata', refresh);
  video.addEventListener('timeupdate', refresh);
  video.addEventListener('play', refresh);
  refresh();
  return () => {
    stopped = true;
    cancel();
    video.removeEventListener('seeking', cancel);
    video.removeEventListener('seeked', onSeek);
    video.removeEventListener('loadedmetadata', refresh);
    video.removeEventListener('timeupdate', refresh);
    video.removeEventListener('play', refresh);
  };
}
