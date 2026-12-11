//! Viewer sessions: who is watching what right now, over which protocol,
//! from where, and how much has been sent; and a way to end one.
//!
//! An output opens a [`Session`] when it starts serving a viewer and keeps
//! it for the connection's life; dropping it closes the session. The output
//! adds the bytes it sends and watches [`Session::kicked`] so an operator
//! can end the connection. A kick can also block the viewer's address from
//! that stream for a while ([`Sessions::kick`]), checked in
//! [`crate::Registry::authorize`] before any gate, so a kicked viewer does
//! not just reconnect.

use std::collections::HashMap;
use std::net::IpAddr;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use parking_lot::Mutex;
use tokio::sync::watch;

use crate::events::{Notifier, ServerEvent};

/// Blocks kept before expired ones are swept.
const SWEEP_AT: usize = 10_000;
/// Longest block a kick may ask for.
pub const MAX_BLOCK: Duration = Duration::from_secs(24 * 3600);

struct Entry {
    id: u64,
    stream: Arc<str>,
    protocol: &'static str,
    ip: Option<IpAddr>,
    started_unix: u64,
    started: Instant,
    bytes_out: AtomicU64,
    /// Round-trip time in µs; `u64::MAX` while unknown.
    rtt_us: AtomicU64,
    /// Packets lost (or retransmitted) toward the viewer, parts per million;
    /// `u64::MAX` while unknown.
    loss_ppm: AtomicU64,
    /// Labels an operator attached, for kicking a group at once.
    tags: Mutex<Vec<String>>,
    kick: watch::Sender<bool>,
}

/// One session as the API reports it.
#[derive(Debug, Clone, PartialEq)]
pub struct SessionInfo {
    pub id: u64,
    pub stream: String,
    pub protocol: &'static str,
    pub ip: Option<IpAddr>,
    /// Unix seconds.
    pub started: u64,
    pub duration_secs: u64,
    pub bytes_out: u64,
    /// When the protocol reports it (SRT, WHEP).
    pub rtt_ms: Option<f64>,
    /// Fraction of packets lost or retransmitted toward the viewer, 0..1,
    /// when the protocol reports it (SRT, WHEP).
    pub loss: Option<f64>,
    pub tags: Vec<String>,
}

/// Which sessions a bulk kick ends.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Selector {
    pub stream: Option<String>,
    pub tag: Option<String>,
}

/// Longest tag, and most tags per session.
pub const MAX_TAG_LEN: usize = 64;
pub const MAX_TAGS: usize = 16;

/// What [`Sessions::kick`] did.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum KickResult {
    NotFound,
    /// Ended; `blocked` says whether its address is now blocked.
    Kicked {
        blocked: bool,
    },
}

/// Every open session plus the kick blocks. One per [`crate::Registry`].
#[derive(Default)]
pub struct Sessions {
    next_id: AtomicU64,
    open: Mutex<HashMap<u64, Arc<Entry>>>,
    /// `(stream, ip)` → blocked until.
    blocked: Mutex<HashMap<(Arc<str>, IpAddr), Instant>>,
    /// Bytes sent by sessions that already closed, per protocol. Added
    /// under the `open` lock at the moment a session leaves it, so a
    /// scrape sees each byte either in a live session or here, never both.
    closed_bytes: Mutex<HashMap<&'static str, u64>>,
    /// `viewer.started` / `viewer.ended` go here.
    events: Notifier,
}

/// Per-protocol totals for `/metrics`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ProtocolTotals {
    pub protocol: &'static str,
    /// Sessions open right now.
    pub sessions: u64,
    /// Bytes sent to viewers since start, closed sessions included.
    pub bytes_out: u64,
}

impl Sessions {
    pub(crate) fn with_events(events: Notifier) -> Self {
        Self { events, ..Self::default() }
    }

