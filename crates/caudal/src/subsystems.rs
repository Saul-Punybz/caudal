//! Starts every ingest/output subsystem from a [`crate::config::Config`]
//! and, in [`Supervisor`], keeps what a config reload needs to apply the
//! smallest correct change per section:
//!
//! - **Hot, no restart:** `[[restream]]`, `[[multicast]]`, `[[channel]]`,
//!   `[[failover]]`, `[[srt.push]]`, `[[webrtc.push]]`, `[[push.auto]]`, `[[rtsp.pull]]`, `[[omt.pull]]`,
//!   `[[omt.output]]` (and `[omt] ffmpeg`) are each their own subsystem with a `reload` that
//!   diffs by identity — unchanged entries keep their task untouched, so
//!   a reload never drops an unrelated viewer or publisher. `[auth]` and
//!   `[hooks]` swap in place (`Registry::set_gate` is a live snapshot
//!   swap; a changed webhook config restarts only its own forwarder
//!   task). `[access]` / `[[access.rules]]` swap in place too
//!   (`caudal_access::Checker::reload`, an `arc-swap` internally, see its
//!   docs) without ever touching `Registry::set_gate`. Neither `[auth]`
//!   nor `[[access.rules]]` re-checks a session already granted: like
//!   `[transcode]`'s ladders (read fresh, via `arc-swap`, by every *new*
//!   publish; a transcode already running keeps the snapshot it started
//!   with), a new ruleset governs only the *next* publish/play request —
//!   an existing viewer or publisher a new deny rule would now refuse
//!   keeps streaming until it disconnects on its own. Revoking an
//!   in-progress session needs killing its connection some other way
//!   (there is no per-session kill switch today).
//! - **Restarted (this listener only):** `[rtmp]` (plain and RTMPS
//!   together), `[srt]`'s bind/
//!   latency/passphrase, and `[rtsp]`'s server/RTSPS fields each restart
//!   only their own listener task. Aborting it never drops an
//!   already-accepted connection: every connection handler is its own
//!   independently spawned task, not a child of the listener's accept
//!   loop.
//! - **`requires_restart`:** `[server]`, `[tls]`, `[webrtc]` (not its
//!   `[[webrtc.push]]`), `[moq]`,
//!   `[hls]`, `[record]`, `[buffer]`, `[admin]`, `[health]`, `[captions]`, `[cluster]` are wired once at startup into the
//!   single `axum::Router` passed to `axum::serve`; swapping them without
//!   restarting the process is out of scope here. A reload reports these
//!   sections changed, never silently ignoring them. So is `[omt]`'s
//!   discovery (`discovery_server`, `interfaces`, `exclude_interfaces`) once
//!   discovery has started: every OMT pull and output shares it.

use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::Arc;

use caudal_core::Registry;
use parking_lot::Mutex;

use crate::config::{self, Config};

/// Plugs `caudal-auth` (token) and `caudal-access` (IP/CIDR/country) into
/// the core's access gate as one combined check: access rules first (they
/// short-circuit on a network-level denial without even looking at the
/// token), then token auth. Either half can be a no-op (no `[auth]` keys,
/// no `[[access]]` rules) without disabling the other.
pub struct CombinedGate {
    auth: caudal_auth::Authorizer,
    /// Always present (even with an empty ruleset) once the registry has a
    /// gate installed at all; see `Supervisor::start`. Its own ruleset is
    /// swapped by `caudal_access::Checker::reload`, independent of `auth`.
    access: Arc<caudal_access::Checker>,
    /// `[cluster]`'s secret: a valid inter-node token may play any stream,
    /// before `[[access.rules]]` and `[auth]` (an edge enforces those for
    /// its own viewers). `None` outside a cluster.
    cluster: Option<caudal_cluster::Secret>,
    /// `[auth.hook]`: asked last, after the network rules and the token.
    hook: Option<Arc<caudal_auth::GateHook>>,
}

impl caudal_core::Gate for CombinedGate {
    fn check<'a>(
        &'a self,
        access: caudal_core::Access,
        stream: &'a str,
        token: Option<&'a str>,
        ip: Option<std::net::IpAddr>,
    ) -> caudal_core::GateFuture<'a> {
        Box::pin(async move {
            if access == caudal_core::Access::Play
                && let (Some(secret), Some(t)) = (&self.cluster, token)
                && secret.verify(t).is_some()
            {
                return Ok(());
            }
            if let Err(denied) = self.access.check(access, stream, ip) {
                tracing::info!(
                    stream, ip = ?ip, reason = denied.reason, detail = %denied.detail,
                    action = ?access, "access denied",
                );
                return Err(caudal_core::Denied::Refused(denied.to_string()));
            }
            let action = match access {
                caudal_core::Access::Publish => caudal_auth::Action::Publish,
                caudal_core::Access::Play => caudal_auth::Action::Play,
            };
            self.auth.check_request(action, stream, token, ip).await.map_err(|e| match e {
                caudal_auth::AuthError::Missing => caudal_core::Denied::Missing,
                other => caudal_core::Denied::Refused(other.to_string()),
            })?;
            if let Some(hook) = &self.hook {
                hook.check(action, stream, token, ip).await.map_err(caudal_core::Denied::Refused)?;
            }
            Ok(())
        })
    }

    /// A valid stream key stands in for the token; the network rules and
    /// `[auth.hook]` still judge the stream (the hook gets no token, so a
    /// key never reaches it).
    fn check_keyed<'a>(
        &'a self,
        access: caudal_core::Access,
        stream: &'a str,
        ip: Option<std::net::IpAddr>,
    ) -> caudal_core::GateFuture<'a> {
        Box::pin(async move {
            if let Err(denied) = self.access.check(access, stream, ip) {
                tracing::info!(
                    stream, ip = ?ip, reason = denied.reason, detail = %denied.detail,
                    action = ?access, "access denied",
                );
                return Err(caudal_core::Denied::Refused(denied.to_string()));
            }
            if let Some(hook) = &self.hook {
                let action = match access {
                    caudal_core::Access::Publish => caudal_auth::Action::Publish,
                    caudal_core::Access::Play => caudal_auth::Action::Play,
                };
                hook.check(action, stream, None, ip).await.map_err(caudal_core::Denied::Refused)?;
            }
            Ok(())
        })
    }
}

