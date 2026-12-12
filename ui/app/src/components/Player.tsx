import type Hls from 'hls.js';
import { useEffect, useRef, useState } from 'react';
import { isStrandedBehindLive, onFirstVideoFrame, retryDelayMs, watchForFreeze } from '../playback';
import { useT } from '../i18n';

export type AuthErrorKind = 'missing' | 'refused';

interface Props {
  streamName: string;
  /** From the page's `?token=`, if any. Appended to the manifest URL. */
  token?: string;
  /** Called whenever the measured "seconds behind live" changes. */
  onLatency: (seconds: number | null) => void;
  /** Called with 'missing' on 401, 'refused' on 403, or null once playback
   * is proceeding normally. */
  onAuthError: (kind: AuthErrorKind | null) => void;
  /** Called once, when the first frame is on screen (the page keeps the
   * previous player visible until then). */
  onFirstFrame?: () => void;
}

/** How long the playhead may sit outside hls.js' catch-up range before it
 * is moved to the live sync position (same guard as the server's /play page). */
const STRANDED_MS = 2000;
/** A picture frozen this long while the playlist has moved on is nudged to
 * the live sync position; hls.js' own stall handling covers shorter holes. */
const FROZEN_MS = 4000;

/** hls.js in low-latency mode, with a native-HLS fallback for Safari.
 * Muted autoplay so browsers don't block it. hls.js (~150KB gzipped) is
 * dynamically imported so the Overview page never has to load it.
 *
 * A live source can stall or drop for a few seconds; this player does not
 * stay stopped when it does: fatal errors rebuild the hls.js instance with
 * a backoff, and a playhead left behind the live edge is moved forward. */
