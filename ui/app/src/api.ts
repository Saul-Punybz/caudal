// Typed client for the Caudal HTTP API.
//
// The JSON shape below is fixed by STATUS.md / the batch brief. Do not
// invent fields the server does not send, and do not guess at fields it
// might send later (e.g. uptime, egress, an events feed) — the UI must
// only show what this API actually provides.

export type TrackKind = 'video' | 'audio' | string;

export interface Track {
  id: number;
  kind: TrackKind;
  codec: string;
  timescale: number;
  width: number | null;
  height: number | null;
  fps: number | null;
  sample_rate: number | null;
  channels: number | null;
  lang: string | null;
}

export interface StreamStats {
  frames_in: number;
  bytes_in: number;
  frames_buffered: number;
  bytes_buffered: number;
  buffered_ms: number;
  viewers: number;
}

export interface Stream {
  name: string;
  tracks: Track[];
  stats: StreamStats;
  /** Only on a stream an `[[omt.pull]]` publishes or an `[[omt.output]]`
   * sends (docs/OMT.md). */
  omt?: OmtStream;
}

export class ApiError extends Error {
  constructor(
    message: string,
    public status?: number,
    /** Seconds, from `Retry-After` on a 429. */
    public retryAfter?: number,
  ) {
    super(message);
    this.name = 'ApiError';
  }
}

// ---- Admin login (crates/caudal-admin) ----

/** The CSRF token of the current admin session. Sent as `x-csrf-token` on
 * every state-changing request; `null` when login is off or signed out. */
let csrfToken: string | null = null;
let onLoginRequired: (() => void) | null = null;

export function setCsrfToken(token: string | null): void {
  csrfToken = token;
}

/** Called when the server's admin gate answers 401 (session missing or
 * expired). The gate marks those 401s with `x-caudal-login`, so a stream
 * token refused by a route's own check (channel skip) is not mistaken for
 * a lost login. */
export function setLoginRequiredHandler(handler: (() => void) | null): void {
  onLoginRequired = handler;
}

function isSafeMethod(method: string | undefined): boolean {
  const m = (method ?? 'GET').toUpperCase();
  return m === 'GET' || m === 'HEAD' || m === 'OPTIONS';
}

async function request(path: string, init?: RequestInit): Promise<Response> {
  let finalInit = init;
  if (csrfToken && !isSafeMethod(init?.method)) {
    finalInit = { ...init, headers: { ...(init?.headers as Record<string, string>), 'x-csrf-token': csrfToken } };
  }
  let res: Response;
  try {
    res = await fetch(path, finalInit);
  } catch (err) {
    throw new ApiError(`network error reaching ${path}: ${(err as Error).message}`);
  }
  if (res.status === 401 && res.headers?.get?.('x-caudal-login') && onLoginRequired) {
    onLoginRequired();
  }
  return res;
}

export interface AuthSession {
  /** Whether this server requires an admin login at all. */
  required: boolean;
  authenticated: boolean;
  user: string | null;
  csrf_token: string | null;
  /** Local name + password login is configured. */
  password: boolean;
  /** "Sign in with SSO" (OIDC) is configured. */
  oidc: boolean;
}

/** GET /api/v1/auth/session — always public. */
export async function getSession(): Promise<AuthSession> {
  const res = await request('/api/v1/auth/session', { headers: { accept: 'application/json' } });
  if (!res.ok) throw new ApiError(`/api/v1/auth/session returned ${res.status}`, res.status);
  const contentType = res.headers.get('content-type') ?? '';
  // An older server without the auth routes serves the SPA here.
  if (!contentType.includes('application/json')) {
    return { required: false, authenticated: false, user: null, csrf_token: null, password: false, oidc: false };
  }
  const session = (await res.json()) as AuthSession;
  setCsrfToken(session.csrf_token);
  return session;
}

/** POST /api/v1/auth/login. Throws ApiError with status 401 (wrong name
 * or password) or 429 (rate limited; `retryAfter` in seconds). */