/// `[auth.rewrite]` as the core's [`caudal_core::Rewrite`]: asks the
/// routing service which stream a publish or play really goes to.
struct RewriteRouter {
    hook: Arc<caudal_auth::RewriteHook>,
    /// An edge pulling from this node plays the name its own rewrite
    /// already produced: a valid inter-node token is never routed again.
    cluster: Option<caudal_cluster::Secret>,
}

impl caudal_core::Rewrite for RewriteRouter {
    fn rewrite<'a>(&'a self, req: caudal_core::RewriteRequest<'a>) -> caudal_core::RewriteFuture<'a> {
        Box::pin(async move {
            if req.access == caudal_core::Access::Play
                && let (Some(secret), Some(t)) = (&self.cluster, req.token)
                && secret.verify(t).is_some()
            {
                return Ok(req.stream.to_owned());
            }
            let action = match req.access {
                caudal_core::Access::Publish => caudal_auth::Action::Publish,
                caudal_core::Access::Play => caudal_auth::Action::Play,
            };
            self.hook
                .rewrite(action, req.protocol, req.stream, req.token, req.ip)
                .await
                .map_err(caudal_core::Denied::Refused)
        })
    }
}

/// The `[auth.hook]`, `[auth.rewrite]` and stream key counters: one set
/// for the process, so `/metrics` survives reloads of `[auth]`.
#[derive(Clone, Default)]
pub struct HookStats {
    pub gate: Arc<caudal_auth::GateHookStats>,
    pub rewrite: Arc<caudal_auth::RewriteHookStats>,
    pub stream_keys: Arc<caudal_auth::StreamKeyStats>,
}

/// Applies the loaded `[auth]` section to the registry: reinstalls the
/// combined gate with a fresh `Authorizer`, keeping the current
/// `caudal-access` checker (its ruleset is independent, see
/// `apply_access`).
fn apply_auth(
    registry: &Arc<Registry>,
    access: &Arc<caudal_access::Checker>,
    cluster: &Option<caudal_cluster::Secret>,
    hook_stats: &HookStats,
    on_demand: &crate::on_demand::OnDemand,
    section: &config::AuthSection,
) {
    let auth = section.to_auth_config().expect("validated");
    if auth.keys.is_none() {
        tracing::warn!("no [auth] keys: anyone who can reach the server can publish and play (subject to [[access]])");
    } else {
        tracing::info!(publish = auth.publish, play = auth.play, "token auth enabled");
    }
    let hook = section.hook_config().expect("validated").map(|cfg| {
        let url = cfg.url.clone();
        match caudal_auth::GateHook::new(cfg, hook_stats.gate.clone()) {
            Ok(h) => {
                tracing::info!(url = %caudal_core::net::redact_url(&url), "auth hook enabled");
                Arc::new(h)
            }
            // Validated already; a failure here is an HTTP client that would
            // not build. Fail closed: refuse everything the hook guards
            // rather than silently skipping it.
            Err(e) => {
                tracing::error!(error = %e, "auth hook could not start; refusing what it guards");
                Arc::new(caudal_auth::GateHook::refusing(hook_stats.gate.clone()))
            }
        }
    });
    match section.rewrite_config().expect("validated") {
        Some(cfg) => {
            let (url, publish, play) = (cfg.url.clone(), cfg.publish, cfg.play);
            let hook = match caudal_auth::RewriteHook::new(cfg, hook_stats.rewrite.clone()) {
                Ok(h) => {
                    tracing::info!(url = %caudal_core::net::redact_url(&url), publish, play, "rewrite hook enabled");
                    h
                }
                Err(e) => {
                    tracing::error!(error = %e, "rewrite hook could not start; refusing what it routes");
                    caudal_auth::RewriteHook::refusing(publish, play, hook_stats.rewrite.clone())
                }
            };
            registry.set_rewrite(Arc::new(RewriteRouter { hook: Arc::new(hook), cluster: cluster.clone() }));
        }
        None => registry.clear_rewrite(),
    }
    let source = section.source.as_ref().map(|sec| {
        let cfg = sec.to_config().expect("validated");
        let url = cfg.url.clone();
        let hook = match caudal_auth::SourceHook::new(cfg, on_demand.hook_stats.clone()) {
            Ok(h) => {
                tracing::info!(%url, "source hook enabled");
                h
            }
            Err(e) => {
                tracing::error!(error = %e, "source hook could not start; no stream gets a source from it");
                caudal_auth::SourceHook::refusing(on_demand.hook_stats.clone())
            }
        };
        crate::on_demand::SourceHook { hook: Arc::new(hook), idle: std::time::Duration::from_secs(sec.idle_secs) }
    });
    on_demand.set_hook(source);
    let keys = section.stream_keys().expect("validated");
    if keys.is_empty() {
        registry.clear_stream_keys();
    } else {
        // Counts only, never the keys.
        tracing::info!(keys = keys.len(), keys_only = section.stream_keys_only, "stream keys enabled");
        registry.set_stream_keys(Arc::new(caudal_auth::StreamKeyTable::new(
            &keys,
            section.stream_keys_only,
            hook_stats.stream_keys.clone(),
        )));
    }
    registry.set_gate(Arc::new(CombinedGate {
        auth: caudal_auth::Authorizer::new(auth),
        access: access.clone(),
        cluster: cluster.clone(),
        hook,
    }));
}

/// Applies the loaded `[access]` / `[[access]]` sections: swaps the
/// ruleset in place on the existing `caudal-access::Checker` (see its
/// module docs), so denial counters and the installed gate object survive.
/// `Err` only on a config accepted by `serde` but rejected by
/// `AccessConfig::build` (e.g. a `country:` entry with a `geoip_db` that
/// stopped opening); `Config::validate` already runs the same check before
/// a reload gets here, so this is a safety net, not the primary guard.
fn apply_access(access: &Arc<caudal_access::Checker>, section: &config::AccessSection) -> Result<(), String> {
    access.reload(&section.to_access_config().expect("validated"))
}

/// How often `stream.bandwidth` samples each stream's incoming bytes.
const BANDWIDTH_EVERY: std::time::Duration = std::time::Duration::from_secs(5);