    pub(crate) fn open(self: &Arc<Self>, stream: Arc<str>, protocol: &'static str, ip: Option<IpAddr>) -> Session {
        let id = self.next_id.fetch_add(1, Ordering::Relaxed) + 1;
        let (kick, rx) = watch::channel(false);
        let started_unix = SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |d| d.as_secs());
        let entry = Arc::new(Entry {
            id,
            stream,
            protocol,
            ip,
            started_unix,
            started: Instant::now(),
            bytes_out: AtomicU64::new(0),
            rtt_us: AtomicU64::new(u64::MAX),
            loss_ppm: AtomicU64::new(u64::MAX),
            tags: Mutex::new(Vec::new()),
            kick,
        });
        self.open.lock().insert(id, entry.clone());
        if self.events.heard() {
            self.events.send(ServerEvent::ViewerStarted {
                session: id,
                stream: entry.stream.to_string(),
                protocol,
                ip,
            });
        }
        Session { entry, sessions: self.clone(), kicked: rx }
    }

    /// Open sessions, oldest first; only `stream`'s when given.
    pub fn list(&self, stream: Option<&str>) -> Vec<SessionInfo> {
        let mut v: Vec<SessionInfo> =
            self.open.lock().values().filter(|e| stream.is_none_or(|s| &*e.stream == s)).map(|e| info(e)).collect();
        v.sort_by_key(|s| s.id);
        v
    }

    /// Open-session count and cumulative bytes sent per protocol, sorted by
    /// protocol. A protocol that has had a session stays listed (with 0
    /// open sessions) so its gauge drops to 0 instead of vanishing.
    pub fn protocol_totals(&self) -> Vec<ProtocolTotals> {
        let open = self.open.lock();
        let closed = self.closed_bytes.lock();
        let mut by: HashMap<&'static str, ProtocolTotals> =
            closed.iter().map(|(&p, &b)| (p, ProtocolTotals { protocol: p, sessions: 0, bytes_out: b })).collect();
        for e in open.values() {
            let t = by.entry(e.protocol).or_insert(ProtocolTotals { protocol: e.protocol, sessions: 0, bytes_out: 0 });
            t.sessions += 1;
            t.bytes_out += e.bytes_out.load(Ordering::Relaxed);
        }
        let mut v: Vec<_> = by.into_values().collect();
        v.sort_by_key(|t| t.protocol);
        v
    }

    /// Adds `tag` to session `id`. `Err` for an unknown session, a tag
    /// that is empty, too long or not `[A-Za-z0-9._:-]`, or too many tags.
    pub fn tag(&self, id: u64, tag: &str) -> Result<(), &'static str> {
        if tag.is_empty()
            || tag.len() > MAX_TAG_LEN
            || !tag.bytes().all(|b| b.is_ascii_alphanumeric() || b"._:-".contains(&b))
        {
            return Err("a tag is 1-64 characters of A-Z a-z 0-9 . _ : -");
        }
        let Some(e) = self.open.lock().get(&id).cloned() else { return Err("no such session") };
        let mut tags = e.tags.lock();
        if !tags.iter().any(|t| t == tag) {
            if tags.len() >= MAX_TAGS {
                return Err("at most 16 tags per session");
            }
            tags.push(tag.to_owned());
        }
        Ok(())
    }

    /// Ends every session matching `sel` (all of a stream, all with a tag,
    /// or both conditions together); returns the ids ended. An empty
    /// selector matches nothing.
    pub fn kick_matching(&self, sel: &Selector, block: Option<Duration>) -> Vec<u64> {
        if sel.stream.is_none() && sel.tag.is_none() {
            return Vec::new();
        }
        let ids: Vec<u64> = self
            .open
            .lock()
            .values()
            .filter(|e| sel.stream.as_deref().is_none_or(|s| &*e.stream == s))
            .filter(|e| sel.tag.as_deref().is_none_or(|t| e.tags.lock().iter().any(|x| x == t)))
            .map(|e| e.id)
            .collect();
        ids.into_iter().filter(|&id| matches!(self.kick(id, block), KickResult::Kicked { .. })).collect()
    }

    /// Ends session `id`. With `block`, its address may not play that
    /// stream again for that long (capped at [`MAX_BLOCK`]); a session
    /// without an address cannot be blocked.
    pub fn kick(&self, id: u64, block: Option<Duration>) -> KickResult {
        let Some(e) = self.open.lock().get(&id).cloned() else { return KickResult::NotFound };
        let blocked = match (block, e.ip) {
            (Some(d), Some(ip)) if !d.is_zero() => {
                let now = Instant::now();
                let mut b = self.blocked.lock();
                if b.len() >= SWEEP_AT {
                    b.retain(|_, until| *until > now);
                }
                b.insert((e.stream.clone(), ip), now + d.min(MAX_BLOCK));
                true
            }
            _ => false,
        };
        let _ = e.kick.send(true);
        tracing::info!(session = id, stream = %e.stream, protocol = e.protocol, ip = ?e.ip, blocked, "session kicked");
        KickResult::Kicked { blocked }
    }

    /// Whether `ip` is blocked from playing `stream` by a kick.
    pub fn is_blocked(&self, stream: &str, ip: IpAddr) -> bool {
        let mut b = self.blocked.lock();
        if b.is_empty() {
            return false;
        }
        let key = (Arc::<str>::from(stream), ip);
        match b.get(&key) {
            Some(until) if *until > Instant::now() => true,
            Some(_) => {
                b.remove(&key);
                false
            }
            None => false,
        }
    }

    fn close(&self, id: u64) {
        let mut open = self.open.lock();
        let Some(e) = open.remove(&id) else { return };
        let bytes = e.bytes_out.load(Ordering::Relaxed);
        *self.closed_bytes.lock().entry(e.protocol).or_insert(0) += bytes;
        drop(open);
        if self.events.heard() {
            self.events.send(ServerEvent::ViewerEnded {
                session: id,
                stream: e.stream.to_string(),
                protocol: e.protocol,
                ip: e.ip,
                duration_secs: e.started.elapsed().as_secs(),
                bytes,
                kicked: *e.kick.borrow(),
            });
        }
    }
}

