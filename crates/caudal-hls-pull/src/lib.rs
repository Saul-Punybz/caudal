//! `[[hls.pull]]`: a remote HLS or LL-HLS stream into Caudal, what
//! MistServer's HLS input does. Caudal fetches the playlist (`.m3u8`), picks
//! the highest-`BANDWIDTH` variant of a master playlist, polls the media
//! playlist and fetches each new segment once, in media-sequence order.
//!
//! - MPEG-TS segments go to one long-lived [`caudal_ts::ingest::TsIngest`]
//!   (the demuxer SRT, UDP and HTTP-TS use, so the same codecs work).
//! - fMP4 / CMAF segments (`EXT-X-MAP`, what Caudal's own LL-HLS and most
//!   modern packagers write) go through [`caudal_cmaf::demux`]: the init
//!   segment announces the tracks (H.264, H.265, AV1, AAC, Opus), each
//!   media segment's samples become frames on their tracks' own
//!   timescales. A new `EXT-X-MAP` mid-stream (new codec settings) is
//!   fetched and re-announced, and spliced like a discontinuity.
//!
//! - Live: starts [`LIVE_EDGE_SEGMENTS`] segments from the end, as players
//!   do, then polls every target duration (half of one when nothing was
//!   new, as RFC 8216 §6.3.4 asks). LL-HLS playlists work the same way, on
//!   whole segments: parts and blocking reloads are not used, so the
//!   latency is that of plain HLS.
//! - Segments are fed at most [`LEAD_TARGET_DURATIONS`] target durations
//!   ahead of real time, so a playlist with `EXT-X-ENDLIST` from the start
//!   (VOD) plays out at its own pace instead of all at once, and its stream
//!   ends when the last segment has played out, not when it was fetched.
//! - `EXT-X-BYTERANGE` segments and `EXT-X-MAP` ranges (one file per
//!   rendition) are fetched with HTTP `Range` requests; a server that
//!   ignores `Range` is read up to the range and the range cut out.
//! - A segment that fails to download is skipped (logged); segments that
//!   slid out of the playlist before they were fetched are a gap.
//!   `EXT-X-DISCONTINUITY`, and a media sequence that starts over (the
//!   source restarted), splice the timeline with
//!   [`TsIngest::discontinuity`].
//! - The stream is published on the first segment and ends after
//!   [`STALL_TARGET_DURATIONS`] target durations without a new one, or
//!   when the last segment of an `EXT-X-ENDLIST` playlist played out. After an
//!   `EXT-X-ENDLIST` the pull waits for the playlist to go live again
//!   rather than replaying it. Failures reconnect with backoff
//!   ([`BACKOFF_MIN`]..[`BACKOFF_MAX`]).
//! - Encrypted (`EXT-X-KEY`) and packed-audio segments (and fMP4 without
//!   an `EXT-X-MAP`) are refused with a log line. A playlist that switches
//!   between TS and fMP4 starts a new session.

mod fmp4;
pub mod playlist;

use std::sync::Arc;
use std::time::Duration;

use caudal_cmaf::demux::Fmp4Demux;
use caudal_core::{BufferConfig, PublishError, Publisher, Registry};
use caudal_ts::ingest::TsIngest;
use parking_lot::Mutex;
use reqwest::Url;
use tokio::time::Instant;

use crate::fmp4::Fmp4Ingest;
use crate::playlist::{ByteRange, Map, Media, Playlist, Segment};

pub const BACKOFF_MIN: Duration = Duration::from_secs(1);
pub const BACKOFF_MAX: Duration = Duration::from_secs(30);
/// A live stream starts this many segments before the newest one.
pub const LIVE_EDGE_SEGMENTS: usize = 3;
/// No new segment for this many target durations: the source stopped.
pub const STALL_TARGET_DURATIONS: u32 = 3;
/// The stall timeout is never shorter than this.
pub const STALL_MIN: Duration = Duration::from_secs(4);
/// Segments are fed at most this many target durations ahead of real time
/// (counted from the first one): enough that the next download is in
/// before viewers run out, not so much that a VOD playlist is dumped.
pub const LEAD_TARGET_DURATIONS: f64 = 2.0;
const CONNECT_TIMEOUT: Duration = Duration::from_secs(10);
const REQUEST_TIMEOUT: Duration = Duration::from_secs(30);
const TS_SYNC: u8 = 0x47;

/// One `[[hls.pull]]`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HlsPull {
    pub stream: String,
    pub url: String,
}