export async function login(name: string, password: string): Promise<{ user: string }> {
  const path = '/api/v1/auth/login';
  let res: Response;
  try {
    res = await fetch(path, {
      method: 'POST',
      headers: { 'content-type': 'application/json', accept: 'application/json' },
      body: JSON.stringify({ name, password }),
    });
  } catch (err) {
    throw new ApiError(`network error reaching ${path}: ${(err as Error).message}`);
  }
  if (!res.ok) {
    const retryAfter = Number(res.headers.get('retry-after')) || undefined;
    throw new ApiError(`${path} returned ${res.status}`, res.status, retryAfter);
  }
  const body = (await res.json()) as { user: string; csrf_token: string };
  setCsrfToken(body.csrf_token);
  return { user: body.user };
}

/** POST /api/v1/auth/logout */
export async function logout(): Promise<void> {
  await request('/api/v1/auth/logout', { method: 'POST' });
  setCsrfToken(null);
}

/** Where "Sign in with SSO" sends the browser (a full page navigation). */
export const SSO_START_URL = '/api/v1/auth/oidc/start';

async function getJson<T>(path: string): Promise<T> {
  const res = await request(path, { headers: { accept: 'application/json' } });
  if (!res.ok) {
    throw new ApiError(`${path} returned ${res.status}`, res.status);
  }
  return (await res.json()) as T;
}

/**
 * Like `getJson`, but for a route whose whole feature is optional
 * (channels, restreams, recordings). `crates/caudal/src/main.rs` only
 * merges that feature's router when it's configured/enabled; when it
 * isn't, the request falls through to `caudal-ui`'s SPA catch-all, which
 * serves `index.html` — 200, `text/html`, not JSON. A real 404 means the
 * same thing for routes that are always mounted. Both collapse to
 * `emptyValue` so the screen shows an empty state instead of a JSON parse
 * error or a scary error banner.
 */
async function getJsonFeature<T>(path: string, emptyValue: T): Promise<T> {
  const res = await request(path, { headers: { accept: 'application/json' } });
  if (res.status === 404) return emptyValue;
  if (!res.ok) {
    throw new ApiError(`${path} returned ${res.status}`, res.status);
  }
  const contentType = res.headers.get('content-type') ?? '';
  if (!contentType.includes('application/json')) return emptyValue;
  return (await res.json()) as T;
}

/** GET /api/v1/streams */
export function listStreams(): Promise<Stream[]> {
  return getJson<Stream[]>('/api/v1/streams');
}

/** GET /api/v1/streams/:name */
export function getStream(name: string): Promise<Stream> {
  return getJson<Stream>(`/api/v1/streams/${encodeURIComponent(name)}`);
}

export interface MoqFingerprint {
  /** The relay's own base URL, e.g. `https://host:port`. */
  url: string;
  /** Lowercase hex SHA-256 of the relay's certificate, or null when the
   * server has a real (CA-signed) certificate the browser already trusts. */
  fingerprint: string | null;
}

/** GET /moq/fingerprint */
export function getMoqFingerprint(): Promise<MoqFingerprint> {
  return getJson<MoqFingerprint>('/moq/fingerprint');
}

// ---- 24/7 channels (crates/caudal-channel/src/http.rs) ----

export type ChannelState = 'playing' | 'idle' | 'error';

export interface NowPlaying {
  path: string;
  position_secs: number;
  /** `null` when the container doesn't say (estimated for TS). */
  duration_secs: number | null;
}

export interface ChannelStatus {
  name: string;
  state: ChannelState;
  /** Position of the current (or last) item in this pass's playlist. */
  index: number;
  /** Number of items in this pass's playlist, directories expanded. */
  items: number;
  now_playing: NowPlaying | null;
  /** The most recent error, cleared after a pass with no errors. */
  error: string | null;
}

/** GET /api/v1/channels. Empty array when no 24/7 channels are configured. */
export function listChannels(): Promise<ChannelStatus[]> {
  return getJsonFeature<ChannelStatus[]>('/api/v1/channels', []);
}

/** POST /api/v1/channels/:name/skip — jumps the channel to its next item
 * at once. Needs Publish access on the channel's stream name. */
