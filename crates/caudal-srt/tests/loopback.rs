//! In-process SRT loopback tests: `caudal_srt::serve` against `rsrt`
//! callers, no external tools, so they run on every platform.

use std::sync::Arc;
use std::time::Duration;

use bytes::Bytes;
use caudal_core::{AudioParams, BufferConfig, Codec, Frame, Registry, TrackId, TrackInfo};
use caudal_srt::{SrtConfig, serve};
use rsrt::{SrtOptions, SrtSocket};

/// Starts `serve` on a free UDP port; retries if another test grabs the
/// probed port first (`serve` then returns at once).
async fn start(registry: Arc<Registry>) -> (u16, tokio::task::JoinHandle<()>) {
    for _ in 0..5 {
        let port = std::net::UdpSocket::bind("127.0.0.1:0").unwrap().local_addr().unwrap().port();
        let cfg = SrtConfig {
            bind: format!("127.0.0.1:{port}").parse().unwrap(),
            latency_ms: 120,
            passphrase: None,
            buffer: BufferConfig::default(),
        };
        let reg = registry.clone();
        let handle = tokio::spawn(async move {
            let _ = serve(cfg, reg).await;
        });
        tokio::time::sleep(Duration::from_millis(200)).await;
        if !handle.is_finished() {
            return (port, handle);
        }
    }
    panic!("SRT listener could not bind a free port in 5 tries");
}

fn aac() -> TrackInfo {
    TrackInfo {
        id: TrackId(0),
        codec: Codec::Aac,
        timescale: 48_000,
        init: Bytes::from_static(&[0x11, 0x90]),
        lang: None,
        video: None,
        audio: Some(AudioParams { sample_rate: 48_000, channels: 2 }),
    }
}

/// Regression: the listener once set rsrt's 3 s data-only
/// `data_idle_timeout`; a viewer never sends data packets (only ACKs), so
/// every `play/...` session was closed 3 s in. It must keep receiving well
/// past that, and past the 5 s peer-idle timeout too.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn play_viewer_stays_connected_past_idle_timeouts() {
    let registry = Registry::new();
    let (port, server) = start(registry.clone()).await;

    let publisher = registry.publish("loop", BufferConfig::default()).unwrap();
    publisher.set_tracks(vec![aac()]).unwrap();
    // One AAC frame per 1024 samples at 48 kHz, in real time.
    let feeder = tokio::spawn(async move {
        let mut tick = tokio::time::interval(Duration::from_micros(21_333));
        for n in 0i64.. {
            tick.tick().await;
            let frame = Frame {
                track: TrackId(0),
                dts: n * 1024,
                pts: n * 1024,
                keyframe: true,
                data: Bytes::from(vec![0x21; 64]),
            };
            if publisher.push(frame).is_err() {
                break;
            }
        }
    });

    let opts = SrtOptions::default().streamid("play/loop");
    let mut viewer = SrtSocket::connect(format!("127.0.0.1:{port}"), opts).await.expect("play connect");
    let start = tokio::time::Instant::now();
    let mut late_bytes = 0usize;
    while start.elapsed() < Duration::from_secs(7) {
        match tokio::time::timeout(Duration::from_secs(2), viewer.recv()).await {
            Ok(Ok(Some(payload))) => {
                if start.elapsed() > Duration::from_secs(6) {
                    late_bytes += payload.len();
                }
            }
            Ok(Ok(None)) => panic!("play session closed after {:?}", start.elapsed()),
            Ok(Err(err)) => panic!("play session failed after {:?}: {err}", start.elapsed()),
            Err(_) => panic!("no media for 2 s at {:?}", start.elapsed()),
        }
    }
    assert!(late_bytes > 0, "viewer received nothing after 6 s");

    feeder.abort();
    server.abort();
}

/// The same data-only timer dropped publishers whose source stalled for a
/// few seconds. A connected publisher (keepalives flowing) that sends no
/// media for longer than that keeps its stream; closing it ends the stream.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn stalled_publisher_keeps_its_stream() {
    let registry = Registry::new();
    let (port, server) = start(registry.clone()).await;

    let opts = SrtOptions::default().streamid("publish/stall");
    let publisher = SrtSocket::connect(format!("127.0.0.1:{port}"), opts).await.expect("publish connect");
    let deadline = tokio::time::Instant::now() + Duration::from_secs(2);
    while registry.get("stall").is_none() {
        assert!(tokio::time::Instant::now() < deadline, "stream never appeared");
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    tokio::time::sleep(Duration::from_millis(4500)).await;
    assert!(registry.get("stall").is_some(), "a stalled but connected publisher lost its stream");

    publisher.close().await.unwrap();
    let closed = tokio::time::Instant::now();
    while registry.get("stall").is_some() {
        assert!(closed.elapsed() < Duration::from_secs(2), "closing the publisher did not end its stream");
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    server.abort();
}