/// Checks a pull URL: `http://` or `https://` with a host. The path need
/// not end in `.m3u8`; what the server sends is checked when fetched.
pub fn parse_url(url: &str) -> Result<Url, String> {
    let shown = caudal_core::net::redact_url(url);
    let u = Url::parse(url).map_err(|e| format!("{shown:?}: {e}"))?;
    if !matches!(u.scheme(), "http" | "https") {
        return Err(format!("{shown:?}: expected http:// or https://"));
    }
    if u.host_str().is_none_or(str::is_empty) {
        return Err(format!("{shown:?}: needs a host"));
    }
    Ok(u)
}

/// True when `url` names an HLS playlist (its path ends in `.m3u8`).
pub fn is_playlist_url(url: &str) -> bool {
    Url::parse(url).is_ok_and(|u| u.path().to_ascii_lowercase().ends_with(".m3u8"))
}

enum Outcome {
    /// Segments were published, then stopped coming.
    Flowed,
    /// The `EXT-X-ENDLIST` playlist was published to its end.
    Ended,
    /// Nothing was published: the playlist or segments could not be had.
    Failed,
    /// The source is something this pull cannot play (encrypted, packed
    /// audio, an init segment with no usable track).
    Unsupported,
    /// The playlist still ends with `EXT-X-ENDLIST`: nothing new to play.
    StillEnded,
    /// Nothing will ever work (bad name): stop the pull.
    Fatal,
}

/// `url` safe for a log line or an error string: its password and query
/// values (a CDN's signed token) masked.
fn shown(url: &Url) -> String {
    caudal_core::net::redact_url(url.as_str())
}

/// A request error with its causes, URL left out: reqwest's own message
/// for a body that stopped arriving is just "error decoding response body",
/// whatever the cause (the request's time limit, a reset connection).
fn describe(e: reqwest::Error) -> String {
    let e = e.without_url();
    let mut s = if e.is_timeout() {
        format!(
            "timed out ({} s to connect, {} s for the whole request): {e}",
            CONNECT_TIMEOUT.as_secs(),
            REQUEST_TIMEOUT.as_secs()
        )
    } else {
        e.to_string()
    };
    let mut cause = std::error::Error::source(&e);
    while let Some(c) = cause {
        s.push_str(": ");
        s.push_str(&c.to_string());
        cause = c.source();
    }
    s
}

/// `url`, or `range` of it, for a log line or an error string.
fn shown_range(url: &Url, range: Option<ByteRange>) -> String {
    match range {
        Some(r) => format!("{} (bytes {r})", shown(url)),
        None => shown(url),
    }
}

/// GETs `url`, asking for just `range` of it when given (HTTP `Range`).
async fn get(client: &reqwest::Client, url: &Url, range: Option<ByteRange>) -> Result<reqwest::Response, String> {
    let mut req = client.get(url.clone());
    if let Some(r) = range {
        req = req.header(reqwest::header::RANGE, r.header());
    }
    match req.send().await {
        Ok(r) if r.status().is_success() => Ok(r),
        Ok(r) => Err(format!("{}: HTTP {}", shown_range(url, range), r.status())),
        Err(e) => Err(format!("{}: {}", shown_range(url, range), describe(e))),
    }
}

/// The first byte of a `Content-Range: bytes <first>-<last>/<size>`.
fn content_range_start(resp: &reqwest::Response) -> Option<u64> {
    let v = resp.headers().get(reqwest::header::CONTENT_RANGE)?.to_str().ok()?;
    v.trim().strip_prefix("bytes")?.trim().split('-').next()?.trim().parse().ok()
}

/// Reads the body, dropping its first `skip` bytes and keeping the `len`
/// after them; stops reading there. Fewer: the body ended first.
async fn read_span(resp: &mut reqwest::Response, mut skip: u64, len: u64) -> Result<bytes::Bytes, reqwest::Error> {
    let mut out = bytes::BytesMut::new();
    let len = usize::try_from(len).unwrap_or(usize::MAX);
    while out.len() < len {
        let Some(mut chunk) = resp.chunk().await? else { break };
        if skip > 0 {
            let n = usize::try_from(skip).unwrap_or(usize::MAX).min(chunk.len());
            let _ = chunk.split_to(n);
            skip -= n as u64;
        }
        let take = chunk.len().min(len - out.len());
        out.extend_from_slice(&chunk[..take]);
    }
    Ok(out.freeze())
}

