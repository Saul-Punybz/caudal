//! Hot config reload: `POST /api/v1/config/reload` and, on Unix, SIGHUP.
//! Both re-read the TOML file the process was started with, validate it
//! (an invalid file is rejected and the running config keeps going — see
//! `config::load`), and hand it to [`crate::subsystems::Supervisor::reload`]
//! to apply the smallest correct change per section.

use std::path::PathBuf;
use std::sync::Arc;

use axum::extract::{Path, Query, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use axum::routing::{delete, get, post};
use axum::{Json, Router};
use serde::{Deserialize, Serialize};

use crate::config_edit::{self, EditError, Kind};

use crate::subsystems::{ReloadReport, Supervisor};

/// State for the reload route: the supervisor to apply changes to, and the
/// config file path to re-read on `POST` or SIGHUP.
#[derive(Clone)]
pub struct ReloadState {
    pub supervisor: Arc<Supervisor>,
    /// `None` when the process started with no `--config` and no default
    /// `caudal.toml` on disk: there is nothing to re-read, so a reload is
    /// refused rather than silently reapplying built-in defaults.
    pub config_path: Option<PathBuf>,
    /// One config edit at a time: read, change, validate, write, apply.
    pub edits: Arc<tokio::sync::Mutex<()>>,
}

#[derive(Debug, Serialize)]
struct ReloadResponse {
    applied: Vec<String>,
    restarted: Vec<String>,
    requires_restart: Vec<String>,
}

impl From<ReloadReport> for ReloadResponse {
    fn from(r: ReloadReport) -> Self {
        Self { applied: r.applied, restarted: r.restarted, requires_restart: r.requires_restart }
    }
}

/// Re-reads and validates the config file, then applies it. Shared by the
/// API and SIGHUP so the two paths can never drift apart.
fn reload_from_disk(state: &ReloadState) -> Result<ReloadReport, String> {
    let path = state.config_path.as_deref().ok_or("no --config file to reload from")?;
    let cfg = crate::config::load(path)?;
    state.supervisor.reload(cfg)
}

async fn reload_config(State(state): State<ReloadState>) -> Response {
    match reload_from_disk(&state) {
        Ok(report) => {
            tracing::info!(
                applied = ?report.applied,
                restarted = ?report.restarted,
                requires_restart = ?report.requires_restart,
                "config reloaded over the api",
            );
            (StatusCode::OK, Json(ReloadResponse::from(report))).into_response()
        }
        Err(e) => {
            tracing::warn!(error = %e, "config reload rejected; the running config is unchanged");
            (StatusCode::BAD_REQUEST, Json(serde_json::json!({ "error": e }))).into_response()
        }
    }
}

#[derive(Debug, Deserialize)]
struct EntryBody {
    stream: String,
    #[serde(default)]
    url: Option<String>,
    /// Pulls only: an OMT source by its full name `MACHINE (Name)`, as
    /// `GET /api/v1/omt/sources` lists it (instead of `url`).
    #[serde(default)]
    source: Option<String>,
    /// `whip://` pushes only: the endpoint's bearer token.
    #[serde(default)]
    token: Option<String>,
}

#[derive(Debug, Deserialize)]
struct OmtOutputBody {
    stream: String,
    name: String,
    #[serde(default)]
    quality: Option<crate::config::OmtQuality>,
    #[serde(default)]
    encoder_threads: Option<usize>,
}

#[derive(Debug, Deserialize)]
struct RemoveOmtOutputQuery {
    /// Only the output with this name; absent: every one of the stream.
    name: Option<String>,
}

#[derive(Debug, Deserialize)]
struct RemoveQuery {
    /// Only the entry with this url; absent: every one of the stream.
    url: Option<String>,
}

fn error(status: StatusCode, msg: impl Into<String>) -> Response {
    (status, Json(serde_json::json!({ "error": msg.into() }))).into_response()
}

/// Read the file, apply `edit`, validate, write atomically, reload. The
/// running config and the file only change together, and only when valid.
async fn edit_config(
    state: &ReloadState,
    what: &str,
    edit: impl FnOnce(&str) -> Result<String, EditError>,
) -> Response {
    let Some(path) = state.config_path.clone() else {
        return error(StatusCode::CONFLICT, "the server runs without a --config file; there is nothing to edit");
    };
    let _one_at_a_time = state.edits.lock().await;
    let text = match std::fs::read_to_string(&path) {
        Ok(t) => t,
        Err(e) => return error(StatusCode::INTERNAL_SERVER_ERROR, format!("reading {}: {e}", path.display())),
    };
    let new_text = match edit(&text) {
        Ok(t) => t,
        Err(EditError::Exists) => return error(StatusCode::CONFLICT, "that entry already exists"),
        Err(EditError::NotFound) => return error(StatusCode::NOT_FOUND, "no such entry"),
        Err(EditError::Invalid(e)) => return error(StatusCode::BAD_REQUEST, e),
    };
    let cfg = match config_edit::check(&new_text) {
        Ok(c) => c,
        Err(e) => return error(StatusCode::BAD_REQUEST, e),
    };
    if let Err(e) = config_edit::write_atomic(&path, &new_text) {
        return error(StatusCode::INTERNAL_SERVER_ERROR, format!("writing {}: {e}", path.display()));
    }
    match state.supervisor.reload(cfg) {
        Ok(report) => {
            tracing::info!(what, applied = ?report.applied, "config edited over the api");
            (StatusCode::OK, Json(ReloadResponse::from(report))).into_response()
        }
        // Validated above, so this means the file on disk changed under us
        // between our write and the apply; report it, the file is written.
        Err(e) => error(StatusCode::INTERNAL_SERVER_ERROR, format!("written but not applied: {e}")),
    }
}

fn current(state: &ReloadState) -> crate::config::Config {
    state.supervisor.current_config()
}

/// The configured pulls with their state (on-demand ones: idle, starting,
/// live...), then the pulls `[auth.source]` started.
async fn list_pulls(State(state): State<ReloadState>) -> Json<Vec<crate::on_demand::PullRow>> {
    Json(state.supervisor.on_demand().rows(config_edit::list(&current(&state), &Kind::PULLS)))
}

async fn list_pushes(State(state): State<ReloadState>) -> Json<Vec<config_edit::EntryJson>> {
    let cfg = current(&state);
    let mut rows = config_edit::list(&cfg, &Kind::PUSHES);
    rows.extend(config_edit::list_auto_pushes(&cfg));
    Json(rows)
}

/// One row of `GET /api/v1/stream-keys`. The key itself is never sent.
#[derive(Debug, Serialize)]
struct StreamKeyJson {
    stream: String,
    key: &'static str,
    publish: bool,
    play: bool,
    /// `"config"` (`[[auth.stream_keys]]`) or `"file"` (`stream_keys_file`).
    source: &'static str,
}

/// `GET /api/v1/stream-keys`: which streams have keys and what each key
/// allows, keys masked. Keys are managed in the config or the keys file.
async fn list_stream_keys(State(state): State<ReloadState>) -> Json<Vec<StreamKeyJson>> {
    let auth = current(&state).auth;
    let row = |source| {
        move |k: &crate::config::StreamKeySection| StreamKeyJson {
            stream: k.stream.clone(),
            key: "****",
            publish: k.publish,
            play: k.play,
            source,
        }
    };
    let rows =
        auth.stream_keys.iter().map(row("config")).chain(auth.file_stream_keys.iter().map(row("file"))).collect();
    Json(rows)
}

async fn list_auto_pushes(State(state): State<ReloadState>) -> Json<Vec<crate::auto_push::RuleJson>> {
    Json(state.supervisor.auto_pushes())
}

/// `POST /api/v1/auto-pushes/{index}/enable` or `/disable`: a runtime
/// override of the rule's `enabled`, not written to the file. Kept across
/// reloads that leave the rule unchanged; lost on restart or when the rule
/// is edited. `200` with the rule as `GET` shows it, `404` for no such rule.
async fn toggle_auto_push(State(state): State<ReloadState>, Path((index, action)): Path<(usize, String)>) -> Response {
    let enabled = match action.as_str() {
        "enable" => true,
        "disable" => false,
        _ => return error(StatusCode::NOT_FOUND, "expected /enable or /disable"),
    };
    if !state.supervisor.set_auto_push_enabled(index, enabled) {
        return error(StatusCode::NOT_FOUND, format!("no [[push.auto]] rule {index}"));
    }
    tracing::info!(rule = index, enabled, "auto push rule toggled over the api");
    match state.supervisor.auto_pushes().into_iter().find(|r| r.index == index) {
        Some(rule) => (StatusCode::OK, Json(rule)).into_response(),
        None => error(StatusCode::NOT_FOUND, format!("no [[push.auto]] rule {index}")),
    }
}

/// `POST /api/v1/pulls` `{stream, url}`, or `{stream, source}` for an OMT
/// source by name (`[[omt.pull]] source`).
async fn add_pull(State(state): State<ReloadState>, Json(b): Json<EntryBody>) -> Response {
    match (&b.url, &b.source) {
        (Some(_), Some(_)) => error(StatusCode::BAD_REQUEST, "set either `url` or `source`, not both"),
        (None, None) => {
            error(StatusCode::BAD_REQUEST, "needs `url`, or `source` (an OMT source's full name \"MACHINE (Name)\")")
        }
        (None, Some(source)) => {
            edit_config(&state, "add pull", |t| config_edit::add_omt_source(t, &b.stream, source)).await
        }
        (Some(url), None) => {
            let kind = match Kind::for_pull(url) {
                Ok(k) => k,
                Err(e) => return error(StatusCode::BAD_REQUEST, e),
            };
            edit_config(&state, "add pull", |t| config_edit::add(t, kind, &b.stream, url)).await
        }
    }
}

async fn add_push(State(state): State<ReloadState>, Json(b): Json<EntryBody>) -> Response {
    if b.source.is_some() {
        return error(StatusCode::BAD_REQUEST, "`source` only applies to pulls");
    }
    let Some(url) = b.url.as_deref() else { return error(StatusCode::BAD_REQUEST, "`url` is required") };
    let kind = match Kind::for_push(url) {
        Ok(k) => k,
        Err(e) => return error(StatusCode::BAD_REQUEST, e),
    };
    edit_config(&state, "add push", |t| config_edit::add_with(t, kind, &b.stream, url, b.token.as_deref())).await
}

/// One row of `GET /api/v1/omt/outputs`: the configured output and, once
/// it runs, its live status (the same object as the stream API's
/// `omt.outputs[]`).
#[derive(Debug, Serialize)]
struct OmtOutputRowJson {
    #[serde(flatten)]
    config: config_edit::OmtOutputRow,
    status: Option<crate::api::OmtOutputJson>,
}

async fn list_omt_outputs(State(state): State<ReloadState>) -> Json<Vec<OmtOutputRowJson>> {
    let running = state.supervisor.omt().outputs();
    let rows = config_edit::list_omt_outputs(&current(&state))
        .into_iter()
        .map(|config| OmtOutputRowJson {
            status: running
                .iter()
                .find(|o| o.name == config.name && o.stream == config.stream)
                .map(crate::api::omt_output_json),
            config,
        })
        .collect();
    Json(rows)
}

async fn add_omt_output(State(state): State<ReloadState>, Json(b): Json<OmtOutputBody>) -> Response {
    let add = config_edit::OmtOutputAdd {
        stream: &b.stream,
        name: &b.name,
        quality: b.quality,
        encoder_threads: b.encoder_threads,
    };
    edit_config(&state, "add omt output", |t| config_edit::add_omt_output(t, add)).await
}

async fn remove_omt_output(
    State(state): State<ReloadState>,
    Path(stream): Path<String>,
    Query(q): Query<RemoveOmtOutputQuery>,
) -> Response {
    edit_config(&state, "remove omt output", |t| {
        config_edit::remove_omt_output(t, &stream, q.name.as_deref()).map(|(t, _)| t)
    })
    .await
}

/// Removes from every kind in `kinds`; `NotFound` only when none matched.
fn remove_any(text: &str, kinds: &[Kind], stream: &str, url: Option<&str>) -> Result<String, EditError> {
    let mut text = text.to_owned();
    let mut found = false;
    for &k in kinds {
        match config_edit::remove(&text, k, stream, url) {
            Ok((t, _)) => {
                text = t;
                found = true;
            }
            Err(EditError::NotFound) => {}
            Err(e) => return Err(e),
        }
    }
    if found { Ok(text) } else { Err(EditError::NotFound) }
}

async fn remove_pull(
    State(state): State<ReloadState>,
    Path(stream): Path<String>,
    Query(q): Query<RemoveQuery>,
) -> Response {
    edit_config(&state, "remove pull", |t| remove_any(t, &Kind::PULLS, &stream, q.url.as_deref())).await
}

async fn remove_push(
    State(state): State<ReloadState>,
    Path(stream): Path<String>,
    Query(q): Query<RemoveQuery>,
) -> Response {
    edit_config(&state, "remove push", |t| remove_any(t, &Kind::PUSHES, &stream, q.url.as_deref())).await
}

/// `POST /api/v1/config/reload` → `200 { applied, restarted,
/// requires_restart }`, or `400 { error }` when the file is invalid or
/// missing.
pub fn router(state: ReloadState) -> Router {
    Router::new()
        .route("/api/v1/config/reload", post(reload_config))
        .route("/api/v1/pulls", get(list_pulls).post(add_pull))
        .route("/api/v1/pulls/{stream}", delete(remove_pull))
        .route("/api/v1/pushes", get(list_pushes).post(add_push))
        .route("/api/v1/pushes/{stream}", delete(remove_push))
        .route("/api/v1/omt/outputs", get(list_omt_outputs).post(add_omt_output))
        .route("/api/v1/omt/outputs/{stream}", delete(remove_omt_output))
        .route("/api/v1/auto-pushes", get(list_auto_pushes))
        .route("/api/v1/stream-keys", get(list_stream_keys))
        .route("/api/v1/auto-pushes/{index}/{action}", post(toggle_auto_push))
        .with_state(state)
}

/// Reloads on every SIGHUP until the process exits. A no-op spawn on
/// non-Unix targets (there's no SIGHUP there); `POST
/// /api/v1/config/reload` still works everywhere.
pub fn spawn_sighup(state: ReloadState) {
    #[cfg(unix)]
    {
        tokio::spawn(async move {
            let mut sig = match tokio::signal::unix::signal(tokio::signal::unix::SignalKind::hangup()) {
                Ok(s) => s,
                Err(e) => {
                    tracing::warn!(
                        error = %e,
                        "failed to install a SIGHUP handler; POST /api/v1/config/reload still works",
                    );
                    return;
                }
            };
            loop {
                sig.recv().await;
                tracing::info!("received sighup: reloading config");
                match reload_from_disk(&state) {
                    Ok(report) => tracing::info!(
                        applied = ?report.applied,
                        restarted = ?report.restarted,
                        requires_restart = ?report.requires_restart,
                        "config reloaded over sighup",
                    ),
                    Err(e) => tracing::warn!(error = %e, "config reload rejected; the running config is unchanged"),
                }
            }
        });
    }
    #[cfg(not(unix))]
    {
        let _ = state;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::Config;
    use crate::subsystems::Supervisor;

    /// Every bind on port 0 (OS-assigned, never probed or read back — the
    /// supervisor never needs to connect to itself), so this never races
    /// another test or another agent's server on this shared machine.
    fn port0_config() -> Config {
        let mut cfg = Config::default();
        cfg.rtmp.bind = "127.0.0.1:0".parse().unwrap();
        cfg.srt.bind = "127.0.0.1:0".parse().unwrap();
        cfg
    }

    #[tokio::test]
    async fn reload_without_a_config_path_is_refused_not_ignored() {
        let registry = caudal_core::Registry::new();
        let started = Supervisor::start(&port0_config(), registry);
        let state = ReloadState { supervisor: started.supervisor, config_path: None, edits: Default::default() };
        let err = reload_from_disk(&state).unwrap_err();
        assert!(err.contains("--config"), "{err}");
    }

    #[tokio::test]
    async fn reload_from_disk_rejects_an_invalid_file_and_keeps_the_path() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("caudal.toml");
        std::fs::write(&path, "[server]\nhttp_bnid = 1\n").unwrap();

        let registry = caudal_core::Registry::new();
        let started = Supervisor::start(&port0_config(), registry);
        let state = ReloadState { supervisor: started.supervisor, config_path: Some(path), edits: Default::default() };
        let err = reload_from_disk(&state).unwrap_err();
        assert!(err.contains("http_bnid"), "{err}");
    }

    async fn call(app: &Router, method: &str, uri: &str, body: Option<&str>) -> (StatusCode, serde_json::Value) {
        use tower::ServiceExt;
        let mut req = axum::http::Request::builder().method(method).uri(uri);
        if body.is_some() {
            req = req.header("content-type", "application/json");
        }
        let req = req.body(axum::body::Body::from(body.unwrap_or("").to_owned())).unwrap();
        let res = app.clone().oneshot(req).await.unwrap();
        let status = res.status();
        let bytes = axum::body::to_bytes(res.into_body(), usize::MAX).await.unwrap();
        (status, serde_json::from_slice(&bytes).unwrap_or(serde_json::Value::Null))
    }

    /// Add, list and remove pushes and pulls over the API: the file keeps the
    /// operator's comments, invalid edits leave it untouched, and the
    /// running config follows the file.
    #[tokio::test]
    async fn pulls_and_pushes_edit_the_file_and_apply() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("caudal.toml");
        let original = "# production box\n[rtmp]\nbind = \"127.0.0.1:0\"\n\n[srt]\nbind = \"127.0.0.1:0\" # SRT in\n";
        std::fs::write(&path, original).unwrap();
        let cfg = crate::config::load(&path).unwrap();
        let started = Supervisor::start(&cfg, caudal_core::Registry::new());
        let supervisor = started.supervisor.clone();
        let app = router(ReloadState {
            supervisor: started.supervisor,
            config_path: Some(path.clone()),
            edits: Default::default(),
        });

        let (st, body) =
            call(&app, "POST", "/api/v1/pushes", Some(r#"{"stream":"show","url":"srt://127.0.0.1:9"}"#)).await;
        assert_eq!(st, StatusCode::OK, "{body}");
        assert!(body["applied"].as_array().unwrap().iter().any(|a| a == "srt.push"), "{body}");
        let text = std::fs::read_to_string(&path).unwrap();
        assert!(text.starts_with("# production box\n") && text.contains("# SRT in"), "comments kept:\n{text}");
        assert_eq!(supervisor.current_config().srt.push.len(), 1, "applied to the running server");

        let (st, _) =
            call(&app, "POST", "/api/v1/pushes", Some(r#"{"stream":"show","url":"rtmps://live.example/app/k"}"#)).await;
        assert_eq!(st, StatusCode::OK);
        let (_, list) = call(&app, "GET", "/api/v1/pushes", None).await;
        let sections: Vec<&str> = list.as_array().unwrap().iter().map(|e| e["section"].as_str().unwrap()).collect();
        assert_eq!(sections, ["[[srt.push]]", "[[restream]]"]);

        // Refusals: duplicate, a UDP push to a hostname, invalid stream name. None of
        // them touches the file.
        let before = std::fs::read_to_string(&path).unwrap();
        let dup = r#"{"stream":"show","url":"srt://127.0.0.1:9"}"#;
        assert_eq!(call(&app, "POST", "/api/v1/pushes", Some(dup)).await.0, StatusCode::CONFLICT);
        // udp:// needs an IP address: refused by the config check.
        let udp = r#"{"stream":"show","url":"udp://mux.local:5000"}"#;
        assert_eq!(call(&app, "POST", "/api/v1/pushes", Some(udp)).await.0, StatusCode::BAD_REQUEST);
        let (st, body) =
            call(&app, "POST", "/api/v1/pulls", Some(r#"{"stream":"bad name","url":"rtsp://10.0.0.5/x"}"#)).await;
        assert_eq!(st, StatusCode::BAD_REQUEST, "{body}");
        assert_eq!(std::fs::read_to_string(&path).unwrap(), before, "a refused edit never writes");

        let (st, _) =
            call(&app, "POST", "/api/v1/pulls", Some(r#"{"stream":"cam","url":"rtsp://127.0.0.1:9/x"}"#)).await;
        assert_eq!(st, StatusCode::OK);
        assert_eq!(supervisor.current_config().rtsp.pull.len(), 1);
        assert_eq!(call(&app, "DELETE", "/api/v1/pulls/cam", None).await.0, StatusCode::OK);
        assert_eq!(call(&app, "DELETE", "/api/v1/pulls/cam", None).await.0, StatusCode::NOT_FOUND);
        assert!(supervisor.current_config().rtsp.pull.is_empty());

        // Remove only one of the stream's pushes, then the rest.
        let uri = "/api/v1/pushes/show?url=rtmps://live.example/app/k";
        assert_eq!(call(&app, "DELETE", uri, None).await.0, StatusCode::OK);
        assert_eq!(supervisor.current_config().restream.len(), 0);
        assert_eq!(supervisor.current_config().srt.push.len(), 1);
        assert_eq!(call(&app, "DELETE", "/api/v1/pushes/show", None).await.0, StatusCode::OK);
        let text = std::fs::read_to_string(&path).unwrap();
        assert!(crate::config_edit::check(&text).unwrap().srt.push.is_empty());
        assert!(text.starts_with("# production box\n"));
    }

    /// Stream keys from the config and from `stream_keys_file`: listed
    /// masked, and a changed keys file applies on reload with no restart.
    #[tokio::test]
    async fn stream_keys_list_masked_and_reload_from_their_file() {
        use caudal_core::Access;
        let dir = tempfile::tempdir().unwrap();
        let keys = dir.path().join("keys.toml");
        std::fs::write(&keys, "[[stream_keys]]\nkey = \"file-key-aaaaaaaaaaaa\"\nstream = \"backup\"\n").unwrap();
        let path = dir.path().join("caudal.toml");
        let text = format!(
            "[rtmp]\nbind = \"127.0.0.1:0\"\n[srt]\nbind = \"127.0.0.1:0\"\n\
             [auth]\nstream_keys_file = {:?}\n[[auth.stream_keys]]\nkey = \"config-key-bbbbbbbbbb\"\nstream = \"main\"\nplay = true\n",
            keys.display().to_string()
        );
        std::fs::write(&path, text).unwrap();
        let registry = caudal_core::Registry::new();
        let started = Supervisor::start(&crate::config::load(&path).unwrap(), registry.clone());
        let state = ReloadState { supervisor: started.supervisor, config_path: Some(path), edits: Default::default() };
        let app = router(state.clone());

        let (st, list) = call(&app, "GET", "/api/v1/stream-keys", None).await;
        assert_eq!(st, StatusCode::OK);
        let raw = list.to_string();
        assert!(!raw.contains("config-key") && !raw.contains("file-key"), "keys never listed: {raw}");
        assert_eq!(list[0]["stream"], "main");
        assert_eq!((list[0]["publish"].as_bool(), list[0]["play"].as_bool()), (Some(true), Some(true)));
        assert_eq!((list[1]["stream"].as_str(), list[1]["source"].as_str()), (Some("backup"), Some("file")));
        assert_eq!(list[1]["key"], "****");

        let resolve = |k: &'static str| {
            let registry = registry.clone();
            async move { registry.resolve(Access::Publish, "rtmp", k, None, None).await }
        };
        assert_eq!(resolve("file-key-aaaaaaaaaaaa").await, Ok("backup".into()));
        assert_eq!(resolve("config-key-bbbbbbbbbb").await, Ok("main".into()));

        // Rotate the file's key; only the file changed.
        std::fs::write(&keys, "[[stream_keys]]\nkey = \"file-key-cccccccccccc\"\nstream = \"backup\"\n").unwrap();
        let report = reload_from_disk(&state).unwrap();
        assert!(report.applied.iter().any(|a| a == "auth"), "{:?}", report.applied);
        assert_eq!(resolve("file-key-cccccccccccc").await, Ok("backup".into()));
        assert_eq!(
            resolve("file-key-aaaaaaaaaaaa").await,
            Ok("file-key-aaaaaaaaaaaa".into()),
            "old key is a plain name"
        );

        // A broken keys file is refused and the running keys stay.
        std::fs::write(&keys, "[[stream_keys]]\nkey = \"short\"\nstream = \"backup\"\n").unwrap();
        let err = reload_from_disk(&state).unwrap_err();
        assert!(err.contains("backup") && !err.contains("short\""), "{err}");
        assert_eq!(resolve("file-key-cccccccccccc").await, Ok("backup".into()));
    }

    /// A WHIP push over the API: written to `[[webrtc.push]]` with its
    /// token, applied live (not a `[webrtc]` restart), listed masked.
    #[tokio::test]
    async fn whip_push_over_the_api() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("caudal.toml");
        std::fs::write(&path, "[rtmp]\nbind = \"127.0.0.1:0\"\n[srt]\nbind = \"127.0.0.1:0\"\n").unwrap();
        let cfg = crate::config::load(&path).unwrap();
        let started = Supervisor::start(&cfg, caudal_core::Registry::new());
        let supervisor = started.supervisor.clone();
        let app = router(ReloadState {
            supervisor: started.supervisor,
            config_path: Some(path.clone()),
            edits: Default::default(),
        });
        let add = r#"{"stream":"main","url":"whip://cf.example/0123456789abcdef0123/webRTC/publish","token":"s3cr3t"}"#;
        let (st, body) = call(&app, "POST", "/api/v1/pushes", Some(add)).await;
        assert_eq!(st, StatusCode::OK, "{body}");
        assert!(body["applied"].as_array().unwrap().iter().any(|a| a == "webrtc.push"), "{body}");
        assert!(body["requires_restart"].as_array().unwrap().is_empty(), "{body}");
        assert_eq!(supervisor.current_config().webrtc.push[0].token.as_deref(), Some("s3cr3t"));
        let (_, list) = call(&app, "GET", "/api/v1/pushes", None).await;
        assert_eq!(
            list,
            serde_json::json!([{"stream": "main", "url": "whip://cf.example/****/webRTC/publish", "section": "[[webrtc.push]]"}])
        );
        let tok = r#"{"stream":"main","url":"srt://127.0.0.1:9","token":"x"}"#;
        assert_eq!(call(&app, "POST", "/api/v1/pushes", Some(tok)).await.0, StatusCode::BAD_REQUEST);
        assert_eq!(call(&app, "DELETE", "/api/v1/pushes/main", None).await.0, StatusCode::OK);
        assert!(supervisor.current_config().webrtc.push.is_empty());
    }

    /// `[[push.auto]]` arrives by reload, shows in `GET /api/v1/pushes` in
    /// the same row shape (masked), and `GET /api/v1/auto-pushes` lists the
    /// push it runs for a live matching stream.
    #[tokio::test]
    async fn auto_push_rules_reload_and_list() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("caudal.toml");
        let base = "[rtmp]\nbind = \"127.0.0.1:0\"\n[srt]\nbind = \"127.0.0.1:0\"\n";
        std::fs::write(&path, base).unwrap();
        let registry = caudal_core::Registry::new();
        let started = Supervisor::start(&crate::config::load(&path).unwrap(), registry.clone());
        let app = router(ReloadState {
            supervisor: started.supervisor,
            config_path: Some(path.clone()),
            edits: Default::default(),
        });
        let _live = registry.publish("cam1", caudal_core::BufferConfig::default()).unwrap();

        std::fs::write(
            &path,
            format!("{base}[[push.auto]]\nstreams = [\"cam*\"]\nurl = \"rtmp://127.0.0.1:9/live/$stream\"\n"),
        )
        .unwrap();
        let (st, body) = call(&app, "POST", "/api/v1/config/reload", None).await;
        assert_eq!(st, StatusCode::OK, "{body}");
        assert!(body["applied"].as_array().unwrap().iter().any(|a| a == "push.auto"), "{body}");

        let (_, list) = call(&app, "GET", "/api/v1/pushes", None).await;
        assert_eq!(
            list,
            serde_json::json!([{"stream": "cam*", "url": "rtmp://127.0.0.1:9/live/****", "section": "[[push.auto]]"}])
        );
        let (st, rules) = call(&app, "GET", "/api/v1/auto-pushes", None).await;
        assert_eq!(st, StatusCode::OK);
        assert_eq!(rules[0]["kind"], "rtmp");
        assert_eq!(rules[0]["active"], serde_json::json!([{"stream": "cam1", "url": "rtmp://127.0.0.1:9/live/****"}]));
        assert_eq!((rules[0]["index"].clone(), rules[0]["enabled"].clone()), (0.into(), true.into()));
        assert!(rules[0]["idle"].is_null() && rules[0]["schedule"].is_null());

        // Runtime toggle: the push stops and the rule says why; the file
        // is not touched.
        let file = std::fs::read_to_string(&path).unwrap();
        let (st, rule) = call(&app, "POST", "/api/v1/auto-pushes/0/disable", None).await;
        assert_eq!(st, StatusCode::OK, "{rule}");
        assert_eq!(rule["idle"]["reason"], "disabled");
        assert_eq!(rule["active"], serde_json::json!([]));
        assert_eq!(std::fs::read_to_string(&path).unwrap(), file);
        let (_, rule) = call(&app, "POST", "/api/v1/auto-pushes/0/enable", None).await;
        assert_eq!((rule["enabled"].clone(), rule["active"].as_array().unwrap().len()), (true.into(), 1));
        assert_eq!(call(&app, "POST", "/api/v1/auto-pushes/7/enable", None).await.0, StatusCode::NOT_FOUND);
        assert_eq!(call(&app, "POST", "/api/v1/auto-pushes/0/pause", None).await.0, StatusCode::NOT_FOUND);

        std::fs::write(&path, base).unwrap();
        let (st, _) = call(&app, "POST", "/api/v1/config/reload", None).await;
        assert_eq!(st, StatusCode::OK);
        assert_eq!(call(&app, "GET", "/api/v1/auto-pushes", None).await.1, serde_json::json!([]));
    }

    /// OMT pulls (by `omt://` URL and by source name) and OMT outputs over
    /// the API. A discovery server on a closed loopback port keeps the test
    /// off mDNS announcements (outputs register with the server only); the
    /// pulls point at closed ports and only ever fail to connect.
    #[tokio::test(flavor = "multi_thread")]
    async fn omt_pulls_and_outputs_over_the_api() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("caudal.toml");
        let original = "# omt box\n[rtmp]\nbind = \"127.0.0.1:0\"\n[srt]\nbind = \"127.0.0.1:0\"\n\
                        [omt]\ndiscovery_server = \"omt://127.0.0.1:9\" # no LAN announce in tests\n";
        std::fs::write(&path, original).unwrap();
        let started = Supervisor::start(&crate::config::load(&path).unwrap(), caudal_core::Registry::new());
        let supervisor = started.supervisor.clone();
        let app = router(ReloadState {
            supervisor: started.supervisor,
            config_path: Some(path.clone()),
            edits: Default::default(),
        });

        let (st, body) =
            call(&app, "POST", "/api/v1/pulls", Some(r#"{"stream":"vmix","url":"omt://127.0.0.1:1"}"#)).await;
        assert_eq!(st, StatusCode::OK, "{body}");
        assert!(body["applied"].as_array().unwrap().iter().any(|a| a == "omt.pull"), "{body}");
        let by_name = r#"{"stream":"obs","source":"STUDIO-PC (OBS Program)"}"#;
        assert_eq!(call(&app, "POST", "/api/v1/pulls", Some(by_name)).await.0, StatusCode::OK);
        let text = std::fs::read_to_string(&path).unwrap();
        assert!(text.starts_with("# omt box\n") && text.contains("# no LAN announce in tests"), "{text}");
        assert_eq!(supervisor.omt().pulls().len(), 2, "both pulls run");

        let (_, list) = call(&app, "GET", "/api/v1/pulls", None).await;
        assert_eq!(
            list,
            serde_json::json!([
                {"stream": "vmix", "url": "omt://127.0.0.1:1", "section": "[[omt.pull]]", "on_demand": false, "state": "connecting", "viewers": 0},
                {"stream": "obs", "url": "STUDIO-PC (OBS Program)", "section": "[[omt.pull]]", "on_demand": false, "state": "connecting", "viewers": 0},
            ])
        );

        // Refusals, none of which touches the file.
        let before = std::fs::read_to_string(&path).unwrap();
        for (body, want) in [
            (by_name, StatusCode::CONFLICT),
            (r#"{"stream":"obs","source":"STUDIO-PC (Other)"}"#, StatusCode::BAD_REQUEST),
            (r#"{"stream":"x","source":"no-machine"}"#, StatusCode::BAD_REQUEST),
            (r#"{"stream":"x","url":"omt://h:1","source":"A (B)"}"#, StatusCode::BAD_REQUEST),
            (r#"{"stream":"x"}"#, StatusCode::BAD_REQUEST),
            (r#"{"stream":"bad name","url":"omt://127.0.0.1:2"}"#, StatusCode::BAD_REQUEST),
            (r#"{"stream":"x","url":"omt://no-port"}"#, StatusCode::BAD_REQUEST),
        ] {
            let (st, res) = call(&app, "POST", "/api/v1/pulls", Some(body)).await;
            assert_eq!(st, want, "{body}: {res}");
            assert!(res["error"].is_string(), "{body}: {res}");
        }
        let srt_too = r#"{"stream":"vmix","url":"srt://127.0.0.1:9"}"#;
        let (st, res) = call(&app, "POST", "/api/v1/pulls", Some(srt_too)).await;
        assert_eq!(st, StatusCode::BAD_REQUEST, "one pull per stream: {res}");
        assert_eq!(std::fs::read_to_string(&path).unwrap(), before, "a refused edit never writes");

        // Outputs.
        let add = r#"{"stream":"vmix","name":"Agent Test Out","quality":"high","encoder_threads":2}"#;
        let (st, body) = call(&app, "POST", "/api/v1/omt/outputs", Some(add)).await;
        assert_eq!(st, StatusCode::OK, "{body}");
        assert!(body["applied"].as_array().unwrap().iter().any(|a| a == "omt.output"), "{body}");
        let out = &supervisor.current_config().omt.output[0];
        assert_eq!((out.name.as_str(), out.encoder_threads), ("Agent Test Out", 2));
        assert_eq!(call(&app, "POST", "/api/v1/omt/outputs", Some(add)).await.0, StatusCode::CONFLICT);
        let parens = r#"{"stream":"vmix","name":"Out (2)"}"#;
        assert_eq!(call(&app, "POST", "/api/v1/omt/outputs", Some(parens)).await.0, StatusCode::BAD_REQUEST);
        let plain = r#"{"stream":"obs","name":"Agent Test Plain"}"#;
        assert_eq!(call(&app, "POST", "/api/v1/omt/outputs", Some(plain)).await.0, StatusCode::OK);

        let (st, list) = call(&app, "GET", "/api/v1/omt/outputs", None).await;
        assert_eq!(st, StatusCode::OK);
        assert_eq!(list[0]["stream"], "vmix");
        assert_eq!((list[0]["quality"].as_str(), list[0]["encoder_threads"].as_u64()), (Some("high"), Some(2)));
        assert_eq!(
            (list[1]["name"].as_str(), list[1]["quality"].as_str()),
            (Some("Agent Test Plain"), Some("default"))
        );
        assert_eq!(list[0]["status"]["name"], "Agent Test Out", "running: {list}");
        assert_eq!(list[0]["status"]["receivers"], 0);

        let uri = "/api/v1/omt/outputs/vmix?name=Nope";
        assert_eq!(call(&app, "DELETE", uri, None).await.0, StatusCode::NOT_FOUND);
        let uri = "/api/v1/omt/outputs/vmix?name=Agent%20Test%20Out";
        assert_eq!(call(&app, "DELETE", uri, None).await.0, StatusCode::OK);
        assert_eq!(call(&app, "DELETE", "/api/v1/omt/outputs/obs", None).await.0, StatusCode::OK);
        assert!(supervisor.current_config().omt.output.is_empty());
        assert_eq!(call(&app, "GET", "/api/v1/omt/outputs", None).await.1, serde_json::json!([]));

        // Remove one pull by its source name, the other by stream.
        let uri = "/api/v1/pulls/obs?url=STUDIO-PC%20(OBS%20Program)";
        assert_eq!(call(&app, "DELETE", uri, None).await.0, StatusCode::OK);
        assert_eq!(call(&app, "DELETE", "/api/v1/pulls/vmix", None).await.0, StatusCode::OK);
        assert_eq!(call(&app, "DELETE", "/api/v1/pulls/vmix", None).await.0, StatusCode::NOT_FOUND);
        assert!(supervisor.omt().pulls().is_empty());
        let text = std::fs::read_to_string(&path).unwrap();
        assert!(text.starts_with("# omt box\n") && text.contains("# no LAN announce in tests"), "{text}");
    }

    #[tokio::test]
    async fn editing_without_a_config_file_is_a_conflict() {
        let started = Supervisor::start(&port0_config(), caudal_core::Registry::new());
        let app = router(ReloadState { supervisor: started.supervisor, config_path: None, edits: Default::default() });
        let (st, _) = call(&app, "POST", "/api/v1/pushes", Some(r#"{"stream":"s","url":"srt://h:1"}"#)).await;
        assert_eq!(st, StatusCode::CONFLICT);
    }

    /// Sections built once at startup must be reported, never dropped
    /// silently: `[admin]` and `[health]` arrived after the reload diff.
    #[tokio::test]
    async fn admin_and_health_changes_are_reported_as_requires_restart() {
        let registry = caudal_core::Registry::new();
        let started = Supervisor::start(&port0_config(), registry);

        let mut changed = port0_config();
        changed.health.no_keyframe_secs += 1;
        changed.admin = Some(Default::default());
        let report = started.supervisor.reload(changed).unwrap();
        assert!(report.requires_restart.contains(&"health".to_owned()), "{:?}", report.requires_restart);
        assert!(report.requires_restart.contains(&"admin".to_owned()), "{:?}", report.requires_restart);
    }
}