/// Sends a webhook for every server event an endpoint asked for (see
/// `caudal_core::events`), plus `stream.bandwidth` from sampling the
/// streams' incoming bytes, until aborted.
fn spawn_hooks(
    registry: &Arc<Registry>,
    hooks: caudal_auth::Hooks,
    bandwidth_kbps: Option<u64>,
) -> tokio::task::JoinHandle<()> {
    let mut events = registry.subscribe_events();
    let registry = registry.clone();
    let threshold = bandwidth_kbps.filter(|_| hooks.wants("stream.bandwidth"));
    tokio::spawn(async move {
        let mut tick = tokio::time::interval(BANDWIDTH_EVERY);
        tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        let mut bandwidth = Bandwidth::default();
        loop {
            tokio::select! {
                ev = events.recv() => match ev {
                    Ok(ev) => hooks.emit(ev),
                    Err(tokio::sync::broadcast::error::RecvError::Lagged(n)) => tracing::warn!(missed = n, "webhooks lagged"),
                    Err(_) => return,
                },
                _ = tick.tick(), if threshold.is_some() => {
                    let streams = registry.list().iter().map(|s| (s.name().to_owned(), s.stats().bytes_in)).collect();
                    for ev in bandwidth.sample(streams, BANDWIDTH_EVERY, threshold.unwrap_or(u64::MAX)) {
                        hooks.emit(ev);
                    }
                }
            }
        }
    })
}

/// `stream.bandwidth`: once when a stream's bitrate goes over the
/// threshold, again only after it has dropped back under it.
#[derive(Default)]
struct Bandwidth {
    /// Stream → (incoming bytes at the last sample, over the threshold).
    last: std::collections::HashMap<String, (u64, bool)>,
}

impl Bandwidth {
    fn sample(
        &mut self,
        streams: Vec<(String, u64)>,
        every: std::time::Duration,
        threshold_kbps: u64,
    ) -> Vec<caudal_core::ServerEvent> {
        let mut out = Vec::new();
        let mut next = std::collections::HashMap::with_capacity(streams.len());
        for (stream, bytes) in streams {
            let (prev, mut over) = self.last.get(&stream).copied().unwrap_or((bytes, false));
            // A republish under the same name starts its count again.
            let delta = if bytes >= prev { bytes - prev } else { bytes };
            let kbps = delta * 8 / every.as_millis().max(1) as u64;
            if kbps > threshold_kbps && !over {
                out.push(caudal_core::ServerEvent::StreamBandwidth { stream: stream.clone(), kbps, threshold_kbps });
            }
            over = kbps > threshold_kbps;
            next.insert(stream, (bytes, over));
        }
        self.last = next;
        out
    }
}

/// Applies `[hooks]`: aborts the previous forwarder (if any) and starts a
/// new one when webhooks are configured.
fn apply_hooks(
    registry: &Arc<Registry>,
    task: &Mutex<Option<tokio::task::JoinHandle<()>>>,
    section: &config::HooksSection,
) {
    if let Some(old) = task.lock().take() {
        old.abort();
    }
    if let Some(hooks) = section.to_hooks_config().expect("validated") {
        *task.lock() = Some(spawn_hooks(registry, caudal_auth::Hooks::new(Some(hooks)), section.bandwidth_kbps));
    }
}

/// Reports every failover switch as a `failover.switched` event.
fn spawn_failover_events(registry: &Arc<Registry>, failover: &caudal_failover::FailoverHandle) {
    let mut switches = failover.subscribe_switches();
    let registry = registry.clone();
    tokio::spawn(async move {
        loop {
            match switches.recv().await {
                Ok(ev) => registry.notify(caudal_core::ServerEvent::FailoverSwitched {
                    stream: ev.stream,
                    from: ev.from,
                    to: ev.to,
                    reason: ev.reason,
                }),
                Err(tokio::sync::broadcast::error::RecvError::Lagged(n)) => {
                    tracing::warn!(missed = n, "failover events lagged");
                }
                Err(_) => return,
            }
        }
    });
}

/// The RTMP listener task, restarted whole when `[rtmp]`'s `bind`, `app` or
/// `play` changes. The compare key is `RtmpSection::listener_changed` on the
/// last-applied `Config` (see `Supervisor::reload`; `[[rtmp.pull]]` reloads
/// on its own), so there's nothing to keep here beyond the task itself.
struct RtmpListener {
    task: tokio::task::JoinHandle<()>,
}

fn spawn_rtmp(
    registry: Arc<Registry>,
    buffer: caudal_core::BufferConfig,
    section: &config::RtmpSection,
    tls: &config::TlsSection,
) -> RtmpListener {
    let cfg = caudal_rtmp::RtmpConfig { bind: section.bind, app: section.app.clone(), buffer, play: section.play };
    let rtmps = section.tls_source(tls).expect("validated");
    tracing::info!(bind = %cfg.bind, app = %cfg.app, play = cfg.play, tls_bind = ?rtmps.as_ref().map(|(b, _)| b), "starting rtmp listener");
    let task = tokio::spawn(async move {
        let plain = caudal_rtmp::serve(cfg.clone(), registry.clone());
        let result = match rtmps {
            None => plain.await,
            Some((bind, source)) => {
                let secure = async {
                    let acceptor = caudal_tls::tls_acceptor(&source)
                        .await
                        .map_err(|e| std::io::Error::new(e.kind(), format!("rtmps tls: {e}")))?;
                    caudal_rtmp::serve_tls(caudal_rtmp::RtmpConfig { bind, ..cfg }, acceptor, registry).await
                };
                tokio::try_join!(plain, secure).map(|_| ())
            }
        };
        match result {
            Ok(()) => tracing::info!("rtmp listener stopped"),
            Err(e) => tracing::error!(error = %e, "rtmp listener failed"),
        }
    });
    RtmpListener { task }
}

/// The `[srt]` core (bind, latency, passphrase) that decides whether the
/// SRT *listener* needs restarting; `[[srt.push]]` is a separate subsystem
/// (`caudal_srt::PushHandle`) and never part of this key.
type SrtCoreKey = (SocketAddr, u32, Option<String>);

fn srt_core_key(s: &config::SrtSection) -> SrtCoreKey {
    (s.bind, s.latency_ms, s.passphrase.clone())
}

struct SrtListener {
    key: SrtCoreKey,
    task: tokio::task::JoinHandle<()>,
}

fn spawn_srt(registry: Arc<Registry>, buffer: caudal_core::BufferConfig, section: &config::SrtSection) -> SrtListener {
    let cfg = caudal_srt::SrtConfig {
        bind: section.bind,
        latency_ms: section.latency_ms,
        passphrase: section.passphrase.clone(),
        buffer,
    };
    tracing::info!(bind = %cfg.bind, "starting srt listener");
    let task = tokio::spawn(async move {
        match caudal_srt::serve(cfg, registry).await {
            Ok(()) => tracing::info!("srt listener stopped"),
            Err(e) => tracing::error!(error = %e, "srt listener failed"),
        }
    });
    SrtListener { key: srt_core_key(section), task }
}