/// Fetches a segment or an init segment: the whole of `url`, or `range` of
/// it. A range is asked for with HTTP `Range` and must come back as `206
/// Partial Content` starting at its offset; a server that ignores `Range`
/// (`200` and the whole resource) is read only up to the range's end, and
/// the range cut out of it.
async fn fetch(client: &reqwest::Client, url: &Url, range: Option<ByteRange>) -> Result<bytes::Bytes, String> {
    let what = || shown_range(url, range);
    let mut resp = get(client, url, range).await?;
    let Some(r) = range else {
        return resp.bytes().await.map_err(|e| format!("{}: {}", what(), describe(e)));
    };
    let skip = if resp.status() == reqwest::StatusCode::PARTIAL_CONTENT {
        match content_range_start(&resp) {
            Some(start) if start != r.offset => {
                return Err(format!("{}: the server sent bytes from {start}", what()));
            }
            _ => 0,
        }
    } else {
        tracing::debug!(url = %what(), status = %resp.status(), "hls pull: Range not honoured; reading up to the range");
        r.offset
    };
    let body = read_span(&mut resp, skip, r.length).await.map_err(|e| format!("{}: {}", what(), describe(e)))?;
    if (body.len() as u64) < r.length {
        return Err(format!("{}: the body ended after {} of {} bytes", what(), body.len(), r.length));
    }
    Ok(body)
}

/// Fetches and parses a playlist; the base for its URIs is where it was
/// served from after redirects.
async fn fetch_playlist(client: &reqwest::Client, url: &Url) -> Result<(Url, Playlist), String> {
    let resp = get(client, url, None).await?;
    let base = resp.url().clone();
    let text = resp.text().await.map_err(|e| format!("{}: {}", shown(url), describe(e)))?;
    let p = playlist::parse(&text, &base).map_err(|e| format!("{}: {e}", shown(&base)))?;
    Ok((base, p))
}

/// The media playlist behind `url`: itself, or the best variant of a
/// master playlist.
async fn resolve(client: &reqwest::Client, url: &Url) -> Result<(Url, Media), String> {
    match fetch_playlist(client, url).await? {
        (base, Playlist::Media(m)) => Ok((base, m)),
        (_, Playlist::Master(variants)) => {
            let best = playlist::best_variant(&variants).expect("a master playlist has variants");
            tracing::debug!(variant = %shown(&best.uri), bandwidth = best.bandwidth, "hls pull: picked the highest bandwidth");
            match fetch_playlist(client, &best.uri).await? {
                (base, Playlist::Media(m)) => Ok((base, m)),
                (base, Playlist::Master(_)) => {
                    Err(format!("{}: a master playlist inside a master playlist", shown(&base)))
                }
            }
        }
    }
}

/// Why a media playlist cannot be pulled, if it cannot.
fn unsupported(m: &Media) -> Option<&'static str> {
    m.encrypted.then_some("encrypted segments (EXT-X-KEY) are not supported")
}

/// Where a session's segments go, once the first one arrived.
enum Sink {
    Ts(Box<TsIngest>),
    Fmp4(Box<Fmp4Ingest>),
}

/// Publishes the pull's stream, or the outcome that ends the session.
fn publish(
    pull: &HlsPull,
    registry: &Arc<Registry>,
    buffer: BufferConfig,
    media_url: &Url,
) -> Result<Publisher, Outcome> {
    match registry.publish(&pull.stream, buffer) {
        Ok(p) => {
            tracing::info!(stream = %pull.stream, url = %shown(media_url), "hls pull: segments arriving; published");
            Ok(p)
        }
        Err(PublishError::Busy(_)) => {
            tracing::warn!(stream = %pull.stream, "hls pull: stream already has a publisher; retrying");
            Err(Outcome::Failed)
        }
        Err(PublishError::InvalidName) => {
            tracing::error!(stream = %pull.stream, "hls pull: invalid stream name; stopped");
            Err(Outcome::Fatal)
        }
    }
}

/// Fetches and parses an fMP4 init segment.
async fn fetch_init(client: &reqwest::Client, map: &Map) -> Result<Fmp4Demux, (bool, String)> {
    let body = fetch(client, &map.uri, map.range).await.map_err(|e| (false, e))?;
    Fmp4Demux::new(&body).map_err(|e| (true, format!("{}: {e}", shown_range(&map.uri, map.range))))
}