export async function skipChannel(name: string, token?: string): Promise<void> {
  const path = `/api/v1/channels/${encodeURIComponent(name)}/skip`;
  const headers: Record<string, string> = {};
  if (token) headers.authorization = `Bearer ${token}`;
  const res = await request(path, { method: 'POST', headers });
  if (!res.ok) {
    throw new ApiError(`${path} returned ${res.status}`, res.status);
  }
}

// ---- Restreams (crates/caudal-restream/src/http.rs) ----

export type RestreamState = 'waiting' | 'connecting' | 'live' | 'retrying';

export interface RestreamStatus {
  stream: string;
  /** `scheme://host/app/****`, already redacted by the server. */
  target: string;
  state: RestreamState;
  bytes_sent: number;
  since_secs: number;
  last_error: string | null;
}

/** GET /api/v1/restreams. Empty array when no restream targets are configured. */
export function listRestreams(): Promise<RestreamStatus[]> {
  return getJsonFeature<RestreamStatus[]>('/api/v1/restreams', []);
}

// ---- Recordings (crates/caudal-record/src/http.rs, src/meta.rs) ----

export interface RecordingTrack {
  kind: string;
  codec: string;
  width: number | null;
  height: number | null;
  sample_rate: number | null;
}

export interface Recording {
  stream: string;
  id: string;
  started_at: string;
  /** `null` while the recording is still in progress. */
  ended_at: string | null;
  duration_ms: number;
  bytes: number;
  segments: number;
  tracks: RecordingTrack[];
  /** Why the recording stopped early (disk full, crash) — absent otherwise. */
  error?: string;
}

/** GET /api/v1/recordings. Empty array when recording isn't enabled, or
 * nothing has been recorded yet (or the caller has no Play token for any
 * of it). */
export function listRecordings(): Promise<Recording[]> {
  return getJsonFeature<Recording[]>('/api/v1/recordings', []);
}

/** GET /api/v1/recordings/:stream/:id */
export function getRecording(stream: string, id: string): Promise<Recording> {
  return getJson<Recording>(`/api/v1/recordings/${encodeURIComponent(stream)}/${encodeURIComponent(id)}`);
}

/** `/vod/{stream}/{id}/index.m3u8` — the recording's HLS VOD playlist. */
export function vodPlaylistUrl(stream: string, id: string): string {
  const origin = typeof window !== 'undefined' ? window.location.origin : '';
  return `${origin}/vod/${encodeURIComponent(stream)}/${encodeURIComponent(id)}/index.m3u8`;
}

export interface ClipRequest {
  stream: string;
  id: string;
  fromMs: number;
  toMs: number;
}

/** POST /api/v1/clips — cuts `[fromMs, toMs)` out of a recording into a
 * standalone MP4 and streams it back. Used both for real clips and, with
 * `fromMs: 0, toMs: duration_ms`, to download a whole recording. */
export async function requestClip(req: ClipRequest): Promise<Blob> {
  const path = '/api/v1/clips';
  const res = await request(path, {
    method: 'POST',
    headers: { 'content-type': 'application/json' },
    body: JSON.stringify({ stream: req.stream, id: req.id, from_ms: req.fromMs, to_ms: req.toMs }),
  });
  if (!res.ok) {
    throw new ApiError(`${path} returned ${res.status}`, res.status);
  }
  return res.blob();
}

// ---- Thumbnails (crates/caudal/src/thumbnail.rs) ----

/** `GET /api/v1/streams/{name}/thumbnail.jpg?width=` — a JPEG of the
 * stream's newest video keyframe. `bust` is appended so a refresh is a
 * new URL; the server caches one picture per stream and width for 3 s, so
 * polling every few seconds costs at most one ffmpeg run per interval.
 * 409 (no video track) and 503 (no keyframe yet, ffmpeg missing or busy)
 * are normal answers, not faults. */
export function thumbnailUrl(stream: string, width: number, bust?: number): string {
  const base = `/api/v1/streams/${encodeURIComponent(stream)}/thumbnail.jpg?width=${width}`;
  return bust === undefined ? base : `${base}&t=${bust}`;
}

// ---- Viewer sessions (docs/SESSIONS.md) ----

