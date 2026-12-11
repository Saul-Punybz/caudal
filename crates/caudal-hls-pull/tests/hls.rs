//! `[[hls.pull]]` against real HLS: ffmpeg writing a live (or finished)
//! HLS, with MPEG-TS or fMP4 segments, into a temporary directory, served
//! by a small HTTP server in the test.

use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::Arc;
use std::time::Duration;

use axum::extract::{Path as UrlPath, State};
use axum::http::StatusCode;
use caudal_core::{BufferConfig, Codec, Event, Registry, StartAt, TrackKind};
use caudal_hls_pull::{HlsPull, start_pulls};

fn have(bin: &str) -> bool {
    Command::new(bin).arg("-version").output().is_ok_and(|o| o.status.success())
}

/// Serves the files of `dir` over HTTP, as a CDN or origin would.
async fn serve(dir: PathBuf) -> SocketAddr {
    async fn file(State(dir): State<Arc<PathBuf>>, UrlPath(path): UrlPath<String>) -> Result<Vec<u8>, StatusCode> {
        if path.split('/').any(|p| p == "..") {
            return Err(StatusCode::BAD_REQUEST);
        }
        tokio::fs::read(dir.join(path)).await.map_err(|_| StatusCode::NOT_FOUND)
    }
    let app = axum::Router::new().route("/{*path}", axum::routing::get(file)).with_state(Arc::new(dir));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    addr
}

/// Like [`serve`], honouring `Range: bytes=<first>-<last>` with `206
/// Partial Content`, as CDNs do; every `Range` asked for is recorded.
async fn serve_ranges(dir: PathBuf) -> (SocketAddr, Arc<std::sync::Mutex<Vec<String>>>) {
    use axum::http::{HeaderMap, header};
    use axum::response::{IntoResponse, Response};
    type St = (Arc<PathBuf>, Arc<std::sync::Mutex<Vec<String>>>);
    async fn file(State((dir, seen)): State<St>, UrlPath(path): UrlPath<String>, h: HeaderMap) -> Response {
        if path.split('/').any(|p| p == "..") {
            return StatusCode::BAD_REQUEST.into_response();
        }
        let Ok(body) = tokio::fs::read(dir.join(path)).await else { return StatusCode::NOT_FOUND.into_response() };
        let Some(range) = h.get(header::RANGE).and_then(|v| v.to_str().ok()) else { return body.into_response() };
        seen.lock().unwrap().push(range.to_owned());
        let (a, b) = range.strip_prefix("bytes=").and_then(|r| r.split_once('-')).unwrap();
        let (a, b): (usize, usize) = (a.parse().unwrap(), b.parse().unwrap());
        let b = b.min(body.len() - 1);
        let content_range = format!("bytes {a}-{b}/{}", body.len());
        (StatusCode::PARTIAL_CONTENT, [(header::CONTENT_RANGE, content_range)], body[a..=b].to_vec()).into_response()
    }
    let seen = Arc::new(std::sync::Mutex::new(Vec::new()));
    let app = axum::Router::new().route("/{*path}", axum::routing::get(file)).with_state((Arc::new(dir), seen.clone()));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    (addr, seen)
}

/// ffmpeg writing HLS (MPEG-TS segments, or fMP4 ones with `fmp4`);
/// killed on drop.
struct Encoder(Child);

impl Encoder {
    fn start(playlist: &Path, codecs: &[&str], size_rate: &str, live: bool, secs: u32) -> Self {
        Self::start_as(playlist, codecs, size_rate, live, secs, false)
    }

    fn start_as(playlist: &Path, codecs: &[&str], size_rate: &str, live: bool, secs: u32, fmp4: bool) -> Self {
        let mut cmd = Command::new("ffmpeg");
        // Next to the playlist: on Windows, ffmpeg writes a finished fMP4
        // HLS's init.mp4 into its working directory.
        cmd.current_dir(playlist.parent().unwrap());
        cmd.args(["-hide_banner", "-loglevel", "error"]);
        if live {
            cmd.arg("-re");
        }
        let child = cmd
            .args(["-f", "lavfi", "-i"])
            .arg(format!("testsrc2=size={size_rate}"))
            .args(["-f", "lavfi", "-i", "sine=frequency=440:sample_rate=48000"])
            .args(codecs)
            .args(["-t", &secs.to_string(), "-f", "hls", "-hls_time", "1", "-hls_list_size"])
            .arg(if live { "5" } else { "0" })
            .args(if fmp4 { &["-hls_segment_type", "fmp4"][..] } else { &[][..] })
            .arg(playlist)
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .expect("spawn ffmpeg");
        Self(child)
    }