/// Real-time pacing: media seconds fed since the first segment went in,
/// against the clock.
#[derive(Debug, Default)]
struct Pace {
    started: Option<Instant>,
    fed_secs: f64,
}

impl Pace {
    /// Seconds of media fed beyond what real time has played out.
    fn ahead(&self) -> f64 {
        self.started.map_or(0.0, |t0| self.fed_secs - t0.elapsed().as_secs_f64())
    }

    /// Waits until no more than `lead` seconds ahead of real time.
    async fn hold(&self, lead: f64) {
        let over = self.ahead() - lead;
        if over > 0.0 {
            tokio::time::sleep(Duration::from_secs_f64(over)).await;
        }
    }

    /// A segment of `secs` went in; the clock starts with the first.
    fn fed(&mut self, secs: f64) {
        self.started.get_or_insert_with(Instant::now);
        self.fed_secs += secs;
    }
}

fn stall_after(target_duration: f64) -> Duration {
    Duration::from_secs_f64(target_duration * f64::from(STALL_TARGET_DURATIONS)).max(STALL_MIN)
}

/// The first segment a new session plays.
fn start_seq(m: &Media) -> u64 {
    if m.endlist {
        m.segments.first().map_or(0, |s| s.seq)
    } else {
        let i = m.segments.len().saturating_sub(LIVE_EDGE_SEGMENTS);
        m.segments.get(i).map_or(0, |s| s.seq)
    }
}

/// One pull session: resolve, then feed new segments until the source
/// stops. `after_end`: the last session ended on `EXT-X-ENDLIST`.
async fn session(
    client: &reqwest::Client,
    pull: &HlsPull,
    url: &Url,
    registry: &Arc<Registry>,
    buffer: BufferConfig,
    after_end: bool,
    events: &mut caudal_core::LinkEvents,
) -> Outcome {
    let (media_url, mut media) = match resolve(client, url).await {
        Ok(r) => r,
        Err(e) => {
            tracing::warn!(stream = %pull.stream, error = %e, "hls pull: no playlist");
            return Outcome::Failed;
        }
    };
    if after_end && media.endlist {
        return Outcome::StillEnded;
    }
    let mut next_seq = start_seq(&media);
    let mut sink: Option<Sink> = None;
    let mut splice = false;
    let mut last_new = Instant::now();
    let mut pace = Pace::default();
    loop {
        if let Some(why) = unsupported(&media) {
            tracing::error!(stream = %pull.stream, url = %shown(&media_url), "hls pull: {why}");
            return if sink.is_some() { Outcome::Flowed } else { Outcome::Unsupported };
        }
        let td = media.target_duration;
        let first = media.segments.first().map(|s| s.seq);
        let last = media.segments.last().map(|s| s.seq);
        match (first, last) {
            (_, Some(last)) if last.saturating_add(1) < next_seq => {
                tracing::info!(stream = %pull.stream, next_seq, last, "hls pull: media sequence started over; splicing");
                next_seq = start_seq(&media);
                splice = true;
            }
            (Some(first), _) if first > next_seq && sink.is_some() => {
                tracing::warn!(
                    stream = %pull.stream,
                    missed = first - next_seq,
                    "hls pull: segments left the playlist before they were fetched"
                );
                next_seq = first;
            }
            _ => {}
        }
        let mut fresh = false;
        let from = next_seq;
        for seg in media.segments.iter().filter(|s| s.seq >= from) {
            pace.hold(td * LEAD_TARGET_DURATIONS).await;
            next_seq = seg.seq + 1;
            fresh = true;
            last_new = Instant::now();
            let body = match fetch(client, &seg.uri, seg.range).await {
                Ok(b) => b,
                Err(e) => {
                    tracing::warn!(stream = %pull.stream, seq = seg.seq, error = %e, "hls pull: segment missed");
                    continue;
                }
            };
            let had_sink = sink.is_some();
            match feed(client, pull, registry, buffer, &media_url, &mut sink, seg, &body, splice).await {
                Ok(()) => {}
                Err(Some(outcome)) => return if had_sink { Outcome::Flowed } else { outcome },
                Err(None) => continue,
            }
            if !had_sink {
                events.up();
            }
            splice = false;
            pace.fed(seg.duration);
        }
        if media.endlist && media.segments.last().is_none_or(|s| s.seq < next_seq) {
            // The last segments went in ahead of real time: the stream ends
            // once they have played out, not while viewers still have them
            // to watch.
            let left = pace.ahead();
            if sink.is_some() && left > 0.0 {
                tracing::info!(stream = %pull.stream, secs = left, "hls pull: EXT-X-ENDLIST reached; ending once the last segments played out");
                pace.hold(0.0).await;
            }
            tracing::info!(stream = %pull.stream, "hls pull: EXT-X-ENDLIST reached; stream ended");
            return if sink.is_some() { Outcome::Ended } else { Outcome::StillEnded };
        }
        if last_new.elapsed() >= stall_after(td) {
            tracing::info!(stream = %pull.stream, "hls pull: no new segments");
            return if sink.is_some() { Outcome::Flowed } else { Outcome::Failed };
        }
        let wait = if fresh { td } else { td / 2.0 };
        tokio::time::sleep(Duration::from_secs_f64(wait.max(0.1))).await;
        match fetch_playlist(client, &media_url).await {
            Ok((_, Playlist::Media(m))) => media = m,
            Ok((_, Playlist::Master(_))) => {
                tracing::warn!(stream = %pull.stream, url = %shown(&media_url), "hls pull: the media playlist became a master");
            }
            Err(e) => tracing::warn!(stream = %pull.stream, error = %e, "hls pull: playlist reload failed"),
        }
    }
}