export interface ViewerSession {
  id: number;
  stream: string;
  /** `srt`, `rtsp`, `whep`, `hls`, `moq`, … */
  protocol: string;
  /** `null` for MoQ, whose library does not expose the address. */
  ip: string | null;
  /** Unix seconds. */
  started: number;
  duration_secs: number;
  bytes_out: number;
  /** `null` means not measured, never zero. */
  rtt_ms: number | null;
  /** Share of packets lost or retransmitted, 0..1; `null` when not measured. */
  loss: number | null;
  tags: string[];
}

/** GET /api/v1/sessions?stream= — oldest first. */
export function listSessions(stream?: string): Promise<ViewerSession[]> {
  const path = stream ? `/api/v1/sessions?stream=${encodeURIComponent(stream)}` : '/api/v1/sessions';
  return getJsonFeature<ViewerSession[]>(path, []);
}

/** DELETE /api/v1/sessions/{id} — ends one viewer. Without `blockSecs` a
 * player that reconnects by itself is back within seconds. */
export async function kickSession(id: number, blockSecs?: number): Promise<void> {
  const base = `/api/v1/sessions/${id}`;
  const path = blockSecs ? `${base}?block_secs=${blockSecs}` : base;
  const res = await request(path, { method: 'DELETE' });
  if (!res.ok) {
    throw new ApiError(`${base} returned ${res.status}`, res.status);
  }
}

// ---- Configured pulls and pushes (docs/STREAM-API.md, docs/AUTO-PUSH.md) ----

export interface ConfigEntry {
  stream: string;
  /** Secrets already masked by the server (`****`). */
  url: string;
  /** The config section it lives in, e.g. `[[rtsp.pull]]`, `[[restream]]`,
   * or `[[push.auto]]` for an automatic-push rule pattern. */
  section: string;
}

/** GET /api/v1/pulls. Empty when the server runs without a config file. */
export function listPulls(): Promise<ConfigEntry[]> {
  return getJsonFeature<ConfigEntry[]>('/api/v1/pulls', []);
}

/** GET /api/v1/pushes — static pushes plus one row per `[[push.auto]]` pattern. */
export function listPushes(): Promise<ConfigEntry[]> {
  return getJsonFeature<ConfigEntry[]>('/api/v1/pushes', []);
}

export interface AutoPushRule {
  streams: string[];
  url: string;
  kind: 'rtmp' | 'srt' | 'udp' | string;
  active: { stream: string; url: string }[];
  skipped: { stream: string; reason: string }[];
}

/** GET /api/v1/auto-pushes — each `[[push.auto]]` rule with what it runs now. */
export function listAutoPushes(): Promise<AutoPushRule[]> {
  return getJsonFeature<AutoPushRule[]>('/api/v1/auto-pushes', []);
}

/** A write to the config API (`crates/caudal/src/reload.rs`): the file is
 * edited, validated and reloaded. Refusals carry `{ error }`, which becomes
 * the ApiError's message so the screen can say why. */
async function sendConfig(path: string, method: 'POST' | 'DELETE', body?: unknown): Promise<void> {
  const init: RequestInit = { method };
  if (body !== undefined) {
    init.headers = { 'content-type': 'application/json' };
    init.body = JSON.stringify(body);
  }
  const res = await request(path, init);
  if (!res.ok) throw await errorFrom(path, res);
}

/** An ApiError whose message is the server's `{ error }` when there is one. */
async function errorFrom(path: string, res: Response): Promise<ApiError> {
  let message = `${path} returned ${res.status}`;
  try {
    const err = (await res.json()) as { error?: unknown };
    if (typeof err?.error === 'string') message = err.error;
  } catch {
    // Not JSON (a 422 from a malformed body is plain text): keep the status.
  }
  return new ApiError(message, res.status);
}

/** POST /api/v1/pulls — by URL (any pull scheme, `omt://host:port`
 * included) or, for OMT, by the source's full name `MACHINE (Name)`. */
export function addPull(pull: { stream: string; url: string } | { stream: string; source: string }): Promise<void> {
  return sendConfig('/api/v1/pulls', 'POST', pull);
}