    /// Runs a finished (VOD) HLS to completion.
    fn finished(playlist: &Path, secs: u32) {
        let mut e = Self::start(playlist, H264, "320x240:rate=25", false, secs);
        assert!(e.0.wait().unwrap().success(), "ffmpeg wrote {}", playlist.display());
    }
}

impl Drop for Encoder {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

const H264: &[&str] = &["-c:v", "libx264", "-preset", "veryfast", "-g", "25", "-c:a", "aac"];

async fn wait_for<T>(timeout: Duration, mut f: impl FnMut() -> Option<T>) -> Option<T> {
    let deadline = tokio::time::Instant::now() + timeout;
    loop {
        if let Some(v) = f() {
            return Some(v);
        }
        if tokio::time::Instant::now() >= deadline {
            return None;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

fn codecs(s: &caudal_core::Stream) -> Vec<Codec> {
    s.tracks().iter().map(|t| t.codec).collect()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn live_hls_publishes_and_ends_with_its_source() {
    if !have("ffmpeg") {
        eprintln!("SKIP: ffmpeg not installed");
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    let addr = serve(dir.path().to_owned()).await;
    let registry = Registry::new();
    // The pull starts first: no playlist yet, nothing published.
    let pulls = start_pulls(
        registry.clone(),
        BufferConfig::default(),
        vec![HlsPull { stream: "tv".into(), url: format!("http://{addr}/live/index.m3u8") }],
    );
    std::fs::create_dir(dir.path().join("live")).unwrap();
    tokio::time::sleep(Duration::from_millis(500)).await;
    assert!(registry.get("tv").is_none(), "nothing published before segments");
    let encoder = Encoder::start(&dir.path().join("live/index.m3u8"), H264, "320x240:rate=25", true, 60);

    let stream = wait_for(Duration::from_secs(30), || registry.get("tv")).await.expect("published");
    let ok = wait_for(Duration::from_secs(10), || {
        let c = codecs(&stream);
        (c.contains(&Codec::H264) && c.contains(&Codec::Aac)).then_some(())
    })
    .await;
    assert!(ok.is_some(), "H.264 + AAC: {:?}", codecs(&stream));
    // Past the first segments: new ones keep being fetched as ffmpeg
    // writes them (25 fps video plus audio: well over 50 frames in 4 s).
    tokio::time::sleep(Duration::from_secs(3)).await;
    let before = stream.stats().frames_in;
    assert!(
        wait_for(Duration::from_secs(6), || (stream.stats().frames_in > before + 75).then_some(())).await.is_some(),
        "frames keep arriving: {} then {}",
        before,
        stream.stats().frames_in
    );

    // ffmpeg is killed (no EXT-X-ENDLIST): the playlist stops moving and
    // the stream ends.
    drop(encoder);
    let ended = wait_for(caudal_hls_pull::STALL_MIN + Duration::from_secs(6), || stream.is_ended().then_some(())).await;
    assert!(ended.is_some(), "the stream ended with its source");
    pulls.reload(&registry, Vec::new());
}

/// A master playlist: the highest-bandwidth variant is played (the other
/// one does not exist), and a broadcast feed (MPEG-2 + MP2) comes through.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn master_playlist_picks_the_best_variant_mpeg2_mp2() {
    if !have("ffmpeg") {
        eprintln!("SKIP: ffmpeg not installed");
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    std::fs::create_dir(dir.path().join("hi")).unwrap();
    std::fs::write(
        dir.path().join("master.m3u8"),
        "#EXTM3U\n#EXT-X-STREAM-INF:BANDWIDTH=500000\nmissing/index.m3u8\n\
         #EXT-X-STREAM-INF:BANDWIDTH=6000000,RESOLUTION=640x360\nhi/index.m3u8\n",
    )
    .unwrap();
    let _encoder = Encoder::start(
        &dir.path().join("hi/index.m3u8"),
        &["-c:v", "mpeg2video", "-b:v", "4M", "-g", "15", "-c:a", "mp2"],
        "640x360:rate=30000/1001",
        true,
        60,
    );
    let addr = serve(dir.path().to_owned()).await;
    let registry = Registry::new();
    let _pulls = start_pulls(
        registry.clone(),
        BufferConfig::default(),
        vec![HlsPull { stream: "catv".into(), url: format!("http://{addr}/master.m3u8") }],
    );
    let stream = wait_for(Duration::from_secs(30), || registry.get("catv")).await.expect("published");
    let ok = wait_for(Duration::from_secs(10), || {
        let c = codecs(&stream);
        (c.contains(&Codec::Mpeg2Video) && c.contains(&Codec::Mp2)).then_some(())
    })
    .await;
    assert!(ok.is_some(), "MPEG-2 + MP2: {:?}", codecs(&stream));
}

/// A finished playlist (`EXT-X-ENDLIST`) with an `EXT-X-DISCONTINUITY`
/// between two encodes whose clocks both start at the same time: played
/// out at its own pace on one monotonic timeline, then the stream ends and
/// is not replayed.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn endlist_with_a_discontinuity() {
    if !have("ffmpeg") {
        eprintln!("SKIP: ffmpeg not installed");
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    for side in ["a", "b"] {
        std::fs::create_dir(dir.path().join(side)).unwrap();
        Encoder::finished(&dir.path().join(format!("{side}/index.m3u8")), 3);
    }
    // a's segments, a discontinuity, b's segments, the end.
    let mut joined = String::from("#EXTM3U\n#EXT-X-VERSION:3\n#EXT-X-TARGETDURATION:1\n#EXT-X-MEDIA-SEQUENCE:0\n");
    for side in ["a", "b"] {
        if side == "b" {
            joined.push_str("#EXT-X-DISCONTINUITY\n");
        }
        let text = std::fs::read_to_string(dir.path().join(format!("{side}/index.m3u8"))).unwrap();
        let mut lines = text.lines();
        while let Some(l) = lines.next() {
            if l.starts_with("#EXTINF") {
                joined.push_str(&format!("{l}\n{side}/{}\n", lines.next().unwrap()));
            }
        }
    }
    joined.push_str("#EXT-X-ENDLIST\n");
    std::fs::write(dir.path().join("joined.m3u8"), &joined).unwrap();

    let addr = serve(dir.path().to_owned()).await;
    let registry = Registry::new();
    let started = std::time::Instant::now();
    let _pulls = start_pulls(
        registry.clone(),
        BufferConfig::default(),
        vec![HlsPull { stream: "vod".into(), url: format!("http://{addr}/joined.m3u8") }],
    );
    let stream = wait_for(Duration::from_secs(20), || registry.get("vod")).await.expect("published");
    let mut viewer = stream.subscribe(StartAt::Oldest);
    let mut video_dts = Vec::new();
    let mut video_track = None;
    let collected = tokio::time::timeout(Duration::from_secs(30), async {
        loop {
            match viewer.recv().await {
                Event::TracksChanged => {
                    video_track = viewer.tracks().into_iter().find(|t| t.kind() == TrackKind::Video).map(|t| t.id);
                }
                Event::Frame(f) if Some(f.track) == video_track => video_dts.push(f.dts),
                Event::End => break,
                _ => {}
            }
        }
    })
    .await;
    assert!(collected.is_ok(), "the stream ended after EXT-X-ENDLIST");
    assert!(stream.is_ended());
    // 6 s of 1 s segments, fed at most two target durations ahead (the
    // last one no sooner than 3 s after the first); the stream ends once
    // they have played out, 6 s after the first.
    assert!(started.elapsed() >= Duration::from_millis(5900), "paced, not dumped at once: {:?}", started.elapsed());
    assert!(video_dts.len() > 100, "both encodes' video (150 frames): {}", video_dts.len());
    assert!(video_dts.windows(2).all(|w| w[1] > w[0]), "one monotonic timeline across the discontinuity");
    let span = (video_dts.last().unwrap() - video_dts[0]) as f64 / 90_000.0;
    assert!((5.0..6.5).contains(&span), "6 s of media end to end: {span} s");
    // Not replayed: the playlist still ends with EXT-X-ENDLIST.
    tokio::time::sleep(Duration::from_secs(3)).await;
    assert!(registry.get("vod").is_none_or(|s| Arc::ptr_eq(&s, &stream)), "not published again");
}

/// ffmpeg's fMP4 HLS (`-hls_segment_type fmp4`: `EXT-X-MAP` init.mp4 and
/// `.m4s` segments), live: H.264 + AAC published from the init segment,
/// new segments keep coming, the video timeline only moves forward.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn ffmpeg_fmp4_live_h264_aac() {
    if !have("ffmpeg") {
        eprintln!("SKIP: ffmpeg not installed");
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    std::fs::create_dir(dir.path().join("live")).unwrap();
    let _encoder = Encoder::start_as(&dir.path().join("live/index.m3u8"), H264, "320x240:rate=25", true, 60, true);
    let addr = serve(dir.path().to_owned()).await;
    let registry = Registry::new();
    let _pulls = start_pulls(
        registry.clone(),
        BufferConfig::default(),
        vec![HlsPull { stream: "cmaf".into(), url: format!("http://{addr}/live/index.m3u8") }],
    );
    let stream = wait_for(Duration::from_secs(30), || registry.get("cmaf")).await.expect("published");
    assert_eq!(codecs(&stream), [Codec::H264, Codec::Aac], "tracks announced with the publish");
    let mut viewer = stream.subscribe(StartAt::Oldest);
    let video = viewer.tracks().into_iter().find(|t| t.kind() == TrackKind::Video).unwrap();
    let mut dts = Vec::new();
    let mut keys = 0;
    let _ = tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            if let Event::Frame(f) = viewer.recv().await
                && f.track == video.id
            {
                keys += usize::from(f.keyframe);
                dts.push(f.dts);
            }
        }
    })
    .await;
    assert!(dts.len() > 100, "4+ s of 25 fps video: {}", dts.len());
    assert!(keys >= 3, "a keyframe a second (GOP 25): {keys}");
    assert!(dts.windows(2).all(|w| w[1] > w[0]), "monotonic across segments");
    let span = (dts.last().unwrap() - dts[0]) as f64 / f64::from(video.timescale);
    assert!((span - (dts.len() - 1) as f64 / 25.0).abs() < 0.05, "25 fps on the track's own timescale: {span} s");
}

/// ffmpeg's `-hls_flags single_file`: one file per rendition, every
/// segment (and the fMP4 init segment) an `EXT-X-BYTERANGE` of it, as in
/// Apple's examples. TS and fMP4 from a server that honours `Range`, fMP4
/// again from one that ignores it (200 and the whole file): each publishes
/// H.264 + AAC, plays the 3 s to the end, and ends.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn single_file_byte_ranges() {
    if !have("ffmpeg") {
        eprintln!("SKIP: ffmpeg not installed");
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    for (name, fmp4) in [("ts", false), ("fmp4", true)] {
        let status = Command::new("ffmpeg")
            .args(["-hide_banner", "-loglevel", "error", "-f", "lavfi", "-i", "testsrc2=size=320x240:rate=25"])
            .args(["-f", "lavfi", "-i", "sine=frequency=440:sample_rate=48000"])
            .args(H264)
            .args(["-t", "3", "-f", "hls", "-hls_time", "1", "-hls_list_size", "0", "-hls_flags", "single_file"])
            .args(if fmp4 { &["-hls_segment_type", "fmp4"][..] } else { &[][..] })
            .arg(dir.path().join(format!("{name}.m3u8")))
            .status()
            .unwrap();
        assert!(status.success(), "ffmpeg wrote {name}.m3u8");
        let text = std::fs::read_to_string(dir.path().join(format!("{name}.m3u8"))).unwrap();
        assert!(text.contains("#EXT-X-BYTERANGE:"), "{text}");
        assert_eq!(fmp4, text.contains("BYTERANGE=\""), "fMP4: the init segment is a range too: {text}");
    }
    let (ranged, seen) = serve_ranges(dir.path().to_owned()).await;
    let plain = serve(dir.path().to_owned()).await;
    let registry = Registry::new();
    let mut published = registry.subscribe_publishes();
    let pulls = [("ts", ranged, "ts"), ("fmp4", ranged, "fmp4"), ("fmp4-200", plain, "fmp4")];
    let _pulls = start_pulls(
        registry.clone(),
        BufferConfig::default(),
        pulls
            .iter()
            .map(|(stream, addr, file)| HlsPull { stream: (*stream).into(), url: format!("http://{addr}/{file}.m3u8") })
            .collect(),
    );
    let mut watched = Vec::new();
    for _ in 0..pulls.len() {
        let stream = tokio::time::timeout(Duration::from_secs(20), published.recv()).await.expect("published").unwrap();
        let viewer = stream.subscribe(StartAt::Oldest);
        watched.push(tokio::spawn(async move {
            let mut viewer = viewer;
            let mut per_track = std::collections::HashMap::new();
            let ended = tokio::time::timeout(Duration::from_secs(20), async {
                loop {
                    match viewer.recv().await {
                        Event::Frame(f) => *per_track.entry(f.track).or_insert(0usize) += 1,
                        Event::End => break,
                        _ => {}
                    }
                }
            })
            .await
            .is_ok();
            let video = stream
                .tracks()
                .iter()
                .find(|t| t.kind() == TrackKind::Video)
                .map_or(0, |t| per_track.get(&t.id).copied().unwrap_or(0));
            let mut announced = codecs(&stream);
            announced.sort_by_key(|c| format!("{c:?}"));
            (stream.name().to_owned(), announced, video, ended)
        }));
    }
    let mut names = Vec::new();
    for w in watched {
        let (name, announced, video, ended) = w.await.unwrap();
        assert!(ended, "{name}: ended after EXT-X-ENDLIST");
        assert_eq!(announced, [Codec::Aac, Codec::H264], "{name}");
        // TS announces its tracks once both have been seen (ffmpeg's first
        // audio PES comes about a second in); frames before that are not
        // kept. fMP4's come with the init segment.
        let min = if name == "ts" { 45 } else { 70 };
        assert!(video >= min, "{name}: 3 s of 25 fps video: {video}");
        names.push(name);
    }
    names.sort();
    assert_eq!(names, ["fmp4", "fmp4-200", "ts"]);
    let seen = seen.lock().unwrap();
    assert!(seen.len() >= 7, "three TS + one init + three fMP4 ranges asked with Range: {seen:?}");
}

/// A finished fMP4 HLS with H.265 (`hvc1`) + Opus: both announced, played
/// to the end, then the stream ends.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn ffmpeg_fmp4_vod_h265_opus() {
    if !have("ffmpeg") {
        eprintln!("SKIP: ffmpeg not installed");
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    let codecs_args =
        ["-c:v", "libx265", "-preset", "ultrafast", "-x265-params", "keyint=25:log-level=error", "-tag:v", "hvc1"];
    let mut e = Encoder::start_as(
        &dir.path().join("index.m3u8"),
        &[&codecs_args[..], &["-c:a", "libopus"][..]].concat(),
        "320x240:rate=25",
        false,
        3,
        true,
    );
    assert!(e.0.wait().unwrap().success(), "ffmpeg wrote the H.265 + Opus HLS");
    let addr = serve(dir.path().to_owned()).await;
    let registry = Registry::new();
    // Three 1 s segments are fed within a second: watch for the publish
    // rather than poll for it.
    let mut published = registry.subscribe_publishes();
    let _pulls = start_pulls(
        registry.clone(),
        BufferConfig::default(),
        vec![HlsPull { stream: "hevc".into(), url: format!("http://{addr}/index.m3u8") }],
    );
    let stream = tokio::time::timeout(Duration::from_secs(20), published.recv()).await.expect("published").unwrap();
    let mut viewer = stream.subscribe(StartAt::Oldest);
    let mut frames = [0usize; 2];
    let mut announced = Vec::new();
    let ended = tokio::time::timeout(Duration::from_secs(20), async {
        loop {
            match viewer.recv().await {
                Event::TracksChanged => announced = viewer.tracks().iter().map(|t| t.codec).collect(),
                Event::Frame(f) => frames[f.track.0 as usize] += 1,
                Event::End => break,
                _ => {}
            }
        }
    })
    .await;
    assert!(ended.is_ok(), "ended after EXT-X-ENDLIST");
    assert_eq!(announced, [Codec::H265, Codec::Opus]);
    assert!(frames[0] >= 70, "3 s of 25 fps H.265: {}", frames[0]);
    assert!(frames[1] >= 140, "3 s of 20 ms Opus packets: {}", frames[1]);
}