/// The `[rtsp]` core (server bind, RTSPS, UDP range) that decides whether
/// the RTSP *server* task needs restarting; `[[rtsp.pull]]` is a separate
/// subsystem (`caudal_rtsp::PullHandle`) and never part of this key.
type RtspCoreKey = (Option<SocketAddr>, (u16, u16), Option<SocketAddr>, Option<PathBuf>, Option<PathBuf>);

fn rtsp_core_key(s: &config::RtspSection) -> RtspCoreKey {
    (s.bind, s.udp_port_range, s.tls_bind, s.tls_cert.clone(), s.tls_key.clone())
}

struct RtspListener {
    key: RtspCoreKey,
    /// `None` when `[rtsp].bind` is unset: nothing to serve.
    task: Option<tokio::task::JoinHandle<()>>,
}

fn spawn_rtsp(
    registry: Arc<Registry>,
    buffer: caudal_core::BufferConfig,
    section: &config::RtspSection,
) -> RtspListener {
    let key = rtsp_core_key(section);
    let task = section.bind.map(|bind| {
        let cfg = caudal_rtsp::RtspConfig {
            bind: Some(bind),
            buffer,
            tls: section.to_tls_config().expect("validated"),
            udp_port_range: section.udp_port_range,
            session_timeout: caudal_rtsp::DEFAULT_SESSION_TIMEOUT,
        };
        tracing::info!(%bind, "starting rtsp server");
        tokio::spawn(async move {
            match caudal_rtsp::serve(cfg, registry).await {
                Ok(()) => tracing::info!("rtsp server stopped"),
                Err(e) => tracing::error!(error = %e, "rtsp server failed"),
            }
        })
    });
    RtspListener { key, task }
}

/// What a reload changed. Serialized as the `POST /api/v1/config/reload`
/// response body.
#[derive(Debug, Default, Clone, serde::Serialize)]
pub struct ReloadReport {
    /// Sections applied live, no listener touched.
    pub applied: Vec<String>,
    /// Listeners restarted (bind or another core field changed); their own
    /// connections are unaffected, only new ones briefly wait to connect.
    pub restarted: Vec<String>,
    /// Sections that changed but need a full process restart to take
    /// effect, e.g. `[server]`'s `http_bind`. Never silently ignored.
    pub requires_restart: Vec<String>,
}

/// Every running subsystem plus the bookkeeping a reload needs. Built once
/// by [`Supervisor::start`]; `crate::main::run` keeps it alive for the
/// process's lifetime and wires `POST /api/v1/config/reload` / SIGHUP to
/// [`Supervisor::reload`].
pub struct Supervisor {
    registry: Arc<Registry>,
    /// `[buffer]` is not hot (see module docs); captured once so a reload
    /// spawning a new restream/channel/pull/push/transcode task uses the
    /// same buffer sizing as everything already running.
    buffer: caudal_core::BufferConfig,
    /// `[server] trusted_proxies`, parsed once at startup. `[server]` is a
    /// `requires_restart` section (see module docs), so this never changes
    /// without a full restart either, even though `caudal-channel`'s
    /// `reload` runs independently of it.
    trusted_proxies: Vec<caudal_core::Cidr>,

    rtmp: Mutex<RtmpListener>,
    srt_listen: Mutex<SrtListener>,
    rtsp_listen: Mutex<RtspListener>,

    channel: caudal_channel::ChannelHandle,
    failover: caudal_failover::FailoverHandle,
    /// Owns the target lists of `[[restream]]`, `[[srt.push]]`,
    /// `[[multicast]]`/`[[udp.push]]` and `[[webrtc.push]]`, plus `[[push.auto]]`'s expansions.
    auto_push: crate::auto_push::AutoPush,
    srt_pull: caudal_srt::PullHandle,
    udp_pull: caudal_udp::UdpPullHandle,
    http_pull: caudal_http_pull::HttpPullHandle,
    rtmp_pull: caudal_rtmp::RtmpPullHandle,
    hls_pull: caudal_hls_pull::HlsPullHandle,
    rtsp_pull: caudal_rtsp::PullHandle,
    omt: Arc<crate::omt::OmtRuntime>,
    transcode: caudal_transcode::TranscodeHandle,
    hooks_task: Mutex<Option<tokio::task::JoinHandle<()>>>,
    /// `[[access]]` / `[access]`. Created once (even empty); reloaded in
    /// place (see `apply_access`), never replaced, so `/metrics`' denial
    /// counters survive a reload.
    access: Arc<caudal_access::Checker>,
    /// `[cluster]`'s secret, fixed at startup (`[cluster]` needs a restart).
    cluster: Option<caudal_cluster::Secret>,
    /// `[auth.hook]` and `[auth.rewrite]` counters; one set for the
    /// process, so `/metrics` survives reloads of `[auth]`.
    hook_stats: HookStats,
    /// `on_demand = true` pulls and `[auth.source]`.
    on_demand: Arc<crate::on_demand::OnDemand>,

    /// The last config a reload was applied against (or the startup
    /// config); also the mutex that serializes concurrent reloads (SIGHUP
    /// racing the API).
    current: Mutex<Config>,
}

/// What `main::run` gets back from starting every subsystem: the
/// supervisor (for reload) plus the routers it must merge into the app,
/// which it doesn't otherwise need to know the shape of.
pub struct Started {
    pub supervisor: Arc<Supervisor>,
    pub restream_router: axum::Router,
    pub multicast_router: axum::Router,
    /// For `/metrics` (`caudal_multicast_*`).
    pub multicast: caudal_multicast::MulticastHandle,
    pub channel_router: axum::Router,
    pub failover_router: axum::Router,
    /// For forwarding switch events to health webhooks.
    pub failover: caudal_failover::FailoverHandle,
    /// For `main::run` to hand to `api::AppState::set_access`, so
    /// `/metrics` can render `caudal_access_denied_total`.
    pub access: Arc<caudal_access::Checker>,
    /// For `/metrics` (`caudal_auth_hook_*`, `caudal_rewrite_hook_*`).
    pub hook_stats: HookStats,
    /// For `api::AppState::set_omt`: `/api/v1/omt/sources`, the `omt`
    /// fields of `/api/v1/streams/{name}` and `caudal_omt_*`.
    pub omt: Arc<crate::omt::OmtRuntime>,
    /// For `api::AppState::set_on_demand`: `caudal_on_demand_*` and
    /// `caudal_source_hook_*`.
    pub on_demand: Arc<crate::on_demand::OnDemand>,
}