/** DELETE /api/v1/pulls/{stream}[?url=] — `url` also matches an OMT pull's
 * source name. */
export function removePull(stream: string, url?: string): Promise<void> {
  const base = `/api/v1/pulls/${encodeURIComponent(stream)}`;
  return sendConfig(url ? `${base}?url=${encodeURIComponent(url)}` : base, 'DELETE');
}

// ---- Open Media Transport (docs/OMT.md) ----

export interface OmtSource {
  /** `MACHINE (Name)`: what a pull's `source` takes. */
  name: string;
  host: string;
  port: number;
  addresses: string[];
  /** `omt://address:port`: what a pull's `url` takes. */
  url: string;
}

export interface OmtTally {
  preview: boolean;
  program: boolean;
}

export interface OmtPullStatus {
  source: string;
  connected: boolean;
  video_in: number;
  audio_in: number;
  bytes_in: number;
  reconnects: number;
  publishes: number;
  /** Frames dropped, by reason. */
  dropped: Record<string, number>;
  /** What Caudal tells the source. */
  tally: OmtTally;
}

export interface OmtOutputStatus {
  name: string;
  /** `MACHINE (name)`, once announced. */
  full_name: string | null;
  /** `omt://MACHINE:port`, once listening. */
  url: string | null;
  receivers: number;
  frames_sent: number;
  dropped: Record<string, number>;
  /** What receivers tell Caudal. */
  tally: OmtTally;
}

export interface OmtStream {
  pull: OmtPullStatus | null;
  outputs: OmtOutputStatus[];
}

export type OmtQuality = 'default' | 'low' | 'medium' | 'high';

export interface OmtOutput {
  stream: string;
  name: string;
  quality: OmtQuality;
  encoder_threads: number;
  /** `null` until the output runs. */
  status: OmtOutputStatus | null;
}

/** GET /api/v1/omt/sources — the first call starts discovery and takes
 * about 1.5 s. A 503 (discovery cannot start) is an ApiError with the
 * server's reason. */
export async function listOmtSources(): Promise<OmtSource[]> {
  const path = '/api/v1/omt/sources';
  const res = await request(path, { headers: { accept: 'application/json' } });
  if (!res.ok) throw await errorFrom(path, res);
  return (await res.json()) as OmtSource[];
}

/** GET /api/v1/omt/outputs. Empty when the server runs without the route. */
export function listOmtOutputs(): Promise<OmtOutput[]> {
  return getJsonFeature<OmtOutput[]>('/api/v1/omt/outputs', []);
}

/** POST /api/v1/omt/outputs — sends `stream` out as the OMT source `name`,
 * which receivers list as `MACHINE (name)`. */
export function addOmtOutput(output: {
  stream: string;
  name: string;
  quality?: OmtQuality;
  encoder_threads?: number;
}): Promise<void> {
  return sendConfig('/api/v1/omt/outputs', 'POST', output);
}

/** DELETE /api/v1/omt/outputs/{stream}[?name=] — every output of the
 * stream, or only the one called `name`. */
export function removeOmtOutput(stream: string, name?: string): Promise<void> {
  const base = `/api/v1/omt/outputs/${encodeURIComponent(stream)}`;
  return sendConfig(name ? `${base}?name=${encodeURIComponent(name)}` : base, 'DELETE');
}

/** A stream name for an OMT source: the part in parentheses of
 * `MACHINE (Name)`, lower-cased, with anything a stream name cannot hold
 * (A-Z a-z 0-9 _ - . +, at most 128) turned into `-`. */
export function omtStreamName(source: string): string {
  const inner = /\(([^()]*)\)\s*$/.exec(source)?.[1] ?? source;
  const name = inner
    .toLowerCase()
    .replace(/[^a-z0-9_.+-]+/g, '-')
    .replace(/-{2,}/g, '-')
    .replace(/^[-.]+|-+$/g, '')
    .slice(0, 128);
  return name || 'omt';
}

/** Every dropped frame, whatever the reason. */
export function totalDropped(dropped: Record<string, number>): number {
  return Object.values(dropped).reduce((a, b) => a + b, 0);
}
