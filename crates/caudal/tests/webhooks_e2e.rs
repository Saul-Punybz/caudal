//! `[hooks]` events end to end, against the real binary: a receiver inside
//! the test collects every signed webhook while ffmpeg publishes `cam`, a
//! `[[restream]]` pushes it back to this server as `copy`, `[record]`
//! records it and a viewer plays it over HTTP-TS. The publish ends and
//! the receiver must have seen the whole sequence, each payload in its
//! documented shape (docs/WEBHOOKS.md).
//!
//! Runs only with `CAUDAL_E2E=1` and ffmpeg on PATH, like `e2e.rs`.

// Drives real processes through Unix process groups, like e2e.rs.
#![cfg(unix)]

mod support;

use std::io::{Read, Write};
use std::sync::Arc;
use std::time::{Duration, Instant};

use axum::Router;
use axum::body::Bytes;
use axum::extract::State;
use axum::http::{HeaderMap, StatusCode};
use axum::routing::post;
use parking_lot::Mutex;
use support::{Publisher, Server, have};

const SECRET: &str = "whsec_MfKQ9r8GKYqrTwjUPD8ILPZIo2LaLaSw";

fn enabled() -> bool {
    if std::env::var("CAUDAL_E2E").is_err() {
        eprintln!("SKIP: set CAUDAL_E2E=1 to run end-to-end tests");
        return false;
    }
    if !have("ffmpeg") {
        eprintln!("SKIP: ffmpeg not on PATH");
        return false;
    }
    true
}

type Events = Arc<Mutex<Vec<serde_json::Value>>>;

async fn receive(State(events): State<Events>, headers: HeaderMap, body: Bytes) -> StatusCode {
    let wh = standardwebhooks::Webhook::new(SECRET).unwrap();
    if wh.verify(&body, &headers).is_err() {
        return StatusCode::UNAUTHORIZED;
    }
    events.lock().push(serde_json::from_slice(&body).unwrap());
    StatusCode::NO_CONTENT
}

fn start_receiver() -> (u16, Events) {
    let events = Events::default();
    let app = Router::new().route("/events", post(receive)).with_state(events.clone());
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    listener.set_nonblocking(true).unwrap();
    let port = listener.local_addr().unwrap().port();
    std::thread::spawn(move || {
        let rt = tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap();
        rt.block_on(async move {
            axum::serve(tokio::net::TcpListener::from_std(listener).unwrap(), app).await.unwrap();
        });
    });
    (port, events)
}

/// The first event of `kind` about `stream`, waiting up to `timeout`.
fn wait_event(events: &Events, kind: &str, stream: &str, timeout: Duration) -> serde_json::Value {
    let deadline = Instant::now() + timeout;
    loop {
        if let Some(e) = events.lock().iter().find(|e| e["type"] == kind && e["data"]["stream"] == stream) {
            return e.clone();
        }
        assert!(Instant::now() < deadline, "no {kind} for {stream}; got {:#?}", events.lock());
        std::thread::sleep(Duration::from_millis(100));
    }
}

#[test]
fn publish_push_record_view_and_end_send_every_event() {
    if !enabled() {
        return;
    }
    let (port, events) = start_receiver();
    let s = Server::start_with(&format!(
        "\n[hooks]\nsecret = \"{SECRET}\"\n\n[[hooks.endpoint]]\nurl = \"http://127.0.0.1:{port}/events\"\nevents = [\"*\"]\n\
         \n[record]\nenabled = true\ndir = \"{{dir}}/rec\"\nstreams = [\"cam\"]\nsegment_secs = 1\n"
    ));
    // The push back to this server needs its RTMP port, known only now:
    // added by a reload, which is itself an event.
    let mut cfg = std::fs::read_to_string(&s.cfg_path).unwrap();
    cfg.push_str(&format!("\n[[restream]]\nstream = \"cam\"\nurl = \"{}\"\n", s.rtmp_url("copy")));
    s.write_config(&cfg);
    assert_eq!(s.reload_via_api().0, 200);
    let deadline = Instant::now() + Duration::from_secs(10);
    let reloaded = loop {
        if let Some(e) = events.lock().iter().find(|e| e["type"] == "config.reloaded") {
            break e.clone();
        }
        assert!(Instant::now() < deadline, "no config.reloaded");
        std::thread::sleep(Duration::from_millis(100));
    };
    assert_eq!(reloaded["data"]["applied"], serde_json::json!(["restream"]));

    let publisher = Publisher::rtmp(&s.rtmp_url("cam"), 12);
    let started = wait_event(&events, "stream.started", "cam", Duration::from_secs(20));
    assert_eq!(started["data"], serde_json::json!({"stream": "cam"}), "the original shape");
    let push = wait_event(&events, "push.started", "cam", Duration::from_secs(20));
    assert_eq!(push["data"]["protocol"], "rtmp");
    assert!(push["data"]["target"].as_str().unwrap().ends_with("****"), "the key is redacted: {push}");
    wait_event(&events, "stream.started", "copy", Duration::from_secs(20));
    wait_event(&events, "recording.started", "cam", Duration::from_secs(20));

    // A viewer: two seconds of HTTP-TS, then hang up.
    let mut tcp = std::net::TcpStream::connect(("127.0.0.1", s.http)).unwrap();
    tcp.write_all(b"GET /ts/cam.ts HTTP/1.1\r\nHost: x\r\n\r\n").unwrap();
    tcp.set_read_timeout(Some(Duration::from_millis(200))).unwrap();
    let mut buf = [0u8; 65536];
    let until = Instant::now() + Duration::from_secs(2);
    while Instant::now() < until {
        let _ = tcp.read(&mut buf);
    }
    drop(tcp);
    let viewer = wait_event(&events, "viewer.ended", "cam", Duration::from_secs(10));
    assert_eq!(viewer["data"]["protocol"], "http-ts");
    assert!(viewer["data"]["bytes"].as_u64().unwrap() > 0, "{viewer}");
    assert_eq!(viewer["data"]["ip"], "127.0.0.1");

    drop(publisher);
    let ended = wait_event(&events, "stream.ended", "cam", Duration::from_secs(30));
    assert!(ended["data"]["bytes_in"].as_u64().unwrap() > 0, "{ended}");
    let push_end = wait_event(&events, "push.ended", "cam", Duration::from_secs(10));
    assert!(push_end["data"]["error"].is_null() && push_end["data"]["bytes"].as_u64().unwrap() > 0, "{push_end}");
    let rec_end = wait_event(&events, "recording.ended", "cam", Duration::from_secs(10));
    assert!(rec_end["data"]["duration_ms"].as_u64().unwrap() > 0, "{rec_end}");
    assert!(std::path::Path::new(rec_end["data"]["path"].as_str().unwrap()).join("index.m3u8").exists());
    wait_event(&events, "stream.ended", "copy", Duration::from_secs(10));
}