impl Supervisor {
    /// Starts every reloadable subsystem (RTMP, SRT, RTSP, OMT, restream,
    /// channels, failover, transcode, auth, hooks) from `cfg`. WebRTC, MoQ, HLS,
    /// recording, TLS and the HTTP listener are started by `main::run`
    /// itself: they're wired once into the app `Router` and are not part
    /// of the hot-reload surface (see module docs).
    pub fn start(cfg: &Config, registry: Arc<Registry>) -> Started {
        let buffer = cfg.buffer.to_buffer_config();
        let trusted_proxies = cfg.server.trusted_proxy_cidrs().expect("validated");

        let access = cfg.access.to_access_config().expect("validated").checker().expect("validated");
        let cluster = cfg.cluster.as_ref().map(|c| c.secret().expect("validated"));
        let hook_stats = HookStats::default();
        let on_demand = crate::on_demand::OnDemand::install(&registry, buffer);
        on_demand.configure(cfg.on_demand_entries());
        apply_auth(&registry, &access, &cluster, &hook_stats, &on_demand, &cfg.auth);
        let hooks_task = Mutex::new(None);
        apply_hooks(&registry, &hooks_task, &cfg.hooks);

        let rtmp = Mutex::new(spawn_rtmp(registry.clone(), buffer, &cfg.rtmp, &cfg.tls));
        let srt_listen = Mutex::new(spawn_srt(registry.clone(), buffer, &cfg.srt));
        let srt_push = caudal_srt::start_pushes(registry.clone(), cfg.srt.push_targets());
        let srt_pull = caudal_srt::start_pulls(registry.clone(), buffer, cfg.srt.pull_targets());
        let udp_pull = caudal_udp::start_pulls(registry.clone(), buffer, cfg.udp.pull_targets());
        let http_pull = caudal_http_pull::start_pulls(registry.clone(), buffer, cfg.http.pull_targets());
        let rtmp_pull = caudal_rtmp::start_pulls(registry.clone(), buffer, cfg.rtmp.pull_targets());
        let hls_pull = caudal_hls_pull::start_pulls(registry.clone(), buffer, cfg.hls.pull_targets());
        let rtsp_listen = Mutex::new(spawn_rtsp(registry.clone(), buffer, &cfg.rtsp));
        let rtsp_pull = caudal_rtsp::start_pulls(registry.clone(), buffer, cfg.rtsp.pull_targets());
        let omt = crate::omt::OmtRuntime::start(cfg, registry.clone(), buffer);

        let transcode = caudal_transcode::start(registry.clone(), cfg.transcode_runtime_config(buffer))
            .expect("validated transcode config");

        let restream = caudal_restream::start(
            registry.clone(),
            caudal_restream::RestreamConfig { targets: cfg.restream_targets() },
        );
        let restream_router = caudal_restream::router(restream.clone());

        let multicast = caudal_multicast::start(registry.clone(), cfg.multicast_targets().expect("validated"));
        let multicast_router = caudal_multicast::router(multicast.clone());

        // From here on the four push engines get their target lists only
        // through `auto_push` (static entries + live `[[push.auto]]` matches).
        let auto_push = crate::auto_push::AutoPush::start(
            registry.clone(),
            crate::auto_push::PushSet::from_config(cfg),
            restream.clone(),
            srt_push,
            multicast.clone(),
            caudal_webrtc::start_pushes(registry.clone(), cfg.webrtc.push_targets()),
        );

        let channel = caudal_channel::start(
            registry.clone(),
            caudal_channel::ChannelConfig {
                channels: cfg.channels(),
                buffer,
                trusted_proxies: trusted_proxies.clone(),
            },
        );
        let channel_router = caudal_channel::router(channel.clone());

        let failover = caudal_failover::start(
            registry.clone(),
            caudal_failover::FailoverConfig {
                entries: cfg.failovers().expect("validated"),
                buffer,
                trusted_proxies: trusted_proxies.clone(),
            },
        );
        let failover_router = caudal_failover::router(failover.clone());
        spawn_failover_events(&registry, &failover);

        let supervisor = Arc::new(Supervisor {
            registry,
            buffer,
            trusted_proxies,
            rtmp,
            srt_listen,
            rtsp_listen,
            channel,
            failover: failover.clone(),
            auto_push,
            srt_pull,
            udp_pull,
            http_pull,
            rtmp_pull,
            hls_pull,
            rtsp_pull,
            omt: omt.clone(),
            transcode,
            hooks_task,
            access: access.clone(),
            cluster,
            hook_stats: hook_stats.clone(),
            on_demand: on_demand.clone(),
            current: Mutex::new(cfg.clone()),
        });
        Started {
            supervisor,
            restream_router,
            multicast_router,
            multicast,
            channel_router,
            failover_router,
            failover,
            access,
            hook_stats,
            omt,
            on_demand,
        }
    }

    /// Validates `new_cfg`, then applies the smallest correct action per
    /// changed section. On an invalid config, nothing changes and the
    /// error is returned (the caller decides how to report it: 400 for
    /// the API, a log line for SIGHUP).
    /// The config currently applied (the startup one, or the last reload).
    pub fn current_config(&self) -> Config {
        self.current.lock().clone()
    }

    /// The on-demand pulls (`GET /api/v1/pulls` states).
    pub fn on_demand(&self) -> &Arc<crate::on_demand::OnDemand> {
        &self.on_demand
    }

    /// The OMT pulls and outputs (`GET /api/v1/omt/outputs` status).
    pub fn omt(&self) -> &Arc<crate::omt::OmtRuntime> {
        &self.omt
    }

    /// `[[push.auto]]` rules with the pushes each runs now.
    pub fn auto_pushes(&self) -> Vec<crate::auto_push::RuleJson> {
        self.auto_push.rules()
    }

    /// Overrides `[[push.auto]]` rule `index`'s `enabled` at runtime;
    /// `false` when there is no such rule.
    pub fn set_auto_push_enabled(&self, index: usize, enabled: bool) -> bool {
        self.auto_push.set_enabled(index, enabled)
    }

