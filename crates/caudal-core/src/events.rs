//! Server events: what happened, for whoever listens (the `[hooks]`
//! webhooks). Every subsystem reports through [`crate::Registry::notify`];
//! nothing here ever blocks or fails the caller. With no listener an event
//! costs one atomic load ([`Notifier::heard`]).

use std::net::IpAddr;
use std::time::Instant;

use tokio::sync::broadcast;

/// Events kept for a slow listener before the oldest are dropped.
pub(crate) const CAPACITY: usize = 1024;

/// Every event name, as sent in the webhook `type` field.
pub const EVENT_NAMES: [&str; 17] = [
    "stream.started",
    "stream.ended",
    "stream.bandwidth",
    "viewer.started",
    "viewer.ended",
    "push.started",
    "push.ended",
    "push.failed",
    "pull.connected",
    "pull.disconnected",
    "pull.failed",
    "recording.started",
    "recording.ended",
    "config.reloaded",
    "health.alert",
    "health.resolved",
    "failover.switched",
];

/// Which way a [`Link`] carries the stream.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Direction {
    /// Caudal sends a stream out (restream, SRT/WHIP/UDP push).
    Push,
    /// Caudal fetches a stream in (`[[*.pull]]`, OMT pulls).
    Pull,
}

/// One push or pull: `url` is always redacted (no key, password or query).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Link {
    pub direction: Direction,
    pub protocol: &'static str,
    pub stream: String,
    pub url: String,
}

/// What happened to a [`Link`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LinkChange {
    /// Connected (a pull also published its stream).
    Up,
    /// A connection that was up went away. `error` is `None` when the
    /// stream itself ended (push) or the source ended it cleanly (pull).
    Down { duration_secs: u64, bytes: Option<u64>, error: Option<String> },
    /// An attempt failed; sent once per outage, not once per retry.
    Failed { error: String },
}

/// One thing that happened. [`ServerEvent::name`] is its webhook `type`.
#[derive(Debug, Clone, PartialEq)]
pub enum ServerEvent {
    StreamStarted {
        stream: String,
    },
    StreamEnded {
        stream: String,
        duration_secs: u64,
        bytes_in: u64,
    },
    /// The stream's incoming bitrate went over `[hooks] bandwidth_kbps`.
    StreamBandwidth {
        stream: String,
        kbps: u64,
        threshold_kbps: u64,
    },
    ViewerStarted {
        session: u64,
        stream: String,
        protocol: &'static str,
        ip: Option<IpAddr>,
    },
    ViewerEnded {
        session: u64,
        stream: String,
        protocol: &'static str,
        ip: Option<IpAddr>,
        duration_secs: u64,
        bytes: u64,
        kicked: bool,
    },
    Link {
        link: Link,
        change: LinkChange,
    },
    RecordingStarted {
        stream: String,
        id: String,
        path: String,
    },
    RecordingEnded {
        stream: String,
        id: String,
        path: String,
        duration_ms: u64,
        bytes: u64,
        segments: u32,
        error: Option<String>,
    },
    ConfigReloaded {
        applied: Vec<String>,
        restarted: Vec<String>,
        requires_restart: Vec<String>,
    },
    /// A `[health]` rule fired (`resolved: false`) or cleared.
    Health {
        resolved: bool,
        rule: &'static str,
        stream: String,
        value: f64,
        threshold: f64,
    },
    FailoverSwitched {
        stream: String,
        from: Option<String>,
        to: String,
        reason: &'static str,
    },
}

impl ServerEvent {
    /// The webhook `type`, one of [`EVENT_NAMES`].
    pub fn name(&self) -> &'static str {
        match self {
            Self::StreamStarted { .. } => "stream.started",
            Self::StreamEnded { .. } => "stream.ended",
            Self::StreamBandwidth { .. } => "stream.bandwidth",
            Self::ViewerStarted { .. } => "viewer.started",
            Self::ViewerEnded { .. } => "viewer.ended",
            Self::Link { link, change } => match (link.direction, change) {
                (Direction::Push, LinkChange::Up) => "push.started",
                (Direction::Push, LinkChange::Down { .. }) => "push.ended",
                (Direction::Push, LinkChange::Failed { .. }) => "push.failed",
                (Direction::Pull, LinkChange::Up) => "pull.connected",
                (Direction::Pull, LinkChange::Down { .. }) => "pull.disconnected",
                (Direction::Pull, LinkChange::Failed { .. }) => "pull.failed",
            },
            Self::RecordingStarted { .. } => "recording.started",
            Self::RecordingEnded { .. } => "recording.ended",
            Self::ConfigReloaded { .. } => "config.reloaded",
            Self::Health { resolved: false, .. } => "health.alert",
            Self::Health { resolved: true, .. } => "health.resolved",
            Self::FailoverSwitched { .. } => "failover.switched",
        }
    }
}

/// The sending side, shared by the registry and its sessions.
#[derive(Clone)]
pub(crate) struct Notifier(broadcast::Sender<ServerEvent>);