/// The init segment behind `map`. A download failure skips the segment;
/// an init with nothing playable ends the session.
async fn load_init(
    client: &reqwest::Client,
    pull: &HlsPull,
    seg: &Segment,
    map: &Map,
) -> Result<Fmp4Demux, Option<Outcome>> {
    match fetch_init(client, map).await {
        Ok(d) => Ok(d),
        Err((true, e)) => {
            tracing::error!(stream = %pull.stream, error = %e, "hls pull: unusable fMP4 init segment");
            Err(Some(Outcome::Unsupported))
        }
        Err((false, e)) => {
            tracing::warn!(stream = %pull.stream, seq = seg.seq, error = %e, "hls pull: init segment missed");
            Err(None)
        }
    }
}

fn push_fmp4(pull: &HlsPull, seg: &Segment, i: &mut Fmp4Ingest, body: &bytes::Bytes) {
    if let Err(e) = i.feed(body) {
        tracing::warn!(stream = %pull.stream, segment = %shown_range(&seg.uri, seg.range), error = %e, "hls pull: bad fMP4 segment skipped");
    }
}

/// Hands one fetched segment to the session's sink, publishing on the
/// first one. `Err(None)`: this segment is skipped; `Err(Some(_))`: the
/// session ends (with that outcome if nothing was published yet).
#[allow(clippy::too_many_arguments)]
async fn feed(
    client: &reqwest::Client,
    pull: &HlsPull,
    registry: &Arc<Registry>,
    buffer: BufferConfig,
    media_url: &Url,
    sink: &mut Option<Sink>,
    seg: &Segment,
    body: &bytes::Bytes,
    splice: bool,
) -> Result<(), Option<Outcome>> {
    let spliced = seg.discontinuity || splice;
    match &seg.map {
        Some(map) => match sink {
            Some(Sink::Ts(_)) => {
                tracing::info!(stream = %pull.stream, "hls pull: the playlist switched from MPEG-TS to fMP4; restarting");
                return Err(Some(Outcome::Flowed));
            }
            Some(Sink::Fmp4(i)) => {
                if spliced {
                    i.discontinuity();
                }
                if i.map() != map {
                    let d = load_init(client, pull, seg, map).await?;
                    tracing::info!(stream = %pull.stream, init = %shown_range(&map.uri, map.range), "hls pull: new init segment");
                    i.new_init(map.clone(), d);
                }
                push_fmp4(pull, seg, i, body);
            }
            None => {
                let d = load_init(client, pull, seg, map).await?;
                let p = publish(pull, registry, buffer, media_url).map_err(Some)?;
                let mut i = Fmp4Ingest::new(p, map.clone(), d);
                push_fmp4(pull, seg, &mut i, body);
                *sink = Some(Sink::Fmp4(Box::new(i)));
            }
        },
        None => {
            if body.first() != Some(&TS_SYNC) {
                tracing::error!(
                    stream = %pull.stream,
                    segment = %shown_range(&seg.uri, seg.range),
                    "hls pull: the segment is not MPEG-TS (fMP4 without EXT-X-MAP, or packed audio); not supported"
                );
                return Err(Some(Outcome::Unsupported));
            }
            match sink {
                Some(Sink::Fmp4(_)) => {
                    tracing::info!(stream = %pull.stream, "hls pull: the playlist switched from fMP4 to MPEG-TS; restarting");
                    return Err(Some(Outcome::Flowed));
                }
                Some(Sink::Ts(i)) if spliced => i.discontinuity(),
                Some(Sink::Ts(_)) => {}
                None => {
                    let p = publish(pull, registry, buffer, media_url).map_err(Some)?;
                    *sink = Some(Sink::Ts(Box::new(TsIngest::new(p))));
                }
            }
            if let Some(Sink::Ts(i)) = sink.as_mut() {
                i.feed(body);
            }
        }
    }
    Ok(())
}

