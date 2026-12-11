//! Delivery mechanics for [`crate::Hooks`]: build the Standard Webhooks
//! signed request and retry it with backoff.

use std::time::Duration;

use serde_json::json;
use time::OffsetDateTime;
use time::format_description::well_known::Rfc3339;

use crate::HookEvent;

const REQUEST_TIMEOUT: Duration = Duration::from_secs(5);
/// Delay before each retry. Three entries: three retries, four attempts
/// total, matching the batch brief ("retry 3 times with backoff 1s/5s/25s").
const BACKOFFS: [Duration; 3] = [Duration::from_secs(1), Duration::from_secs(5), Duration::from_secs(25)];

pub(crate) struct EndpointInner {
    pub(crate) url: String,
    pub(crate) webhook: standardwebhooks::Webhook,
    pub(crate) events: Vec<String>,
}

pub(crate) fn build(secret: &str) -> Result<standardwebhooks::Webhook, standardwebhooks::WebhookError> {
    standardwebhooks::Webhook::new(secret)
}

pub(crate) fn http_client() -> reqwest::Client {
    reqwest::Client::builder().timeout(REQUEST_TIMEOUT).build().unwrap_or_else(|_| reqwest::Client::new())
}

/// `push.*` carry `target`, `pull.*` carry `source`: the redacted URL.
fn link_data(link: &caudal_core::Link, change: &caudal_core::LinkChange) -> serde_json::Value {
    use caudal_core::LinkChange;
    let url_key = match link.direction {
        caudal_core::Direction::Push => "target",
        caudal_core::Direction::Pull => "source",
    };
    let mut data = json!({ "stream": link.stream, "protocol": link.protocol, url_key: link.url });
    let extra = match change {
        LinkChange::Up => json!({}),
        LinkChange::Down { duration_secs, bytes, error } => {
            json!({ "duration_secs": duration_secs, "bytes": bytes, "error": error })
        }
        LinkChange::Failed { error } => json!({ "error": error }),
    };
    if let (Some(d), serde_json::Value::Object(e)) = (data.as_object_mut(), extra) {
        d.extend(e);
    }
    data
}

/// The webhook body: `{"type", "timestamp", "data"}`. `data` always has
/// `stream` except for `config.reloaded`; `docs/WEBHOOKS.md` has every
/// shape. Fields are only ever added, never renamed or removed.
pub fn event_body(event: &HookEvent) -> serde_json::Value {
    let data = match event {
        HookEvent::StreamStarted { stream } => json!({ "stream": stream }),
        HookEvent::StreamEnded { stream, duration_secs, bytes_in } => {
            json!({ "stream": stream, "duration_secs": duration_secs, "bytes_in": bytes_in })
        }
        HookEvent::StreamBandwidth { stream, kbps, threshold_kbps } => {
            json!({ "stream": stream, "kbps": kbps, "threshold_kbps": threshold_kbps })
        }
        HookEvent::ViewerStarted { session, stream, protocol, ip } => {
            json!({ "session": session, "stream": stream, "protocol": protocol, "ip": ip })
        }
        HookEvent::ViewerEnded { session, stream, protocol, ip, duration_secs, bytes, kicked } => json!({
            "session": session, "stream": stream, "protocol": protocol, "ip": ip,
            "duration_secs": duration_secs, "bytes": bytes, "kicked": kicked,
        }),
        HookEvent::Link { link, change } => link_data(link, change),
        HookEvent::RecordingStarted { stream, id, path } => json!({ "stream": stream, "id": id, "path": path }),
        HookEvent::RecordingEnded { stream, id, path, duration_ms, bytes, segments, error } => json!({
            "stream": stream, "id": id, "path": path, "duration_ms": duration_ms,
            "bytes": bytes, "segments": segments, "error": error,
        }),
        HookEvent::ConfigReloaded { applied, restarted, requires_restart } => {
            json!({ "applied": applied, "restarted": restarted, "requires_restart": requires_restart })
        }
        HookEvent::Health { rule, stream, value, threshold, .. } => {
            json!({ "stream": stream, "rule": rule, "value": value, "threshold": threshold })
        }
        HookEvent::FailoverSwitched { stream, from, to, reason } => {
            json!({ "stream": stream, "from": from, "to": to, "reason": reason })
        }
    };
    // `Rfc3339` formatting only fails for dates outside its representable
    // range, which `now_utc()` never produces; fall back to a fixed epoch
    // string rather than panicking if it somehow ever does.
    let timestamp = OffsetDateTime::now_utc().format(&Rfc3339).unwrap_or_else(|_| "1970-01-01T00:00:00Z".to_string());
    json!({
        "type": event.name(),
        "timestamp": timestamp,
        "data": data,
    })
}

