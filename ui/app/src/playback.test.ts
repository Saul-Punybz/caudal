import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest';
import {
  MOQ_LATENCY_STEPS,
  isStrandedBehindLive,
  nextMoqLatencyStep,
  onFirstVideoFrame,
  retryDelayMs,
  watchForFreeze,
} from './playback';

describe('retryDelayMs', () => {
  it('backs off from 0.5 s and caps at 2 s', () => {
    expect([0, 1, 2, 3, 20].map(retryDelayMs)).toEqual([500, 1000, 2000, 2000, 2000]);
  });

  it('treats a negative attempt as the first', () => {
    expect(retryDelayMs(-1)).toBe(500);
  });
});

describe('isStrandedBehindLive', () => {
  // Server playlist: PART-HOLD-BACK 0.6 s, 2 s segments -> catch-up range ends at 0.6 + 0.6 + 2 = 3.2 s.
  it('is false inside hls.js catch-up range', () => {
    expect(isStrandedBehindLive(0.9, 0.6, 2)).toBe(false);
    expect(isStrandedBehindLive(3.2, 0.6, 2)).toBe(false);
  });

  it('is true past it (the 10 s behind live seen on a late join)', () => {
    expect(isStrandedBehindLive(3.3, 0.6, 2)).toBe(true);
    expect(isStrandedBehindLive(10.1, 0.6, 2)).toBe(true);
  });

  it('is false for unknown numbers', () => {
    expect(isStrandedBehindLive(Number.NaN, 0.6, 2)).toBe(false);
    expect(isStrandedBehindLive(Infinity, 0.6, 2)).toBe(false);
  });
});

describe('nextMoqLatencyStep', () => {
  it('stays at real-time with fewer than 3 stalls in the window', () => {
    expect(nextMoqLatencyStep(0, [1000, 2000], 3000)).toBe(0);
    // three stalls, but one is older than 15 s
    expect(nextMoqLatencyStep(0, [0, 16_000, 17_000], 17_500)).toBe(0);
  });

  it('steps up after 3 stalls within 15 s, and stops at the last step', () => {
    expect(nextMoqLatencyStep(0, [1000, 2000, 3000], 3000)).toBe(1);
    expect(MOQ_LATENCY_STEPS[1]).toBe(1000);
    const last = MOQ_LATENCY_STEPS.length - 1;
    expect(nextMoqLatencyStep(last, [1000, 2000, 3000], 3000)).toBe(last);
  });
});

/** Just enough of HTMLVideoElement for the helpers. */
function fakeVideo(withRvfc: boolean) {
  const listeners = new Map<string, () => void>();
  let rvfc: (() => void) | null = null;
  const v = {
    currentTime: 0,
    paused: false,
    addEventListener: (ev: string, fn: () => void) => listeners.set(ev, fn),
    removeEventListener: (ev: string) => listeners.delete(ev),
    requestVideoFrameCallback: withRvfc
      ? (fn: () => void) => {
          rvfc = fn;
          return 1;
        }
      : undefined,
    cancelVideoFrameCallback: () => {
      rvfc = null;
    },
  };
  return {
    video: v as unknown as HTMLVideoElement,
    raw: v,
    fireFrame: () => rvfc?.(),
    fire: (ev: string) => listeners.get(ev)?.(),
  };
}

describe('onFirstVideoFrame', () => {
  it('uses requestVideoFrameCallback and fires once', () => {
    const f = fakeVideo(true);
    const cb = vi.fn();
    onFirstVideoFrame(f.video, cb);
    f.fireFrame();
    f.fireFrame();
    expect(cb).toHaveBeenCalledTimes(1);
  });

  it('falls back to the playing event', () => {
    const f = fakeVideo(false);
    const cb = vi.fn();
    onFirstVideoFrame(f.video, cb);
    f.fire('playing');
    expect(cb).toHaveBeenCalledTimes(1);
  });

  it('never fires after cleanup', () => {
    const f = fakeVideo(true);
    const cb = vi.fn();
    const stop = onFirstVideoFrame(f.video, cb);
    stop();
    f.fireFrame();
    expect(cb).not.toHaveBeenCalled();
  });
});

describe('watchForFreeze', () => {
  beforeEach(() => vi.useFakeTimers());
  afterEach(() => vi.useRealTimers());

  it('fires when the playhead stops moving, then waits a full period again', () => {
    const f = fakeVideo(true);
    const onStall = vi.fn();
    const stop = watchForFreeze(f.video, 3000, onStall, 500);
    vi.advanceTimersByTime(2500);
    expect(onStall).not.toHaveBeenCalled();
    vi.advanceTimersByTime(500);
    expect(onStall).toHaveBeenCalledTimes(1);
    vi.advanceTimersByTime(2500);
    expect(onStall).toHaveBeenCalledTimes(1);
    vi.advanceTimersByTime(500);
    expect(onStall).toHaveBeenCalledTimes(2);
    stop();
  });

  it('does not fire while the playhead moves or the viewer paused', () => {
    const f = fakeVideo(true);
    const onStall = vi.fn();
    const stop = watchForFreeze(f.video, 3000, onStall, 500);
    for (let i = 0; i < 10; i++) {
      f.raw.currentTime += 0.5;
      vi.advanceTimersByTime(500);
    }
    f.raw.paused = true;
    vi.advanceTimersByTime(10_000);
    expect(onStall).not.toHaveBeenCalled();
    stop();
  });
});
