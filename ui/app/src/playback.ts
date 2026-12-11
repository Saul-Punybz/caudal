// Small, browser-agnostic helpers shared by the three players (LL-HLS,
// WebRTC, MoQ). Pure where possible so they have unit tests.

/** Delay before reconnect attempt `attempt` (0-based): 0.5 s, 1 s, then
 * every 2 s. A dashboard preview should be back within ~2 s of its source
 * (a longer cap made WebRTC take 11 s after a 5 s publisher outage); one
 * request every 2 s per open tab is nothing for the server. */
export function retryDelayMs(attempt: number): number {
  return Math.min(500 * 2 ** Math.max(0, attempt), 2000);
}

/** True when an hls.js player sits so far behind its live target that
 * hls.js' own catch-up (`maxLiveSyncPlaybackRate`) no longer engages: it only
 * speeds up while `latency - target <= target + targetDuration` and treats
 * anything further back as DVR playback, leaving it there for good (see
 * tests/browser/NOTES.md, "Firefox joined late"). */
export function isStrandedBehindLive(latency: number, target: number, targetDuration: number): boolean {
  if (!Number.isFinite(latency) || !Number.isFinite(target) || !Number.isFinite(targetDuration)) return false;
  return latency - target > target + targetDuration;
}

/** Jitter-buffer steps for the MoQ player: real-time first, then fixed
 * buffers in milliseconds. */
export const MOQ_LATENCY_STEPS = ['real-time', 1000, 2000, 3000] as const;
export type MoqLatencyStep = (typeof MOQ_LATENCY_STEPS)[number];

/** Adaptive MoQ jitter buffer. `<moq-watch latency="real-time">` holds ~20 ms,
 * which is right for a steady source but stalls on every burst from a bursty
 * one: an HLS-pulled source arrives one whole segment at a time, and measured
 * on such a stream real-time played 2.6 fps while a fixed 1.5 s / 2.5 s
 * buffer played 17 / 19 fps. So: `stallsToStep` picture stalls within
 * `windowMs` move one step up. Never back down within a session; a new
 * session (mode switch, reload) starts at real-time again.
 * `stallTimes` are the times of recent stalls (ms); the caller trims nothing. */
export function nextMoqLatencyStep(
  current: number,
  stallTimes: readonly number[],
  now: number,
  windowMs = 15_000,
  stallsToStep = 3,
): number {
  if (current >= MOQ_LATENCY_STEPS.length - 1) return current;
  const recent = stallTimes.filter((t) => now - t <= windowMs).length;
  return recent >= stallsToStep ? current + 1 : current;
}

/** Calls `cb` once, when `video` presents its first frame (or, where
 * `requestVideoFrameCallback` is missing, on `playing`). Returns a cleanup. */
export function onFirstVideoFrame(video: HTMLVideoElement, cb: () => void): () => void {
  let done = false;
  const fire = () => {
    if (done) return;
    done = true;
    cb();
  };
  if (typeof video.requestVideoFrameCallback === 'function') {
    const handle = video.requestVideoFrameCallback(fire);
    return () => {
      done = true;
      video.cancelVideoFrameCallback?.(handle);
    };
  }
  video.addEventListener('playing', fire, { once: true });
  return () => {
    done = true;
    video.removeEventListener('playing', fire);
  };
}

/** Watches a live <video> for a frozen picture: `onStall` fires once the
 * playhead has not moved for `stallMs` while the element is meant to be
 * playing (not paused by the viewer). Polls once per `tickMs`; returns a
 * cleanup. `currentTime` is what moves for both MSE (hls.js) and a WebRTC
 * `MediaStream`. */
export function watchForFreeze(
  video: HTMLVideoElement,
  stallMs: number,
  onStall: () => void,
  tickMs = 500,
): () => void {
  let lastTime = video.currentTime;
  let lastMove = Date.now();
  const timer = setInterval(() => {
    const t = video.currentTime;
    if (t !== lastTime || video.paused) {
      lastTime = t;
      lastMove = Date.now();
      return;
    }
    if (Date.now() - lastMove >= stallMs) {
      lastMove = Date.now();
      onStall();
    }
  }, tickMs);
  return () => clearInterval(timer);
}