/// Delivers `event` to every endpoint that wants it. Runs on a spawned
/// task; never called on the caller's path.
pub(crate) async fn deliver_all(endpoints: &[EndpointInner], http: &reqwest::Client, event: &HookEvent) {
    let payload = match serde_json::to_vec(&event_body(event)) {
        Ok(p) => p,
        Err(err) => {
            tracing::warn!(error = %err, "failed to serialize webhook payload");
            return;
        }
    };
    for e in endpoints.iter().filter(|e| crate::event_matches(&e.events, event.name())) {
        deliver_one(http, &e.webhook, &e.url, &payload).await;
    }
}

async fn deliver_one(http: &reqwest::Client, webhook: &standardwebhooks::Webhook, url: &str, payload: &[u8]) {
    let msg_id = format!("msg_{}", uuid::Uuid::new_v4().simple());
    let timestamp = OffsetDateTime::now_utc().unix_timestamp();
    // The URL itself can be the secret (a Slack incoming webhook carries
    // it in the path): logs show only its scheme and host.
    let shown = caudal_core::net::redact_url_host(url);
    let signature = match webhook.sign(&msg_id, timestamp, payload) {
        Ok(sig) => sig,
        Err(err) => {
            tracing::warn!(url = %shown, error = %err, "failed to sign webhook payload");
            return;
        }
    };

    let mut attempt = 0usize;
    loop {
        attempt += 1;
        let result = http
            .post(url)
            .header("content-type", "application/json")
            .header("webhook-id", msg_id.as_str())
            .header("webhook-timestamp", timestamp.to_string())
            .header("webhook-signature", signature.as_str())
            .body(payload.to_vec())
            .send()
            .await;

        match result {
            Ok(resp) => {
                let status = resp.status();
                if status.is_success() {
                    return;
                }
                if !status.is_server_error() {
                    // 4xx (or an unexpected 1xx/3xx): the receiver rejected
                    // this specific message, retrying won't help.
                    tracing::warn!(url = %shown, %status, "webhook rejected; not retrying");
                    return;
                }
                tracing::warn!(url = %shown, %status, attempt, "webhook delivery failed");
            }
            Err(err) => {
                tracing::warn!(url = %shown, error = %err.without_url(), attempt, "webhook delivery error");
            }
        }

        match BACKOFFS.get(attempt - 1) {
            Some(delay) => tokio::time::sleep(*delay).await,
            None => {
                tracing::warn!(url = %shown, "webhook delivery exhausted retries");
                return;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use std::sync::{Arc, Mutex};

    use super::*;

    /// Every log line written while the guard returned by `capture` lives.
    #[derive(Clone, Default)]
    struct Logs(Arc<Mutex<Vec<u8>>>);

    impl std::io::Write for Logs {
        fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
            self.0.lock().unwrap().extend_from_slice(buf);
            Ok(buf.len())
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    impl<'a> tracing_subscriber::fmt::MakeWriter<'a> for Logs {
        type Writer = Logs;
        fn make_writer(&'a self) -> Logs {
            self.clone()
        }
    }

    #[test]
    fn payloads_are_stable() {
        use caudal_core::{Direction, Link, LinkChange};
        let body = |ev: HookEvent| {
            let mut v = event_body(&ev);
            assert!(v["timestamp"].as_str().unwrap().ends_with('Z'));
            v.as_object_mut().unwrap().remove("timestamp");
            v
        };
        assert_eq!(
            body(HookEvent::StreamStarted { stream: "cam".into() }),
            json!({"type": "stream.started", "data": {"stream": "cam"}}),
            "the original shape, unchanged"
        );
        assert_eq!(
            body(HookEvent::ViewerEnded {
                session: 7,
                stream: "cam".into(),
                protocol: "hls",
                ip: "203.0.113.9".parse().ok(),
                duration_secs: 312,
                bytes: 48_211_904,
                kicked: false,
            }),
            json!({"type": "viewer.ended", "data": {"session": 7, "stream": "cam", "protocol": "hls",
                "ip": "203.0.113.9", "duration_secs": 312, "bytes": 48_211_904, "kicked": false}})
        );
        let link =
            |direction| Link { direction, protocol: "rtmp", stream: "cam".into(), url: "rtmp://h/live/****".into() };
        assert_eq!(
            body(HookEvent::Link {
                link: link(Direction::Push),
                change: LinkChange::Down { duration_secs: 60, bytes: Some(1000), error: None },
            }),
            json!({"type": "push.ended", "data": {"stream": "cam", "protocol": "rtmp", "target": "rtmp://h/live/****",
                "duration_secs": 60, "bytes": 1000, "error": null}})
        );
        assert_eq!(
            body(HookEvent::Link {
                link: link(Direction::Pull),
                change: LinkChange::Failed { error: "refused".into() }
            }),
            json!({"type": "pull.failed", "data": {"stream": "cam", "protocol": "rtmp", "source": "rtmp://h/live/****",
                "error": "refused"}})
        );
        assert_eq!(
            body(HookEvent::RecordingEnded {
                stream: "cam".into(),
                id: "20261211T100000Z".into(),
                path: "rec/cam/20261211T100000Z".into(),
                duration_ms: 12_000,
                bytes: 3_000_000,
                segments: 3,
                error: None,
            })["data"]["duration_ms"],
            12_000
        );
        assert_eq!(
            body(HookEvent::ConfigReloaded {
                applied: vec!["hooks".into()],
                restarted: vec![],
                requires_restart: vec![]
            }),
            json!({"type": "config.reloaded", "data": {"applied": ["hooks"], "restarted": [], "requires_restart": []}})
        );
    }

    #[test]
    fn hooks_config_debug_masks_the_secret_and_url_path() {
        let cfg = crate::HooksConfig::new(
            vec!["https://hooks.slack.com/services/SLACKSECRET".into()],
            "whsec_HOOKSECRET",
            Vec::new(),
        );
        let shown = format!("{cfg:?}");
        assert!(shown.contains("hooks.slack.com"), "{shown}");
        assert!(!shown.contains("SLACKSECRET") && !shown.contains("HOOKSECRET"), "{shown}");
    }

    #[tokio::test(start_paused = true)]
    async fn delivery_logs_never_show_the_url_path() {
        let logs = Logs::default();
        let subscriber = tracing_subscriber::fmt().with_writer(logs.clone()).with_ansi(false).finish();
        let _guard = tracing::subscriber::set_default(subscriber);

        let app = axum::Router::new().fallback(|| async { axum::http::StatusCode::BAD_REQUEST });
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        // A port nothing listens on: the error path (and its retries).
        let closed = std::net::TcpListener::bind("127.0.0.1:0").unwrap().local_addr().unwrap();

        let webhook = build("whsec_MfKQ9r8GKYqrTwjUPD8ILPZIo2LaLaSw").unwrap();
        let http = http_client();
        deliver_one(&http, &webhook, &format!("http://{addr}/services/T000/B000/SLACKSECRET"), b"{}").await;
        deliver_one(&http, &webhook, &format!("http://{closed}/hook/TOKENSECRET?sig=QUERYSECRET"), b"{}").await;

        let out = String::from_utf8(logs.0.lock().unwrap().clone()).unwrap();
        assert!(out.contains("webhook rejected") && out.contains("exhausted retries"), "{out}");
        assert!(out.contains(&format!("http://{addr}/…#")), "{out}");
        for secret in ["SLACKSECRET", "T000", "TOKENSECRET", "QUERYSECRET"] {
            assert!(!out.contains(secret), "{secret} logged:\n{out}");
        }
    }
}
