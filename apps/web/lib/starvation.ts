/** A completed mid-playback stall, or the current wait (end is null). */
export interface Stall {
  start: number;
  end: number | null;
}

/** The overlay up this long in one go means the source cannot keep up. */
export const STARVED_SWITCH_MS = 20_000;
/** A trickling source rarely holds the overlay that long: each segment
 *  arrives late, plays, and the overlay comes back (Shark Tank S14E06 from
 *  one peer: 5–15 s stops every 8 s segment). This much overlay within the
 *  window means the same. */
export const STARVED_WINDOW_MS = 90_000;
export const STARVED_WINDOW_STALL_MS = 30_000;

/** A swarm can download fast overall and still never deliver the pieces
 *  at the playhead (Devil's Hour, 2026-10-21: 0.6 MiB/s against 0.97
 *  needed, but the one segment waited 55 s until Core gave up). After
 *  this long on one stall with Core holding under a second ahead, the
 *  source moves on whatever its throughput says. */
export const STARVED_HARD_SWITCH_MS = 40_000;
const STUCK_READY_AHEAD_SECONDS = 1;
// At 655 KiB/s a 16 MiB piece takes 25 s. A resume near its end can
// require almost that entire interval before playback can keep up.
const MAX_STARTUP_BUFFER_MS = 30_000;

type StartupStatus = {
  mode?: string;
  remux?: { readyAheadSeconds?: number; starvedSeconds?: number | null };
  torrent?: { downloadMbps: number; pieceBytes?: number; progressBytes?: number; finished?: boolean };
  timeline?: { readyMs?: number; downloadedBytesAtReady?: number };
};

function estimatedPieceMs({ torrent }: StartupStatus): number {
  if (!torrent?.pieceBytes) return 0;
  return torrent.downloadMbps > 0
    ? 1_000 * torrent.pieceBytes / (1024 * 1024 * torrent.downloadMbps)
    : Infinity;
}

/** Per candidate. A temporary slowdown during the first transfer is
 *  evidence that the next piece can take longer than the average too. */
export function createStartupGate(resuming = false) {
  let plannedAt: number | undefined;
  let playableAt: number | undefined;
  let sawTransfer = false;
  let uneven = false;
  return (status: StartupStatus, now: number, competing: boolean, discoveryDone: boolean) => {
    plannedAt ??= now;
    const waitingMs = now - plannedAt;
    if ((status.remux?.readyAheadSeconds ?? 0) > 0) playableAt ??= now;
    if (playableAt == null) {
      const pieceMs = estimatedPieceMs(status);
      if (pieceMs >= 8_000 && pieceMs <= STARVED_HARD_SWITCH_MS) sawTransfer = true;
      if (sawTransfer && waitingMs >= 4_000 && pieceMs > STARVED_HARD_SWITCH_MS) uneven = true;
    }
    if (needsStartupBuffer(status, waitingMs, now - (playableAt ?? now), uneven, resuming)) return 'wait';
    if (discoveryDone && !competing) return 'play';
    return raceReadiness(status, waitingMs, competing);
  };
}

/** A slow, large piece can deliver only a few seconds at the resume
 *  point, with the next piece still a full transfer away. Let the
 *  converter get a head start. Count time it has already spent getting
 *  that next piece, and release as soon as the gap is covered. */
export function needsStartupBuffer(
  status: StartupStatus, waitingMs: number, playableMs: number, uneven = false, resuming = false,
): boolean {
  const { torrent, remux } = status;
  const lead = remux?.readyAheadSeconds;
  if (status.mode !== 'hls' || lead == null || remux?.starvedSeconds == null
    || !torrent?.pieceBytes || torrent.finished) return false;
  const rateMs = estimatedPieceMs(status);
  const initial = status.timeline?.downloadedBytesAtReady;
  const newBytes = initial == null ? 0 : Math.max(0, (torrent.progressBytes ?? 0) - initial);
  if (lead <= 0) {
    // A keyframe and its closing boundary may straddle two pieces.
    // Once a piece actually arrived, a momentary dip in throughput
    // must not disable the margin while waiting for the second piece.
    if (newBytes > 0) return waitingMs < STARVED_HARD_SWITCH_MS + STARVED_SWITCH_MS;
    if (rateMs < 8_000) {
      // On a resume, even a fast transfer can uncover just the tail of
      // a segment. Wait to measure that tail before handing off to HLS.
      return resuming && initial != null && rateMs >= 2_000 && waitingMs < 2 * rateMs + 500;
    }
    // The transfer can go idle between a slow probe and the first read.
    if (!uneven && rateMs > STARVED_HARD_SWITCH_MS) {
      return (status.timeline?.readyMs ?? 0) >= 4_000 && waitingMs < STARVED_SWITCH_MS;
    }
    return waitingMs < STARVED_HARD_SWITCH_MS;
  }
  // A cached start can already have more pieces ready for conversion.
  const firstMs = waitingMs - playableMs;
  // Prefer actual verification time over a burst or a temporary gap.
  // With no useful measurement, start the playable media immediately.
  const pieces = Math.ceil(newBytes / torrent.pieceBytes);
  const observedMs = pieces > 0 ? firstMs / pieces : 0;
  const pieceMs = Math.max(observedMs, rateMs <= STARVED_HARD_SWITCH_MS ? rateMs : 0);
  // A cold 16 MiB transfer at 5 MiB/s can leave only 2 s playable.
  // Cover the missing fraction plus a small conversion margin. A cached
  // resume or sufficient ready media still plays immediately.
  if (resuming && newBytes > 0 && firstMs >= 1_000 && pieceMs >= 2_000 && pieceMs < 8_000) {
    return lead * 1_000 + playableMs < pieceMs + 750;
  }
  if (firstMs < 4_000) return false;
  // On an uneven connection allow half a piece interval for a slowdown.
  // The same 30 s cap applies, and a new segment can end the wait early.
  const targetMs = (uneven ? 1.5 : 1) * pieceMs + 3_000;
  return pieceMs >= 8_000 && playableMs < MAX_STARTUP_BUFFER_MS && lead * 1_000 + playableMs < targetMs;
}