fn info(e: &Entry) -> SessionInfo {
    let rtt = e.rtt_us.load(Ordering::Relaxed);
    let loss = e.loss_ppm.load(Ordering::Relaxed);
    SessionInfo {
        id: e.id,
        stream: e.stream.to_string(),
        protocol: e.protocol,
        ip: e.ip,
        started: e.started_unix,
        duration_secs: e.started.elapsed().as_secs(),
        bytes_out: e.bytes_out.load(Ordering::Relaxed),
        rtt_ms: (rtt != u64::MAX).then(|| rtt as f64 / 1000.0),
        loss: (loss != u64::MAX).then(|| loss as f64 / 1e6),
        tags: e.tags.lock().clone(),
    }
}

/// Writes a session's link quality from another task than the one holding
/// the [`Session`] (a WebRTC engine, say). Does not keep the session open.
#[derive(Clone)]
pub struct Quality(Arc<Entry>);

impl Quality {
    pub fn set_rtt(&self, rtt: Duration) {
        self.0.rtt_us.store(rtt.as_micros().min(u64::MAX as u128 - 1) as u64, Ordering::Relaxed);
    }

    /// `fraction` of packets lost toward the viewer, clamped to 0..=1.
    pub fn set_loss(&self, fraction: f64) {
        let f = if fraction.is_finite() { fraction.clamp(0.0, 1.0) } else { 0.0 };
        self.0.loss_ppm.store((f * 1e6).round() as u64, Ordering::Relaxed);
    }
}

/// One open viewer session. Dropping it closes the session.
pub struct Session {
    entry: Arc<Entry>,
    sessions: Arc<Sessions>,
    kicked: watch::Receiver<bool>,
}

impl Session {
    pub fn id(&self) -> u64 {
        self.entry.id
    }

    /// A handle to report RTT and loss for this session.
    pub fn quality(&self) -> Quality {
        Quality(self.entry.clone())
    }

    /// Counts `n` bytes sent to the viewer.
    pub fn add_bytes(&self, n: usize) {
        self.entry.bytes_out.fetch_add(n as u64, Ordering::Relaxed);
    }

    /// Whether an operator ended this session.
    pub fn is_kicked(&self) -> bool {
        *self.kicked.borrow()
    }

    /// Resolves when an operator ends this session. Cancel-safe: meant for
    /// a `select!` arm next to the output's own work.
    pub async fn kicked(&mut self) {
        let _ = self.kicked.wait_for(|k| *k).await;
    }
}