    pub fn reload(&self, new_cfg: Config) -> Result<ReloadReport, String> {
        new_cfg.validate()?;

        // Serializes concurrent reloads (SIGHUP racing the API): the whole
        // apply happens while `current` is locked.
        let mut current = self.current.lock();
        let old = current.clone();
        let mut report = ReloadReport::default();

        // [[restream]], [[srt.push]], [[multicast]], [[udp.push]],
        // [[webrtc.push]] and [[push.auto]] all reach their engines through `auto_push`, which
        // diffs by target: unchanged pushes keep running.
        let push_sections = [
            ("restream", old.restream != new_cfg.restream),
            ("srt.push", old.srt.push != new_cfg.srt.push),
            ("multicast", old.multicast != new_cfg.multicast),
            ("udp.push", old.udp.push != new_cfg.udp.push),
            ("webrtc.push", old.webrtc.push != new_cfg.webrtc.push),
            ("push.auto", old.push != new_cfg.push),
        ];
        if push_sections.iter().any(|(_, changed)| *changed) {
            self.auto_push.configure(crate::auto_push::PushSet::from_config(&new_cfg));
            report.applied.extend(push_sections.iter().filter(|(_, c)| *c).map(|(n, _)| n.to_string()));
        }
        if old.channel != new_cfg.channel {
            self.channel.reload(caudal_channel::ChannelConfig {
                channels: new_cfg.channels(),
                buffer: self.buffer,
                trusted_proxies: self.trusted_proxies.clone(),
            });
            report.applied.push("channel".into());
        }
        if old.failover != new_cfg.failover {
            self.failover.reload(caudal_failover::FailoverConfig {
                entries: new_cfg.failovers().expect("validated"),
                buffer: self.buffer,
                trusted_proxies: self.trusted_proxies.clone(),
            });
            report.applied.push("failover".into());
        }
        if old.udp.pull != new_cfg.udp.pull {
            self.udp_pull.reload(&self.registry, new_cfg.udp.pull_targets());
            report.applied.push("udp.pull".into());
        }
        if old.http.pull != new_cfg.http.pull {
            self.http_pull.reload(&self.registry, new_cfg.http.pull_targets());
            report.applied.push("http.pull".into());
        }
        if old.rtmp.pull != new_cfg.rtmp.pull {
            self.rtmp_pull.reload(&self.registry, new_cfg.rtmp.pull_targets());
            report.applied.push("rtmp.pull".into());
        }
        if old.hls.pull != new_cfg.hls.pull {
            self.hls_pull.reload(&self.registry, new_cfg.hls.pull_targets());
            report.applied.push("hls.pull".into());
        }
        if old.srt.pull != new_cfg.srt.pull {
            self.srt_pull.reload(&self.registry, new_cfg.srt.pull_targets());
            report.applied.push("srt.pull".into());
        }
        if old.rtsp.pull != new_cfg.rtsp.pull {
            self.rtsp_pull.reload(&self.registry, self.buffer, new_cfg.rtsp.pull_targets());
            report.applied.push("rtsp.pull".into());
        }
        let pulls_changed = old.udp.pull != new_cfg.udp.pull
            || old.http.pull != new_cfg.http.pull
            || old.rtmp.pull != new_cfg.rtmp.pull
            || old.hls.pull != new_cfg.hls.pull
            || old.srt.pull != new_cfg.srt.pull
            || old.rtsp.pull != new_cfg.rtsp.pull;
        if pulls_changed {
            self.on_demand.configure(new_cfg.on_demand_entries());
        }
        let omt = self.omt.reload(&old, &new_cfg);
        report.applied.extend(omt.applied.into_iter().map(String::from));
        report.requires_restart.extend(omt.requires_restart.into_iter().map(String::from));
        if old.transcode != new_cfg.transcode {
            match self.transcode.reload(new_cfg.transcode_runtime_config(self.buffer)) {
                Ok(()) => report.applied.push("transcode".into()),
                // Unreachable in practice: `new_cfg.validate()` above
                // already ran the same check. Kept as a safety net, never
                // silently dropped.
                Err(e) => {
                    tracing::error!(error = %e, "transcode reload rejected after passing validation");
                    report.requires_restart.push("transcode".into());
                }
            }
        }
        if old.auth != new_cfg.auth {
            apply_auth(&self.registry, &self.access, &self.cluster, &self.hook_stats, &self.on_demand, &new_cfg.auth);
            report.applied.push("auth".into());
        }
        if old.access != new_cfg.access {
            match apply_access(&self.access, &new_cfg.access) {
                Ok(()) => report.applied.push("access".into()),
                // Unreachable in practice: `new_cfg.validate()` above
                // already ran the same check. Kept as a safety net (same
                // pattern as `transcode`'s reload arm above), never
                // silently dropped.
                Err(e) => {
                    tracing::error!(error = %e, "access reload rejected after passing validation");
                    report.requires_restart.push("access".into());
                }
            }
        }
        // A new `[hooks]` forwarder subscribes before `config.reloaded` is
        // sent below, so the reload that turned the event on reports it.
        if old.hooks != new_cfg.hooks {
            apply_hooks(&self.registry, &self.hooks_task, &new_cfg.hooks);
            report.applied.push("hooks".into());
        }

        if old.rtmp.listener_changed(&new_cfg.rtmp) {
            tracing::info!(
                old_bind = %old.rtmp.bind, new_bind = %new_cfg.rtmp.bind,
                old_app = %old.rtmp.app, new_app = %new_cfg.rtmp.app,
                "[rtmp] changed: restarting the rtmp listener",
            );
            let mut l = self.rtmp.lock();
            l.task.abort();
            *l = spawn_rtmp(self.registry.clone(), self.buffer, &new_cfg.rtmp, &new_cfg.tls);
            report.restarted.push("rtmp".into());
        }
        let new_srt_core = srt_core_key(&new_cfg.srt);
        if self.srt_listen.lock().key != new_srt_core {
            tracing::info!(
                old_bind = %old.srt.bind, new_bind = %new_cfg.srt.bind,
                "[srt] changed: restarting the srt listener",
            );
            let mut l = self.srt_listen.lock();
            l.task.abort();
            *l = spawn_srt(self.registry.clone(), self.buffer, &new_cfg.srt);
            report.restarted.push("srt".into());
        }
        let new_rtsp_core = rtsp_core_key(&new_cfg.rtsp);
        if self.rtsp_listen.lock().key != new_rtsp_core {
            tracing::info!(
                old_bind = ?old.rtsp.bind, new_bind = ?new_cfg.rtsp.bind,
                "[rtsp] changed: restarting the rtsp server",
            );
            let mut l = self.rtsp_listen.lock();
            if let Some(task) = l.task.take() {
                task.abort();
            }
            *l = spawn_rtsp(self.registry.clone(), self.buffer, &new_cfg.rtsp);
            report.restarted.push("rtsp".into());
        }

        // Wired once into the app `Router` at startup: applying these
        // without a full process restart is out of scope (module docs).
        // Reported, never silently ignored.
        if old.server != new_cfg.server {
            report.requires_restart.push("server".into());
        }
        if old.tls != new_cfg.tls {
            report.requires_restart.push("tls".into());
        }
        if old.webrtc.listener_changed(&new_cfg.webrtc) {
            report.requires_restart.push("webrtc".into());
        }
        if old.moq != new_cfg.moq {
            report.requires_restart.push("moq".into());
        }
        if old.hls.output() != new_cfg.hls.output() {
            report.requires_restart.push("hls".into());
        }
        if old.record != new_cfg.record {
            report.requires_restart.push("record".into());
        }
        if old.buffer != new_cfg.buffer {
            report.requires_restart.push("buffer".into());
        }
        // Admin login and health alerts are built once at startup (sessions,
        // the gate middleware, the watcher task); a change needs a restart.
        if old.admin != new_cfg.admin {
            report.requires_restart.push("admin".into());
        }
        if old.health != new_cfg.health {
            report.requires_restart.push("health".into());
        }
        // Captions load a model and wire into the LL-HLS router at startup.
        if old.captions != new_cfg.captions {
            report.requires_restart.push("captions".into());
        }
        if old.cluster != new_cfg.cluster {
            report.requires_restart.push("cluster".into());
        }

        *current = new_cfg;
        self.registry.notify(caudal_core::ServerEvent::ConfigReloaded {
            applied: report.applied.clone(),
            restarted: report.restarted.clone(),
            requires_restart: report.requires_restart.clone(),
        });
        Ok(report)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use caudal_core::{Access, Denied, Gate};

    /// `[auth.hook]` runs last: a network-rule denial never reaches it, a
    /// bad token never reaches it, and it can still refuse a valid token.
    #[tokio::test]
    async fn auth_hook_runs_after_access_rules_and_tokens() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        let calls = Arc::new(AtomicUsize::new(0));
        let app = {
            let calls = calls.clone();
            axum::Router::new().route(
                "/gate",
                axum::routing::post(move || {
                    calls.fetch_add(1, Ordering::SeqCst);
                    async { axum::http::StatusCode::FORBIDDEN }
                }),
            )
        };
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}/gate", listener.local_addr().unwrap());
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });

        let secret = "0123456789abcdef0123456789abcdef";
        let auth = caudal_auth::AuthConfig {
            keys: Some(caudal_auth::KeySource::Secret(secret.into())),
            publish: true,
            play: false,
            ..Default::default()
        };
        let access = caudal_access::AccessConfig {
            rules: vec![caudal_access::Rule {
                streams: vec!["blocked".into()],
                play_allow: vec![],
                play_deny: vec![],
                publish_allow: vec![],
                publish_deny: vec![caudal_access::Entry::parse("0.0.0.0/0").unwrap()],
            }],
            geoip_db: None,
        }
        .checker()
        .unwrap();
        let hook = caudal_auth::GateHook::new(
            caudal_auth::GateHookConfig {
                url,
                secret: "whsec_MfKQ9r8GKYqrTwjUPD8ILPZIo2LaLaSw".into(),
                timeout: std::time::Duration::from_millis(500),
                on_error: caudal_auth::OnError::Deny,
                reply: caudal_auth::ReplyMode::Status,
                publish: true,
                play: false,
                allow_cache: std::time::Duration::from_secs(30),
                deny_cache: std::time::Duration::from_secs(5),
            },
            Arc::default(),
        )
        .unwrap();
        let gate = CombinedGate {
            auth: caudal_auth::Authorizer::new(auth),
            access,
            cluster: None,
            hook: Some(Arc::new(hook)),
        };
        let ip = Some("198.51.100.4".parse().unwrap());
        assert!(gate.check(Access::Publish, "blocked", None, ip).await.is_err());
        assert_eq!(gate.check(Access::Publish, "cam", None, ip).await, Err(Denied::Missing));
        assert_eq!(calls.load(Ordering::SeqCst), 0, "access rules and the token check come first");

        let exp = jsonwebtoken::get_current_timestamp() + 60;
        let token = jsonwebtoken::encode(
            &jsonwebtoken::Header::default(),
            &serde_json::json!({"sub": "cam", "act": "publish", "exp": exp}),
            &jsonwebtoken::EncodingKey::from_secret(secret.as_bytes()).unwrap(),
        )
        .unwrap();
        assert!(matches!(gate.check(Access::Publish, "cam", Some(&token), ip).await, Err(Denied::Refused(_))));
        assert_eq!(calls.load(Ordering::SeqCst), 1, "a valid token still goes to the hook");
        assert_eq!(gate.check(Access::Play, "cam", None, ip).await, Ok(()), "play is not guarded here");
    }

    /// A handler moved over from MistServer answers `200 true` / `200
    /// false`. With `reply = "mistserver"` the registry lets the `true`s
    /// publish and play and refuses the `false`s (and the empty answers).
    #[tokio::test]
    async fn a_mistserver_style_hook_allows_and_denies_through_the_registry() {
        let app = axum::Router::new().route(
            "/gate",
            axum::routing::post(|body: axum::body::Bytes| async move {
                let v: serde_json::Value = serde_json::from_slice(&body).unwrap();
                match v["data"]["stream"].as_str().unwrap() {
                    "open" => "true\n",
                    "empty" => "",
                    _ => "false",
                }
            }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}/gate", listener.local_addr().unwrap());
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });

        let hook = caudal_auth::GateHook::new(
            caudal_auth::GateHookConfig {
                url,
                secret: "whsec_MfKQ9r8GKYqrTwjUPD8ILPZIo2LaLaSw".into(),
                timeout: std::time::Duration::from_millis(500),
                on_error: caudal_auth::OnError::Allow,
                reply: caudal_auth::ReplyMode::MistServer,
                publish: true,
                play: true,
                allow_cache: std::time::Duration::from_secs(30),
                deny_cache: std::time::Duration::from_secs(5),
            },
            Arc::default(),
        )
        .unwrap();
        let gate = CombinedGate {
            auth: caudal_auth::Authorizer::new(caudal_auth::AuthConfig {
                keys: None,
                publish: false,
                play: false,
                ..Default::default()
            }),
            access: caudal_access::AccessConfig { rules: Vec::new(), geoip_db: None }.checker().unwrap(),
            cluster: None,
            hook: Some(Arc::new(hook)),
        };
        let reg = caudal_core::Registry::new();
        reg.set_gate(Arc::new(gate));
        let ip = Some("198.51.100.4".parse().unwrap());
        for (access, protocol) in [(Access::Publish, "rtmp"), (Access::Play, "hls")] {
            assert_eq!(reg.resolve(access, protocol, "open", None, ip).await, Ok("open".into()), "{access:?}");
            for denied in ["closed", "empty"] {
                assert!(
                    matches!(reg.resolve(access, protocol, denied, None, ip).await, Err(Denied::Refused(_))),
                    "{access:?} {denied}"
                );
            }
        }
    }

    #[test]
    fn bandwidth_fires_once_per_crossing() {
        let every = std::time::Duration::from_secs(5);
        let mut b = Bandwidth::default();
        let s = |bytes: u64| vec![("cam".to_owned(), bytes)];
        // 1000 kbps over 5 s = 625_000 bytes.
        assert!(b.sample(s(0), every, 1000).is_empty(), "first sample is the baseline");
        assert!(b.sample(s(600_000), every, 1000).is_empty(), "960 kbps: under");
        let ev = b.sample(s(600_000 + 1_250_000), every, 1000);
        assert_eq!(
            ev,
            vec![caudal_core::ServerEvent::StreamBandwidth { stream: "cam".into(), kbps: 2000, threshold_kbps: 1000 }]
        );
        assert!(b.sample(s(1_850_000 + 1_250_000), every, 1000).is_empty(), "still over: no repeat");
        assert!(b.sample(s(3_100_000), every, 1000).is_empty(), "back under re-arms");
        assert_eq!(b.sample(s(3_100_000 + 1_250_000), every, 1000).len(), 1);
    }

    #[tokio::test]
    async fn cluster_tokens_may_play_past_auth() {
        let cluster = caudal_cluster::Secret::new("the-cluster-secret").unwrap();
        let auth = caudal_auth::AuthConfig {
            keys: Some(caudal_auth::KeySource::Secret("0123456789abcdef0123456789abcdef".into())),
            publish: true,
            play: true,
            ..Default::default()
        };
        let access = caudal_access::AccessConfig { rules: Vec::new(), geoip_db: None }.checker().unwrap();
        let gate = CombinedGate {
            auth: caudal_auth::Authorizer::new(auth),
            access,
            cluster: Some(cluster.clone()),
            hook: None,
        };

        let node = cluster.mint("edge-1");
        assert_eq!(gate.check(Access::Play, "cam", Some(&node), None).await, Ok(()));
        // Only play: a node token never publishes.
        assert!(gate.check(Access::Publish, "cam", Some(&node), None).await.is_err());
        let other = caudal_cluster::Secret::new("some-other-secret!").unwrap().mint("edge-1");
        assert!(matches!(gate.check(Access::Play, "cam", Some(&other), None).await, Err(Denied::Refused(_))));
        assert_eq!(gate.check(Access::Play, "cam", None, None).await, Err(Denied::Missing));
    }

    /// Through `Registry::resolve` with the real gate, from a TOML
    /// `[auth]`: a key stands in for the token but not for
    /// `[[access.rules]]`; an `ipa` token plays only from its address.
    #[tokio::test]
    async fn stream_keys_and_ipa_through_resolve() {
        let secret = "0123456789abcdef0123456789abcdef";
        let cfg: Config = toml::from_str(&format!(
            "[auth]\nsecret = \"{secret}\"\npublish = true\nplay = true\n\
             [[auth.stream_keys]]\nkey = \"sk_cam_000111222333\"\nstream = \"cam\"\n\
             [[access.rules]]\nstreams = [\"cam\"]\npublish_deny = [\"192.0.2.0/24\"]\n"
        ))
        .unwrap();
        cfg.validate().unwrap();
        let registry = caudal_core::Registry::new();
        let access = cfg.access.to_access_config().unwrap().checker().unwrap();
        let on_demand = crate::on_demand::OnDemand::install(&registry, cfg.buffer.to_buffer_config());
        apply_auth(&registry, &access, &None, &HookStats::default(), &on_demand, &cfg.auth);

        let ok_ip = "198.51.100.4".parse().ok();
        let blocked_ip = "192.0.2.9".parse().ok();
        let key = "sk_cam_000111222333";
        assert_eq!(registry.resolve(Access::Publish, "rtmp", key, None, ok_ip).await, Ok("cam".into()));
        assert!(matches!(
            registry.resolve(Access::Publish, "rtmp", key, None, blocked_ip).await,
            Err(Denied::Refused(_))
        ));
        assert_eq!(registry.resolve(Access::Publish, "rtmp", "cam", None, ok_ip).await, Err(Denied::Missing));
        assert_eq!(
            registry.resolve(Access::Publish, "rtmp", "sk_cam_000111222334", None, ok_ip).await,
            Err(Denied::Missing),
            "a wrong key is a name like any other"
        );

        let exp = jsonwebtoken::get_current_timestamp() + 600;
        let ipa = jsonwebtoken::encode(
            &jsonwebtoken::Header::default(),
            &serde_json::json!({ "sub": "cam", "act": "play", "exp": exp, "ipa": "198.51.100.0/24" }),
            &jsonwebtoken::EncodingKey::from_secret(secret.as_bytes()).unwrap(),
        )
        .unwrap();
        assert_eq!(registry.resolve(Access::Play, "hls", "cam", Some(&ipa), ok_ip).await, Ok("cam".into()));
        let elsewhere = "203.0.113.1".parse().ok();
        assert!(matches!(
            registry.resolve(Access::Play, "hls", "cam", Some(&ipa), elsewhere).await,
            Err(Denied::Refused(_))
        ));
        assert!(matches!(
            registry.resolve(Access::Play, "moq", "cam", Some(&ipa), None).await,
            Err(Denied::Refused(_))
        ));
    }
}