/** Core starts a remux at the resume point before the browser asks.
 *  A cached playlist must not cancel a backup still getting its first
 *  segment. Direct playback needs the browser to start reading first. */
export function raceReadiness(
  status: StartupStatus,
  waitingMs: number,
  competing: boolean,
): 'play' | 'wait' | 'skip' {
  if (status.mode !== 'hls' || status.remux?.readyAheadSeconds == null
    || status.remux.readyAheadSeconds > 0) return 'play';
  if (waitingMs < STARVED_SWITCH_MS) return 'wait';
  // If discovery is still pending, let the browser drive the only
  // candidate. Otherwise a timeout frees a slot for another source.
  if (!competing) return 'play';
  return status.torrent?.downloadMbps === 0 || waitingMs >= STARVED_HARD_SWITCH_MS ? 'skip' : 'wait';
}

/** Whether the open stall has outlasted any throughput excuse: long, and
 *  Core has nothing ready past the playhead either. */
export function stuckAtPlayhead(stalls: Stall[], now: number, readyAheadSeconds: number | undefined): boolean {
  const open = stalls.find((stall) => stall.end == null);
  if (!open || now - open.start < STARVED_HARD_SWITCH_MS) return false;
  return readyAheadSeconds == null || readyAheadSeconds < STUCK_READY_AHEAD_SECONDS;
}

/** Overlay time within the trailing window, the open stall included. */
export function stalledWithin(stalls: Stall[], now: number, windowMs = STARVED_WINDOW_MS): number {
  const from = now - windowMs;
  return stalls.reduce((total, stall) => total + Math.max(0, (stall.end ?? now) - Math.max(stall.start, from)), 0);
}

/** Only ever abandon a source during a wait. Idle downloads are normal
 *  when the playback window is full, even just after a long startup. */
export function stalledTooLong(stalls: Stall[], now: number): boolean {
  const open = stalls.find((stall) => stall.end == null);
  if (!open) return false;
  const waiting = now - open.start;
  // Give a new, short wait time to clear even after repeated stalls.
  return waiting >= STARVED_SWITCH_MS
    || (waiting >= 3_000 && stalledWithin(stalls, now) >= STARVED_WINDOW_STALL_MS);
}

/** A bounded reader deliberately downloads nothing when it has a lead.
 *  The swarm rate by itself cannot distinguish that from a dead source. */
export function starvationReason(
  stalls: Stall[],
  now: number,
  downloadMbps: number,
  neededMbps: number,
  remux?: { readyAheadSeconds?: number; pausedAhead?: boolean; starvedSeconds?: number | null },
): 'slow' | 'stuck' | null {
  if (remux?.pausedAhead || (remux?.readyAheadSeconds ?? 0) >= STUCK_READY_AHEAD_SECONDS) return null;
  // The converter can have spent the entire timeout without input
  // while the viewer consumed its last segments. Confirm an actual
  // wait and a dry playhead, without waiting another 20 seconds.
  const open = stalls.find((stall) => stall.end == null);
  if (!open) return null;
  if (now - open.start >= 1_000 && downloadMbps === 0 && remux?.readyAheadSeconds != null
    && (remux.starvedSeconds ?? 0) * 1_000 >= STARVED_SWITCH_MS) return 'slow';
  if (!stalledTooLong(stalls, now)) return null;
  if (stuckAtPlayhead(stalls, now, remux?.readyAheadSeconds)) return 'stuck';
  return downloadMbps < neededMbps ? 'slow' : null;
}

/** Drops stalls that ended before the window. */
export function recentStalls(stalls: Stall[], now: number): Stall[] {
  return stalls.filter((stall) => stall.end == null || stall.end > now - STARVED_WINDOW_MS);
}