export function Player({ streamName, token, onLatency, onAuthError, onFirstFrame }: Props) {
  const videoRef = useRef<HTMLVideoElement>(null);
  const [playbackError, setPlaybackError] = useState<string | null>(null);
  const [reconnecting, setReconnecting] = useState(false);
  // Latest callbacks without restarting playback when their identity changes.
  const cb = useRef({ onLatency, onAuthError, onFirstFrame });
  cb.current = { onLatency, onAuthError, onFirstFrame };

  useEffect(() => {
    const video = videoRef.current;
    if (!video) return;
    setPlaybackError(null);
    setReconnecting(false);
    cb.current.onAuthError(null);
    const base = `/hls/${encodeURIComponent(streamName)}/master.m3u8`;
    const src = token ? `${base}?token=${encodeURIComponent(token)}` : base;

    let hls: Hls | null = null;
    let cancelled = false;
    let attempt = 0;
    let retryTimer: ReturnType<typeof setTimeout> | undefined;
    const cleanups: (() => void)[] = [];

    const stopFirstFrame = onFirstVideoFrame(video, () => {
      if (!cancelled) cb.current.onFirstFrame?.();
    });
    cleanups.push(stopFirstFrame);

    // Chromium and Safari honour `autoplay` at HAVE_FUTURE_DATA, Firefox
    // only at HAVE_ENOUGH_DATA, seconds later on a live stream; ask for the
    // same everywhere (tests/browser/NOTES.md, "Firefox joined late").
    const tryPlay = () => {
      if (video.paused) video.play().catch(() => {});
    };
    video.addEventListener('loadeddata', tryPlay);
    video.addEventListener('canplay', tryPlay);
    cleanups.push(() => {
      video.removeEventListener('loadeddata', tryPlay);
      video.removeEventListener('canplay', tryPlay);
    });
    const onPlaying = () => {
      attempt = 0;
      setReconnecting(false);
      setPlaybackError(null);
    };
    video.addEventListener('playing', onPlaying);
    cleanups.push(() => video.removeEventListener('playing', onPlaying));

    async function setup() {
      // Preflight the manifest so a missing/wrong token shows a token
      // field instead of a broken player. If the fetch itself fails (CORS
      // in dev, offline), fall through — hls.js's own error handling below
      // still surfaces that. Runs alongside the hls.js import, not before it.
      const probe = fetch(src, { headers: { accept: 'application/vnd.apple.mpegurl' } }).catch(() => null);
      const [res, mod] = await Promise.all([probe, import('hls.js')]);
      if (cancelled) return;
      if (res?.status === 401) {
        cb.current.onAuthError('missing');
        return;
      }
      if (res?.status === 403) {
        cb.current.onAuthError('refused');
        return;
      }
      const HlsCtor = mod.default;
      if (!video) return;

      if (HlsCtor.isSupported()) {
        const start = () => {
          if (cancelled) return;
          // Catch up to the live target at up to 1.5x instead of staying
          // wherever playback started. No liveSyncDuration: it would replace
          // the low-latency target (PART-HOLD-BACK) with N x segment length.
          // liveDurationInfinity keeps the MediaSource duration at Infinity
          // instead of following the playlist: otherwise WebKit fires `ended`
          // during a publisher reconnect gap and playback stops (same options
          // as the server's /play page, PR #35). backBufferLength bounds the
          // memory a long-open dashboard tab holds.
          const h = new HlsCtor({
            lowLatencyMode: true,
            maxLiveSyncPlaybackRate: 1.5,
            liveDurationInfinity: true,
            backBufferLength: 30,
          });
          hls = h;
          h.on(HlsCtor.Events.ERROR, (_evt, data) => {
            if (!data.fatal || cancelled || hls !== h) return;
            if (data.type === HlsCtor.ErrorTypes.MEDIA_ERROR && attempt < 2) {
              attempt++;
              h.recoverMediaError();
              return;
            }
            // A source that stalled or dropped (playlist 404, a part that
            // never came): rebuild with a backoff instead of staying stopped.
            // The last picture stays on screen meanwhile.
            h.destroy();
            hls = null;
            setReconnecting(true);
            if (attempt >= 3) setPlaybackError(`${data.type}: ${data.details}`);
            if (retryTimer) clearTimeout(retryTimer);
            retryTimer = setTimeout(() => {
              retryTimer = undefined;
              start();
            }, retryDelayMs(attempt++));
          });
          h.loadSource(src);
          h.attachMedia(video);
        };
        start();

        // A publisher gone past the server's reconnect grace ends the
        // playlist (EXT-X-ENDLIST): hls.js plays out what it has, the element
        // fires `ended`, and nothing reloads again, so the preview stays dark
        // when the stream comes back. Live previews never really end: rebuild.
        const onEnded = () => {
          if (cancelled || retryTimer) return;
          hls?.destroy();
          hls = null;
          setReconnecting(true);
          retryTimer = setTimeout(() => {
            retryTimer = undefined;
            start();
          }, retryDelayMs(attempt++));
        };
        video.addEventListener('ended', onEnded);
        cleanups.push(() => video.removeEventListener('ended', onEnded));

        let strandedSince = 0;
        const tick = setInterval(() => {
          const h = hls;
          const latency = h?.latency;
          cb.current.onLatency(typeof latency === 'number' && Number.isFinite(latency) ? latency : null);
          // A late join (slow first load, a tab not allowed to autoplay, a
          // long source stall) leaves the playhead outside hls.js' catch-up
          // range for good; move it to the live sync position.
          const details = h?.latestLevelDetails;
          const target = h?.targetLatency;
          if (
            !h ||
            !details?.live ||
            typeof target !== 'number' ||
            typeof latency !== 'number' ||
            video.paused ||
            video.seeking ||
            !isStrandedBehindLive(latency, target, details.targetduration)
          ) {
            strandedSince = 0;
            return;
          }
          if (!strandedSince) strandedSince = Date.now();
          if (Date.now() - strandedSince < STRANDED_MS) return;
          strandedSince = 0;
          const pos = h.liveSyncPosition;
          if (pos !== null && Number.isFinite(pos) && pos > video.currentTime) video.currentTime = pos;
        }, 250);
        cleanups.push(() => clearInterval(tick));
        // hls.js nudges over small holes itself; a picture frozen for
        // seconds while the playlist has moved past it (a source that
        // stalled and came back) is moved to the live sync position.
        cleanups.push(
          watchForFreeze(video, FROZEN_MS, () => {
            const pos = hls?.liveSyncPosition;
            if (pos !== null && pos !== undefined && Number.isFinite(pos) && pos > video.currentTime + 0.5) {
              video.currentTime = pos;
            }
          }),
        );
      } else if (video.canPlayType('application/vnd.apple.mpegurl')) {
        // Safari plays HLS natively; retry the source after an error.
        const onError = () => {
          setReconnecting(true);
          retryTimer = setTimeout(() => {
            video.src = src;
            tryPlay();
          }, retryDelayMs(attempt++));
        };
        video.addEventListener('error', onError);
        cleanups.push(() => video.removeEventListener('error', onError));
        video.src = src;
        const latencyTimer = setInterval(() => {
          const seekable = video.seekable;
          if (seekable.length > 0) {
            cb.current.onLatency(seekable.end(seekable.length - 1) - video.currentTime);
          } else {
            cb.current.onLatency(null);
          }
        }, 1000);
        cleanups.push(() => clearInterval(latencyTimer));
      } else {
        setPlaybackError('This browser has no HLS support (native or hls.js).');
      }
    }
    void setup();

    return () => {
      cancelled = true;
      if (retryTimer) clearTimeout(retryTimer);
      for (const c of cleanups) c();
      hls?.destroy();
      hls = null;
      cb.current.onLatency(null);
    };
  }, [streamName, token]);

  const t = useT();
  return (
    <div className="relative aspect-video w-full overflow-hidden rounded-lg bg-[#0b0d1b]">
      <video
        ref={videoRef}
        muted
        autoPlay
        playsInline
        controls
        className="h-full w-full"
        aria-label={t('Live preview of {name}', { name: streamName })}
      />
      {playbackError ? (
        <div
          role="alert"
          className="absolute inset-0 flex items-center justify-center bg-black/70 p-4 text-center text-sm text-white"
        >
          {t('Playback error: {error}. Retrying…', { error: t(playbackError) })}
        </div>
      ) : (
        reconnecting && <ReconnectingPill />
      )}
    </div>
  );
}

/** Small, non-blocking notice over a player that is re-establishing its
 * session; the last picture stays visible underneath. */
export function ReconnectingPill({ label }: { label?: string }) {
  const t = useT();
  return (
    <div
      aria-live="polite"
      className="pointer-events-none absolute left-3 top-3 rounded-full bg-black/60 px-3 py-1 text-xs text-white"
    >
      {label ?? t('Reconnecting…')}
    </div>
  );
}