/// Runs one pull until its task is aborted (a reload removing it, or
/// shutdown).
async fn run(pull: HlsPull, registry: Arc<Registry>, buffer: BufferConfig) {
    let url = match parse_url(&pull.url) {
        Ok(u) => u,
        Err(e) => {
            tracing::error!(stream = %pull.stream, error = %e, "hls pull: bad url; not started");
            return;
        }
    };
    let client = match reqwest::Client::builder().connect_timeout(CONNECT_TIMEOUT).timeout(REQUEST_TIMEOUT).build() {
        Ok(c) => c,
        Err(e) => {
            tracing::error!(stream = %pull.stream, error = %e, "hls pull: no HTTP client; not started");
            return;
        }
    };
    tracing::info!(stream = %pull.stream, url = %caudal_core::net::redact_url(&pull.url), "hls pull started");
    let mut backoff = BACKOFF_MIN;
    let mut after_end = false;
    let mut events = registry.link_events(
        caudal_core::Direction::Pull,
        "hls",
        &pull.stream,
        caudal_core::net::redact_url(&pull.url),
    );
    loop {
        match session(&client, &pull, &url, &registry, buffer, after_end, &mut events).await {
            Outcome::Flowed => {
                events.down(None, None);
                tracing::info!(stream = %pull.stream, "hls pull: stream ended; reconnecting");
                backoff = BACKOFF_MIN;
                after_end = false;
            }
            Outcome::Ended => {
                events.down(None, None);
                backoff = BACKOFF_MIN;
                after_end = true;
            }
            Outcome::StillEnded => {
                backoff = (backoff * 2).min(BACKOFF_MAX);
                after_end = true;
            }
            Outcome::Failed => {
                events.fail("no playlist, no segments, or the stream name is busy");
                backoff = (backoff * 2).min(BACKOFF_MAX);
            }
            Outcome::Unsupported => {
                events.fail("unsupported playlist or segments");
                backoff = BACKOFF_MAX;
            }
            Outcome::Fatal => return,
        }
        tokio::time::sleep(backoff).await;
    }
}

struct Entry {
    pull: HlsPull,
    task: tokio::task::JoinHandle<()>,
}

/// The running `[[hls.pull]]`s. Cheap to clone.
#[derive(Clone)]
pub struct HlsPullHandle {
    entries: Arc<Mutex<Vec<Entry>>>,
    buffer: BufferConfig,
}

fn spawn(registry: Arc<Registry>, buffer: BufferConfig, pull: HlsPull) -> Entry {
    let p = pull.clone();
    Entry { pull, task: tokio::spawn(run(p, registry, buffer)) }
}

/// Starts every pull. Must be called inside a tokio runtime.
pub fn start_pulls(registry: Arc<Registry>, buffer: BufferConfig, pulls: Vec<HlsPull>) -> HlsPullHandle {
    let entries = pulls.into_iter().map(|p| spawn(registry.clone(), buffer, p)).collect();
    HlsPullHandle { entries: Arc::new(Mutex::new(entries)), buffer }
}

