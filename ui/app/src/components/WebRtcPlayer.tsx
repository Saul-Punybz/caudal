import { useEffect, useRef, useState } from 'react';
import { ReconnectingPill, type AuthErrorKind } from './Player';
import { WebRtcError, measureJitterBufferMs, startWhep, videoFramesDecoded, type WhepSession } from '../webrtc';
import { onFirstVideoFrame, retryDelayMs } from '../playback';
import { useT } from '../i18n';

interface Props {
  /** Absolute `<origin>/whep/<name>` URL. */
  url: string;
  token?: string;
  /** Called with the estimated playout buffer, in milliseconds (see
   * `measureJitterBufferMs`), or null while unknown. */
  onLatencyMs: (ms: number | null) => void;
  onAuthError: (kind: AuthErrorKind | null) => void;
  /** Called once, when the first frame is on screen. */
  onFirstFrame?: () => void;
}

/** No new frame for this long means the session is dead or the source
 * stopped: the server ends a WHEP session when its publisher drops
 * (crates/caudal-webrtc egress `Out::End`), and the browser only notices
 * the silent peer after ICE consent times out. Renegotiate instead. */
const FROZEN_MS = 3000;

/** Plays a stream over WHEP: negotiate, attach the resulting `MediaStream`
 * to a <video>, then poll `getStats()` for the jitter-buffer estimate.
 * Muted autoplay for the same reason as the HLS player. When the picture
 * freezes or the peer connection fails, it negotiates a new session with a
 * backoff, keeping the last picture on screen meanwhile. */
export function WebRtcPlayer({ url, token, onLatencyMs, onAuthError, onFirstFrame }: Props) {
  const videoRef = useRef<HTMLVideoElement>(null);
  const [playbackError, setPlaybackError] = useState<string | null>(null);
  const [reconnecting, setReconnecting] = useState(false);
  const cb = useRef({ onLatencyMs, onAuthError, onFirstFrame });
  cb.current = { onLatencyMs, onAuthError, onFirstFrame };

  useEffect(() => {
    const video = videoRef.current;
    if (!video) return;
    let cancelled = false;
    let session: WhepSession | null = null;
    let connecting = false;
    let attempt = 0;
    let retryTimer: ReturnType<typeof setTimeout> | undefined;
    setPlaybackError(null);
    setReconnecting(false);
    cb.current.onAuthError(null);

    const stopFirstFrame = onFirstVideoFrame(video, () => {
      if (!cancelled) cb.current.onFirstFrame?.();
    });

    function scheduleReconnect() {
      if (cancelled || connecting || retryTimer) return;
      setReconnecting(true);
      retryTimer = setTimeout(() => {
        retryTimer = undefined;
        void connect();
      }, retryDelayMs(attempt++));
    }

    async function connect() {
      if (cancelled) return;
      connecting = true;
      const old = session;
      session = null;
      if (old) void old.stop().catch(() => {});
      try {
        const s = await startWhep({ url, token });
        if (cancelled) {
          void s.stop().catch(() => {});
          return;
        }
        session = s;
        s.pc.addEventListener('connectionstatechange', () => {
          if (session !== s) return;
          const st = s.pc.connectionState;
          if (st === 'failed' || st === 'closed') scheduleReconnect();
        });
        // Swapping srcObject keeps the old frame until the new one decodes.
        if (video) {
          video.srcObject = s.stream;
          video.play().catch(() => {});
        }
      } catch (err) {
        if (cancelled) return;
        if (err instanceof WebRtcError && err.status === 401) {
          cb.current.onAuthError('missing');
          return;
        }
        if (err instanceof WebRtcError && err.status === 403) {
          cb.current.onAuthError('refused');
          return;
        }
        // 404 while a publisher reconnects, a network blip: keep trying,
        // and only cover the picture once it keeps failing.
        const offline = err instanceof WebRtcError && err.status === 404;
        if (!offline && attempt >= 3) setPlaybackError((err as Error).message);
        connecting = false;
        scheduleReconnect();
        return;
      } finally {
        connecting = false;
      }
    }
    void connect();

    // Freeze watchdog on decoded frames, per session: no new frame for
    // FROZEN_MS (counting from when the session started) renegotiates.
    let watched: WhepSession | null = null;
    let lastFrames = -1;
    let lastProgress = 0;
    const statsTimer = setInterval(() => {
      const s = session;
      if (!s) return;
      void measureJitterBufferMs(s.pc).then((ms) => {
        if (!cancelled && session === s) cb.current.onLatencyMs(ms);
      });
      void videoFramesDecoded(s.pc).then((frames) => {
        if (cancelled || session !== s) return;
        const now = Date.now();
        if (watched !== s) {
          watched = s;
          lastFrames = -1;
          lastProgress = now;
        }
        if (frames !== null && frames !== lastFrames) {
          // Video is moving again: the backoff and any notice reset here,
          // not on `playing`, which a MediaStream fires without video too.
          if (lastFrames >= 0) {
            attempt = 0;
            setReconnecting(false);
            setPlaybackError(null);
          }
          lastFrames = frames;
          lastProgress = now;
          return;
        }
        if (now - lastProgress >= FROZEN_MS && !video.paused) {
          lastProgress = now;
          scheduleReconnect();
        }
      });
    }, 500);

    return () => {
      cancelled = true;
      if (retryTimer) clearTimeout(retryTimer);
      clearInterval(statsTimer);
      stopFirstFrame();
      if (session) void session.stop().catch(() => {});
      session = null;
      cb.current.onLatencyMs(null);
    };
  }, [url, token]);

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
        aria-label={t('Live preview over WebRTC')}
      />
      {playbackError ? (
        <div
          role="alert"
          className="absolute inset-0 flex items-center justify-center bg-black/70 p-4 text-center text-sm text-white"
        >
          {t('WebRTC error: {error}. Retrying…', { error: playbackError })}
        </div>
      ) : (
        reconnecting && <ReconnectingPill />
      )}
    </div>
  );
}