impl Default for Notifier {
    fn default() -> Self {
        Self(broadcast::channel(CAPACITY).0)
    }
}

impl Notifier {
    /// Whether anyone listens; callers skip building an event otherwise.
    pub(crate) fn heard(&self) -> bool {
        self.0.receiver_count() > 0
    }

    pub(crate) fn send(&self, ev: ServerEvent) {
        if self.heard() {
            let _ = self.0.send(ev);
        }
    }

    pub(crate) fn subscribe(&self) -> broadcast::Receiver<ServerEvent> {
        self.0.subscribe()
    }
}

/// Turns one push's or pull's connect/drop/fail calls into edge-triggered
/// events: `up` once per connection, `down` only after an `up`, `fail` once
/// until the next `up`. Dropped while up (the task aborted by a reload or
/// shutdown) it reports `down` with error `"stopped"`. Get one from
/// [`crate::Registry::link_events`].
pub struct LinkEvents {
    notifier: Notifier,
    link: Link,
    up_since: Option<Instant>,
    failing: bool,
}

impl LinkEvents {
    pub(crate) fn new(notifier: Notifier, link: Link) -> Self {
        Self { notifier, link, up_since: None, failing: false }
    }

    fn emit(&self, change: LinkChange) {
        if self.notifier.heard() {
            self.notifier.send(ServerEvent::Link { link: self.link.clone(), change });
        }
    }

    /// Connected (a pull: its stream is published).
    pub fn up(&mut self) {
        if self.up_since.is_none() {
            self.up_since = Some(Instant::now());
            self.failing = false;
            self.emit(LinkChange::Up);
        }
    }

    /// The connection went away; nothing unless it was up. `error: None`
    /// when the stream (push) or the source (pull) ended normally.
    pub fn down(&mut self, bytes: Option<u64>, error: Option<String>) {
        if let Some(since) = self.up_since.take() {
            self.failing = error.is_some();
            self.emit(LinkChange::Down { duration_secs: since.elapsed().as_secs(), bytes, error });
        }
    }

    /// An attempt failed. While up this is a `down` with the error; while
    /// not, one `fail` per outage.
    pub fn fail(&mut self, error: impl std::fmt::Display) {
        if self.up_since.is_some() {
            self.down(None, Some(error.to_string()));
        } else if !self.failing {
            self.failing = true;
            self.emit(LinkChange::Failed { error: error.to_string() });
        }
    }
}

impl Drop for LinkEvents {
    fn drop(&mut self) {
        self.down(None, Some("stopped".into()));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn link(direction: Direction) -> Link {
        Link { direction, protocol: "rtmp", stream: "cam".into(), url: "rtmp://h/live/****".into() }
    }

    fn names(rx: &mut broadcast::Receiver<ServerEvent>) -> Vec<&'static str> {
        std::iter::from_fn(|| rx.try_recv().ok()).map(|e| e.name()).collect()
    }

    #[test]
    fn link_events_are_edge_triggered() {
        let n = Notifier::default();
        let mut rx = n.subscribe();
        let mut l = LinkEvents::new(n.clone(), link(Direction::Push));
        l.fail("refused");
        l.fail("refused again");
        l.down(None, None);
        assert_eq!(names(&mut rx), ["push.failed"], "one failure per outage, no down without an up");
        l.up();
        l.up();
        l.down(Some(10), None);
        l.up();
        l.fail("reset");
        l.fail("refused");
        assert_eq!(names(&mut rx), ["push.started", "push.ended", "push.started", "push.ended"]);
        l.up();
        drop(l);
        let evs: Vec<_> = std::iter::from_fn(|| rx.try_recv().ok()).collect();
        assert_eq!(evs.len(), 2);
        let ServerEvent::Link { change: LinkChange::Down { error, .. }, .. } = &evs[1] else { panic!("{evs:?}") };
        assert_eq!(error.as_deref(), Some("stopped"), "dropped while up");
    }

    #[test]
    fn names_cover_every_event() {
        let pull = |change| ServerEvent::Link { link: link(Direction::Pull), change };
        for (ev, name) in [
            (pull(LinkChange::Up), "pull.connected"),
            (pull(LinkChange::Down { duration_secs: 1, bytes: None, error: None }), "pull.disconnected"),
            (pull(LinkChange::Failed { error: "x".into() }), "pull.failed"),
            (
                ServerEvent::Health {
                    resolved: true,
                    rule: "no_keyframe",
                    stream: "a".into(),
                    value: 0.0,
                    threshold: 1.0,
                },
                "health.resolved",
            ),
        ] {
            assert_eq!(ev.name(), name);
            assert!(EVENT_NAMES.contains(&name));
        }
    }

    #[test]
    fn nothing_is_built_without_a_listener() {
        let n = Notifier::default();
        assert!(!n.heard());
        let ev = ServerEvent::StreamStarted { stream: "cam".into() };
        n.send(ev.clone()); // no receiver: dropped, no error
        let mut rx = n.subscribe();
        assert!(n.heard());
        n.send(ev.clone());
        assert_eq!(rx.try_recv().unwrap(), ev);
    }
}