impl HlsPullHandle {
    /// Unchanged pulls keep running; removed ones stop (ending their
    /// stream), new or changed ones start.
    pub fn reload(&self, registry: &Arc<Registry>, pulls: Vec<HlsPull>) {
        let mut entries = self.entries.lock();
        let mut remaining = std::mem::take(&mut *entries);
        let mut next = Vec::with_capacity(pulls.len());
        for p in pulls {
            match remaining.iter().position(|e| e.pull == p) {
                Some(pos) => next.push(remaining.remove(pos)),
                None => next.push(spawn(registry.clone(), self.buffer, p)),
            }
        }
        for gone in remaining {
            gone.task.abort();
        }
        *entries = next;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn fetch_errors_mask_the_token() {
        let closed = std::net::TcpListener::bind("127.0.0.1:0").unwrap().local_addr().unwrap();
        let url = Url::parse(&format!("http://u:pw@{closed}/live/index.m3u8?token=s3cret")).unwrap();
        let client = reqwest::Client::new();
        let e = fetch_playlist(&client, &url).await.unwrap_err();
        assert!(e.contains("token=****"), "{e}");
        assert!(!e.contains("s3cret") && !e.contains(":pw@"), "{e}");
    }

    fn file_byte(i: usize) -> u8 {
        (i % 251) as u8
    }

    /// One 10 000-byte file served four ways: `/ranged` honours `Range`,
    /// `/full` ignores it, `/wrong` answers 206 from the wrong offset,
    /// `/short` answers 206 with too few bytes. The `Range` headers seen are
    /// recorded.
    async fn range_server() -> (std::net::SocketAddr, Arc<Mutex<Vec<String>>>) {
        use axum::extract::{Path, State};
        use axum::http::{HeaderMap, StatusCode, header};
        type Seen = Arc<Mutex<Vec<String>>>;
        async fn serve(State(seen): State<Seen>, Path(how): Path<String>, h: HeaderMap) -> axum::response::Response {
            use axum::response::IntoResponse;
            let file: Vec<u8> = (0..10_000).map(file_byte).collect();
            let range = h.get(header::RANGE).map(|v| v.to_str().unwrap().to_owned());
            seen.lock().push(range.clone().unwrap_or_default());
            let parsed = range.as_deref().and_then(|r| r.strip_prefix("bytes=")).map(|r| {
                let (a, b) = r.split_once('-').unwrap();
                (a.parse::<usize>().unwrap(), b.parse::<usize>().unwrap())
            });
            match (how.as_str(), parsed) {
                ("full", _) | (_, None) => file.into_response(),
                ("ranged", Some((a, b))) => (
                    StatusCode::PARTIAL_CONTENT,
                    [(header::CONTENT_RANGE, format!("bytes {a}-{b}/{}", file.len()))],
                    file[a..=b].to_vec(),
                )
                    .into_response(),
                ("wrong", Some((a, b))) => (
                    StatusCode::PARTIAL_CONTENT,
                    [(header::CONTENT_RANGE, format!("bytes 0-{}/{}", b - a, file.len()))],
                    file[..=b - a].to_vec(),
                )
                    .into_response(),
                (_, Some((a, b))) => (StatusCode::PARTIAL_CONTENT, file[a..b].to_vec()).into_response(),
            }
        }
        let seen = Seen::default();
        let app = axum::Router::new().route("/{how}", axum::routing::get(serve)).with_state(seen.clone());
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        (addr, seen)
    }

    #[tokio::test]
    async fn byte_range_requests() {
        let (addr, seen) = range_server().await;
        let client = reqwest::Client::new();
        let url = |how: &str| Url::parse(&format!("http://{addr}/{how}")).unwrap();
        let r = ByteRange { offset: 1234, length: 4321 };
        let want: Vec<u8> = (1234..1234 + 4321).map(file_byte).collect();

        assert_eq!(fetch(&client, &url("ranged"), Some(r)).await.unwrap(), want, "206");
        assert_eq!(seen.lock().last().unwrap(), "bytes=1234-5554", "the last byte is inclusive");
        assert_eq!(fetch(&client, &url("full"), Some(r)).await.unwrap(), want, "200: cut out of the whole body");
        let first = ByteRange { offset: 0, length: 1 };
        assert_eq!(&fetch(&client, &url("ranged"), Some(first)).await.unwrap()[..], [0]);
        assert_eq!(seen.lock().last().unwrap(), "bytes=0-0");
        let whole = fetch(&client, &url("ranged"), None).await.unwrap();
        assert_eq!(whole.len(), 10_000, "no range: the whole resource");
        assert_eq!(seen.lock().last().unwrap(), "", "and no Range header");

        let e = fetch(&client, &url("wrong"), Some(r)).await.unwrap_err();
        assert!(e.contains("bytes 4321@1234") && e.contains("sent bytes from 0"), "{e}");
        let e = fetch(&client, &url("short"), Some(r)).await.unwrap_err();
        assert!(e.contains("ended after 4320 of 4321 bytes"), "{e}");
        let past = ByteRange { offset: 9_000, length: 2_000 };
        let e = fetch(&client, &url("full"), Some(past)).await.unwrap_err();
        assert!(e.contains("ended after 1000 of 2000 bytes"), "a 200 shorter than the range: {e}");
    }

    /// A body that stops arriving: the error says it timed out, not just
    /// reqwest's "error decoding response body".
    #[tokio::test]
    async fn a_stalled_body_says_timed_out() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            let (mut s, _) = listener.accept().await.unwrap();
            let mut buf = [0u8; 1024];
            let _ = s.read(&mut buf).await;
            s.write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 1000000\r\n\r\nabc").await.unwrap();
            tokio::time::sleep(Duration::from_secs(10)).await;
        });
        let client = reqwest::Client::builder().timeout(Duration::from_millis(300)).build().unwrap();
        let e = fetch(&client, &Url::parse(&format!("http://{addr}/big.ts")).unwrap(), None).await.unwrap_err();
        assert!(e.starts_with(&format!("http://{addr}/big.ts: timed out")), "{e}");
        assert!(e.contains("error decoding response body: "), "with its cause: {e}");
    }

    #[test]
    fn urls() {
        assert!(parse_url("http://10.0.0.5:8080/live/index.m3u8").is_ok());
        assert!(parse_url("https://cdn.example/master.m3u8?token=x").is_ok());
        assert!(parse_url("https://cdn.example/playlist").is_ok(), "any path");
        assert!(parse_url("rtmp://h/app").unwrap_err().contains("http://"));
        assert!(parse_url("not a url").is_err());
        let e = parse_url("ftp://u:pw@cdn.example/live.m3u8?token=s3cret").unwrap_err();
        assert!(!e.contains("s3cret") && !e.contains("pw"), "{e}");
        assert!(is_playlist_url("http://h/live/INDEX.M3U8?token=x"));
        assert!(!is_playlist_url("http://h/stream.ts"));
        assert!(!is_playlist_url("http://h/?u=a.m3u8"), "the path, not the query");
    }

    fn media(endlist: bool, seqs: std::ops::Range<u64>) -> Media {
        let segments = seqs
            .map(|seq| playlist::Segment {
                seq,
                uri: Url::parse(&format!("http://h/{seq}.ts")).unwrap(),
                duration: 2.0,
                range: None,
                discontinuity: false,
                map: None,
            })
            .collect();
        Media { target_duration: 2.0, segments, endlist, encrypted: false }
    }

    #[test]
    fn where_a_session_starts() {
        assert_eq!(start_seq(&media(false, 10..16)), 13, "three from the live edge");
        assert_eq!(start_seq(&media(false, 10..12)), 10, "a short playlist from its start");
        assert_eq!(start_seq(&media(true, 10..16)), 10, "VOD from the start");
        assert_eq!(start_seq(&media(false, 0..0)), 0);
        assert_eq!(stall_after(1.0), STALL_MIN);
        assert_eq!(stall_after(6.0), Duration::from_secs(18));
    }

    /// Mux's x36xhzz VOD: 10 s segments, target duration 11. The first
    /// three go in at once (two target durations of lead), then one per
    /// 10 s of clock; the end waits for the last one to play out.
    #[tokio::test(start_paused = true)]
    async fn vod_is_paced_and_ends_after_playing_out() {
        let lead = 11.0 * LEAD_TARGET_DURATIONS;
        let t0 = Instant::now();
        let mut pace = Pace::default();
        assert_eq!(pace.ahead(), 0.0, "nothing fed: no clock yet");
        let mut fed_at = Vec::new();
        for _ in 0..6 {
            pace.hold(lead).await;
            fed_at.push(t0.elapsed().as_secs_f64().round());
            pace.fed(10.0);
        }
        assert_eq!(fed_at, [0.0, 0.0, 0.0, 8.0, 18.0, 28.0], "a burst of three, then real time");
        assert!((pace.ahead() - 32.0).abs() < 0.01, "60 s fed at 28 s: {}", pace.ahead());
        pace.hold(0.0).await;
        assert!((t0.elapsed().as_secs_f64() - 60.0).abs() < 0.01, "ends when its 60 s played out");
        assert!(pace.ahead().abs() < 0.01);
    }

    #[test]
    fn refused_sources() {
        let mut m = media(false, 0..3);
        assert!(unsupported(&m).is_none());
        m.segments[0].map = Some(Map { uri: Url::parse("http://h/init.mp4").unwrap(), range: None });
        assert!(unsupported(&m).is_none(), "fMP4 is played");
        m.encrypted = true;
        assert!(unsupported(&m).unwrap().contains("encrypted"));
    }
}