impl Drop for Session {
    fn drop(&mut self) {
        self.sessions.close(self.entry.id);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn open_list_kick_and_close() {
        let s = Arc::new(Sessions::default());
        let ip: IpAddr = "203.0.113.5".parse().unwrap();
        let mut a = s.open("cam".into(), "srt", Some(ip));
        let b = s.open("other".into(), "rtsp", None);
        a.add_bytes(1316);
        a.add_bytes(1316);

        let all = s.list(None);
        assert_eq!(all.len(), 2);
        assert_eq!(all[0].bytes_out, 2632);
        assert_eq!(s.list(Some("other")).iter().map(|x| x.id).collect::<Vec<_>>(), vec![b.id()]);

        assert_eq!(s.kick(999, None), KickResult::NotFound);
        assert_eq!(s.kick(a.id(), Some(Duration::from_secs(60))), KickResult::Kicked { blocked: true });
        tokio::time::timeout(Duration::from_secs(1), a.kicked()).await.expect("kick wakes the session");
        assert!(a.is_kicked());
        assert!(s.is_blocked("cam", ip));
        assert!(!s.is_blocked("other", ip), "blocks are per stream");

        assert_eq!(s.kick(b.id(), Some(Duration::from_secs(60))), KickResult::Kicked { blocked: false }, "no address");
        drop(a);
        drop(b);
        assert!(s.list(None).is_empty(), "dropping closes");
    }

    #[tokio::test]
    async fn quality_tags_and_bulk_kicks() {
        let s = Arc::new(Sessions::default());
        let a = s.open("cam".into(), "srt", None);
        let b = s.open("cam".into(), "whep", None);
        let c = s.open("other".into(), "srt", None);
        assert_eq!((s.list(None)[0].rtt_ms, s.list(None)[0].loss), (None, None), "unknown until reported");
        a.quality().set_rtt(Duration::from_micros(12_500));
        a.quality().set_loss(0.02);
        let la = &s.list(Some("cam"))[0];
        assert_eq!((la.rtt_ms, la.loss), (Some(12.5), Some(0.02)));

        assert!(s.tag(a.id(), "vip").is_ok());
        assert!(s.tag(a.id(), "vip").is_ok(), "idempotent");
        assert!(s.tag(c.id(), "vip").is_ok());
        assert!(s.tag(b.id(), "bad tag").is_err());
        assert!(s.tag(999, "x").is_err());
        assert_eq!(s.list(Some("cam"))[0].tags, vec!["vip".to_string()]);

        assert!(s.kick_matching(&Selector::default(), None).is_empty(), "empty selector kicks nothing");
        let sel = Selector { stream: Some("cam".into()), tag: Some("vip".into()) };
        assert_eq!(s.kick_matching(&sel, None), vec![a.id()], "both conditions");
        let mut ids = s.kick_matching(&Selector { stream: None, tag: Some("vip".into()) }, None);
        ids.sort();
        assert_eq!(ids, vec![a.id(), c.id()]);
        assert_eq!(s.kick_matching(&Selector { stream: Some("cam".into()), tag: None }, None).len(), 2);
        assert!(b.is_kicked());
    }

    #[tokio::test]
    async fn protocol_totals_keep_closed_bytes() {
        let s = Arc::new(Sessions::default());
        let a = s.open("cam".into(), "srt", None);
        let b = s.open("cam".into(), "srt", None);
        let c = s.open("cam".into(), "whep", None);
        a.add_bytes(1000);
        b.add_bytes(500);
        c.add_bytes(7);
        let t = s.protocol_totals();
        assert_eq!(
            t,
            vec![
                ProtocolTotals { protocol: "srt", sessions: 2, bytes_out: 1500 },
                ProtocolTotals { protocol: "whep", sessions: 1, bytes_out: 7 },
            ]
        );
        drop(a);
        let t = s.protocol_totals();
        assert_eq!(t[0], ProtocolTotals { protocol: "srt", sessions: 1, bytes_out: 1500 }, "closed bytes kept once");
        b.add_bytes(1);
        drop(b);
        drop(c);
        let t = s.protocol_totals();
        assert_eq!(t[0], ProtocolTotals { protocol: "srt", sessions: 0, bytes_out: 1501 });
        assert_eq!(t[1], ProtocolTotals { protocol: "whep", sessions: 0, bytes_out: 7 });
    }

    #[tokio::test]
    async fn viewer_events_carry_bytes_and_kicks() {
        let n = Notifier::default();
        let mut rx = n.subscribe();
        let s = Arc::new(Sessions::with_events(n));
        let ip: IpAddr = "203.0.113.5".parse().unwrap();
        let a = s.open("cam".into(), "srt", Some(ip));
        a.add_bytes(1316);
        let id = a.id();
        s.kick(id, None);
        drop(a);
        assert_eq!(
            rx.try_recv().unwrap(),
            ServerEvent::ViewerStarted { session: id, stream: "cam".into(), protocol: "srt", ip: Some(ip) }
        );
        assert_eq!(
            rx.try_recv().unwrap(),
            ServerEvent::ViewerEnded {
                session: id,
                stream: "cam".into(),
                protocol: "srt",
                ip: Some(ip),
                duration_secs: 0,
                bytes: 1316,
                kicked: true,
            }
        );
    }

    #[test]
    fn blocks_expire() {
        let s = Sessions::default();
        let ip: IpAddr = "198.51.100.1".parse().unwrap();
        s.blocked.lock().insert(("cam".into(), ip), Instant::now() - Duration::from_secs(1));
        assert!(!s.is_blocked("cam", ip));
        assert!(s.blocked.lock().is_empty(), "expired entry removed");
    }
}
