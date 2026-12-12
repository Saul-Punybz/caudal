//! H.264 → I420 → VMX for one output.
//!
//! 8-bit 4:2:0 H.264 (Baseline, Main, High; CAVLC or CABAC; B-frames)
//! decodes in process with `rusty_h264` (the decoder Caudal's `RustyH264`
//! transcode engine uses), which returns pictures in decode order; they
//! are held by pts and released in display order to a thread of their own
//! that VMX-encodes and sends them, so the next picture decodes while this
//! one encodes (at 1080p60 the two do not fit one core). Other H.264 (High
//! 10, 4:2:2, 4:4:4) goes through ffmpeg: Annex B on stdin, raw I420 at the
//! track's size on stdout, read by a thread of its own. ffmpeg emits
//! pictures in display order, so each one takes the smallest pts not yet
//! emitted.
//!
//! `rusty_h264` decodes on one thread (~80 % of a core at 1080p60), so
//! [`VideoDecode`] can send any H.264 through ffmpeg instead: in software
//! on several threads, or on a hardware decoder (`-hwaccel cuda`, ...).
//! `Auto` (the default) does that above 1080p30.

use std::cmp::Reverse;
use std::collections::{BTreeMap, BinaryHeap};
use std::fs::File;
use std::io::{Read, Write};
use std::sync::mpsc::{self, SyncSender};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
use std::time::Instant;

use caudal_core::{Codec, Frame, TrackInfo};
use caudal_transcode::pipe::FfmpegProcess;
use mp4_atom::{Atom, Avcc};
use open_media_transport::sender::{Sender, VideoParams};
use rusty_h264::{Decoder, YuvFrame};
use vmx_codec::{PixelFormat, Plane};

use super::{AUTO_HW_ABOVE, Ctx, FFMPEG_DECODE_THREADS, OutputStats, VideoDecode, frame_rate};
use crate::time::micros_to_omt;

/// `profile_idc`s `rusty_h264` decodes (8-bit 4:2:0): Baseline, Main,
/// Extended, High.
const RUSTY_PROFILES: [u8; 4] = [66, 77, 88, 100];
/// Pictures held for reordering once the stream has shown B-frames (pts
/// differs from dts); the DPB of any 4:2:0 level-4.x stream at 1080p is
/// at most 4 frames.
const REORDER_DEPTH: usize = 4;
/// Most pts kept for pictures ffmpeg has not emitted yet.
const MAX_PENDING: usize = 64;
/// An access unit delimiter, written after each access unit so ffmpeg's
/// parser knows the unit is complete without waiting for the next one.
const AUD: [u8; 6] = [0, 0, 0, 1, 9, 0xF0];
/// Decoded pictures waiting for the encoder thread: enough to keep it busy
/// while the next one decodes; more would only add latency.
const ENCODE_QUEUE: usize = 2;

/// Frame rate and aspect ratio, shared with ffmpeg's reader thread.
#[derive(Clone, Copy)]
struct Shape {
    rate: (i32, i32),
}

fn params(shape: Shape, width: usize, height: usize) -> VideoParams {
    VideoParams {
        frame_rate_n: shape.rate.0,
        frame_rate_d: shape.rate.1,
        aspect_ratio: width as f32 / height.max(1) as f32,
        // Undefined: receivers pick BT.601 below 720 lines, BT.709 above.
        color_space: 0,
        premultiplied: false,
    }
}

/// Sends one I420 picture (tightly packed planes of an even-sized frame).
fn send_i420(
    sender: &Sender,
    stats: &OutputStats,
    name: &str,
    (w, h): (usize, usize),
    planes: [Vec<u8>; 3],
    pts_us: i64,
    shape: Shape,
) {
    let [y, u, v] = planes;
    let planes = vec![Plane { data: y, stride: w }, Plane { data: u, stride: w / 2 }, Plane { data: v, stride: w / 2 }];
    let frame = match vmx_codec::Frame::from_planes(w, h, PixelFormat::I420, planes) {
        Ok(f) => f,
        Err(e) => {
            tracing::debug!(output = %name, error = %e, "bad I420 picture");
            OutputStats::add(&stats.errors, 1);
            return;
        }
    };
    match sender.send_video(&frame, params(shape, w, h), micros_to_omt(pts_us), &[]) {
        Ok(_) => OutputStats::add(&stats.video_sent, 1),
        Err(e) => {
            tracing::debug!(output = %name, error = %e, "OMT sender refused a picture");
            OutputStats::add(&stats.errors, 1);
        }
    }
}

/// `(width, height)` and the Y, U, V planes of an even-sized picture.
type EvenPlanes = ((usize, usize), [Vec<u8>; 3]);

/// A decoded picture as even-sized, tightly packed I420 planes (VMX needs
/// an even width; 4:2:0 wants an even height). Odd sizes lose their last
/// column/row.
fn even_planes(pic: YuvFrame) -> Option<EvenPlanes> {
    let (w, h) = (pic.width, pic.height);
    let (ew, eh) = (w & !1, h & !1);
    if ew == 0 || eh == 0 {
        return None;
    }
    if (ew, eh) == (w, h) {
        if pic.y.len() < w * h || pic.u.len() < w * h / 4 || pic.v.len() < w * h / 4 {
            return None;
        }
        return Some(((w, h), [pic.y, pic.u, pic.v]));
    }
    let crop = |src: &[u8], stride: usize, cw: usize, ch: usize| -> Option<Vec<u8>> {
        let mut out = Vec::with_capacity(cw * ch);
        for r in 0..ch {
            out.extend_from_slice(src.get(r * stride..r * stride + cw)?);
        }
        Some(out)
    };
    let cstride = w.div_ceil(2);
    let y = crop(&pic.y, w, ew, eh)?;
    let u = crop(&pic.u, cstride, ew / 2, eh / 2)?;
    let v = crop(&pic.v, cstride, ew / 2, eh / 2)?;
    Some(((ew, eh), [y, u, v]))
}

/// A decoded picture for [`EncodeThread`]: its planes, pts in µs and shape.
type Picture = (EvenPlanes, i64, Shape);

/// Sends `pic`, counting the time in `encode_nanos`.
fn send_picture(sender: &Sender, stats: &OutputStats, name: &str, ((size, planes), pts_us, shape): Picture) {
    let t0 = Instant::now();
    send_i420(sender, stats, name, size, planes, pts_us, shape);
    OutputStats::add(&stats.encode_nanos, t0.elapsed().as_nanos() as u64);
}

/// VMX-encodes and sends the pictures `rusty_h264` decodes, in the order
/// given. Sending waits while the queue is full, so a slow encoder backs up
/// the output's queue and the reader skips to the next keyframe, as when
/// both ran on the output's thread.
struct EncodeThread {
    tx: Option<SyncSender<Picture>>,
    thread: Option<JoinHandle<()>>,
}

impl EncodeThread {
    fn start(ctx: &Ctx) -> std::io::Result<Self> {
        let (tx, rx) = mpsc::sync_channel::<Picture>(ENCODE_QUEUE);
        let (sender, stats, name) = (ctx.sender.clone(), ctx.stats.clone(), ctx.name.clone());
        let thread = std::thread::Builder::new().name(format!("omt-out-enc:{}", ctx.name)).spawn(move || {
            for pic in rx {
                send_picture(&sender, &stats, &name, pic);
            }
        })?;
        Ok(EncodeThread { tx: Some(tx), thread: Some(thread) })
    }

    /// Queues `pic`; gives it back if the thread is gone.
    fn send(&self, pic: Picture) -> Result<(), Picture> {
        match &self.tx {
            Some(tx) => tx.send(pic).map_err(|e| e.0),
            None => Err(pic),
        }
    }
}

impl Drop for EncodeThread {
    fn drop(&mut self) {
        // Ends the thread once it has sent what is queued; it holds the
        // sender, which must go before the output's thread drops its own.
        drop(self.tx.take());
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
    }
}

/// The parameter sets and NAL length size of an avcC.
struct AvcConfig {
    profile: u8,
    /// 8-bit 4:2:0 (the avcC extension says so, or has none).
    yuv420_8bit: bool,
    sps: Vec<Vec<u8>>,
    pps: Vec<Vec<u8>>,
    nal_len: usize,
}

fn parse_avcc(init: &[u8]) -> Option<AvcConfig> {
    let mut buf = init;
    let a = Avcc::decode_body(&mut buf).ok()?;
    let nal_len = usize::from(a.length_size);
    if !(1..=4).contains(&nal_len) {
        return None;
    }
    let yuv420_8bit =
        a.ext.as_ref().is_none_or(|e| e.chroma_format == 1 && e.bit_depth_luma == 8 && e.bit_depth_chroma == 8);
    Some(AvcConfig {
        profile: a.avc_profile_indication,
        yuv420_8bit,
        sps: a.sequence_parameter_sets,
        pps: a.picture_parameter_sets,
        nal_len,
    })
}

/// AVCC access unit → Annex B, with the parameter sets in front of
/// keyframes.
fn to_annexb(cfg: &AvcConfig, f: &Frame, out: &mut Vec<u8>) {
    out.clear();
    if f.keyframe {
        for ps in cfg.sps.iter().chain(&cfg.pps) {
            out.extend_from_slice(&[0, 0, 0, 1]);
            out.extend_from_slice(ps);
        }
    }
    let mut rest: &[u8] = &f.data;
    while rest.len() >= cfg.nal_len {
        let len = rest[..cfg.nal_len].iter().fold(0usize, |a, &b| (a << 8) | usize::from(b));
        rest = &rest[cfg.nal_len..];
        if len > rest.len() {
            break;
        }
        out.extend_from_slice(&[0, 0, 0, 1]);
        out.extend_from_slice(&rest[..len]);
        rest = &rest[len..];
    }
}

/// How ffmpeg decodes: with a hardware decoder (`-hwaccel`, the picture
/// downloaded and converted to I420 by ffmpeg) or in software on `threads`
/// (frame threads: each one past the first adds a frame of latency).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct FfmpegMode {
    hwaccel: Option<&'static str>,
    threads: usize,
}

/// ffmpeg's arguments: Annex B H.264 on stdin, raw I420 at `w`x`h` out.
fn decode_args(mode: FfmpegMode, (w, h): (usize, usize)) -> Vec<String> {
    let mut a: Vec<String> = ["-hide_banner", "-loglevel", "error", "-probesize", "32", "-analyzeduration", "0"]
        .iter()
        .map(|s| s.to_string())
        .collect();
    // Not `-fflags nobuffer`: with it ffmpeg held ~64 pictures (2 s) of a
    // piped H.264 stream; without, 4 (the B-frame reorder).
    if let Some(h) = mode.hwaccel {
        a.extend(["-hwaccel".into(), h.to_string()]);
    }
    a.extend(["-threads".into(), mode.threads.max(1).to_string()]);
    for s in ["-f", "h264", "-i", "pipe:0", "-map", "0:v:0", "-fps_mode", "passthrough", "-s"] {
        a.push(s.into());
    }
    a.push(format!("{w}x{h}"));
    for s in ["-pix_fmt", "yuv420p", "-f", "rawvideo", "pipe:1"] {
        a.push(s.into());
    }
    a
}

/// The decoder for `want` (`Auto` already resolved): `None` for
/// `rusty_h264`, else how ffmpeg decodes.
fn ffmpeg_mode(want: VideoDecode, rusty_ok: bool, ffmpeg: Option<&std::path::Path>) -> Option<FfmpegMode> {
    let software = FfmpegMode { hwaccel: None, threads: FFMPEG_DECODE_THREADS };
    match (want, ffmpeg) {
        (VideoDecode::Cpu | VideoDecode::Auto, _) if rusty_ok => None,
        // No ffmpeg: `rusty_h264` if it can, else nothing decodes.
        (_, None) => None,
        // A profile `rusty_h264` lacks, asked for on the CPU: as before.
        (VideoDecode::Cpu | VideoDecode::Auto, _) => Some(FfmpegMode { hwaccel: None, threads: 1 }),
        (VideoDecode::Ffmpeg, _) => Some(software),
        (VideoDecode::Hw, Some(ff)) => {
            Some(caudal_transcode::hw::hwaccel(ff).map_or(software, |h| FfmpegMode { hwaccel: Some(h), threads: 1 }))
        }
    }
}

/// Resolves `Auto` from the track's pixel rate (unknown frame rate: 30).
fn resolve_decode(decode: VideoDecode, track: &TrackInfo) -> VideoDecode {
    if decode != VideoDecode::Auto {
        return decode;
    }
    let Some(v) = track.video else { return VideoDecode::Cpu };
    let fps = v.fps.filter(|f| f.is_finite() && *f > 0.0).unwrap_or(30.0);
    let rate = (f64::from(v.width) * f64::from(v.height) * fps) as u64;
    // 1% slack: 1080p at 30000/1001 or 30.0 stays on the CPU.
    if rate > AUTO_HW_ABOVE + AUTO_HW_ABOVE / 100 { VideoDecode::Hw } else { VideoDecode::Cpu }
}

/// ffmpeg decoding one run of the stream (started at a keyframe).
struct FfmpegDecoder {
    stdin: Option<File>,
    proc: Option<FfmpegProcess>,
    reader: Option<std::thread::JoinHandle<()>>,
    pending: Arc<Mutex<BinaryHeap<Reverse<i64>>>>,
}

impl FfmpegDecoder {
    fn start(
        ctx: &Ctx,
        track: &TrackInfo,
        (w, h): (usize, usize),
        shape: &Arc<Mutex<Shape>>,
        mode: FfmpegMode,
    ) -> std::io::Result<Self> {
        let args = decode_args(mode, (w, h));
        let (proc, stdin, stdout) = ctx.spawn_ffmpeg(&args)?;
        let pending: Arc<Mutex<BinaryHeap<Reverse<i64>>>> = Arc::default();
        // Reading a picture off the pipe and VMX-encoding the previous one
        // overlap (at 2160p60 the two did not fit one thread).
        let encoder = EncodeThread::start(ctx)
            .inspect_err(|e| tracing::warn!(output = %ctx.name, error = %e, "cannot start the VMX encoder thread"))
            .ok();
        let reader = {
            let (sender, stats, name) = (ctx.sender.clone(), ctx.stats.clone(), ctx.name.clone());
            let (pending, shape, track) = (pending.clone(), shape.clone(), track.clone());
            std::thread::Builder::new().name(format!("omt-out-ff:{}", ctx.name)).spawn(move || {
                read_pictures(stdout, (w, h), &track, &pending, &shape, encoder, &sender, &stats, &name)
            })?
        };
        Ok(FfmpegDecoder { stdin: Some(stdin), proc: Some(proc), reader: Some(reader), pending })
    }

    fn write(&mut self, pts: i64, au: &[u8]) -> std::io::Result<()> {
        {
            let mut p = self.pending.lock().expect("poisoned");
            p.push(Reverse(pts));
            if p.len() > MAX_PENDING {
                // ffmpeg dropped pictures: forget the oldest pts.
                p.pop();
            }
        }
        let stdin = self.stdin.as_mut().ok_or_else(|| std::io::Error::other("closed"))?;
        stdin.write_all(au)?;
        stdin.write_all(&AUD)
    }
}

impl Drop for FfmpegDecoder {
    fn drop(&mut self) {
        drop(self.stdin.take());
        // Kills the process group; its stdout closes and the reader ends.
        drop(self.proc.take());
        if let Some(r) = self.reader.take() {
            let _ = r.join();
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn read_pictures(
    mut stdout: File,
    (w, h): (usize, usize),
    track: &TrackInfo,
    pending: &Mutex<BinaryHeap<Reverse<i64>>>,
    shape: &Mutex<Shape>,
    encoder: Option<EncodeThread>,
    sender: &Sender,
    stats: &OutputStats,
    name: &str,
) {
    let (ys, cs) = (w * h, w * h / 4);
    let mut last_pts: Option<i64> = None;
    loop {
        let mut planes = [vec![0u8; ys], vec![0u8; cs], vec![0u8; cs]];
        for p in &mut planes {
            if stdout.read_exact(p).is_err() {
                return;
            }
        }
        let pts = match pending.lock().expect("poisoned").pop() {
            Some(Reverse(p)) => p,
            // More pictures than access units: carry on one frame later.
            None => {
                let s = *shape.lock().expect("poisoned");
                let step = i64::from(track.timescale) * i64::from(s.rate.1) / i64::from(s.rate.0.max(1));
                last_pts.map_or(0, |l| l + step.max(1))
            }
        };
        last_pts = Some(pts);
        let pic = (((w, h), planes), track.to_micros(pts), *shape.lock().expect("poisoned"));
        let queued = match &encoder {
            Some(e) => e.send(pic),
            None => Err(pic),
        };
        if let Err(pic) = queued {
            send_picture(sender, stats, name, pic);
        }
    }
}

// One per output, held for its whole life, like the audio engine: the size
// gap costs nothing. (It only crosses clippy's threshold on Linux, where the
// ffmpeg child process handle is larger.)
#[allow(clippy::large_enum_variant)]
enum Engine {
    Rusty {
        dec: Box<Decoder>,
        /// Decoded pictures by pts, released in display order.
        reorder: BTreeMap<i64, YuvFrame>,
        bframes: bool,
        /// `None` if its thread could not start: pictures are then
        /// encoded on the output's thread.
        encoder: Option<EncodeThread>,
    },
    /// Started at the first keyframe with receivers; `None` while idle.
    /// The flag: `rusty_h264` can take over if ffmpeg cannot start.
    Ffmpeg(Option<FfmpegDecoder>, FfmpegMode, bool),
    /// Logged when chosen; frames are ignored.
    Unsupported,
}

impl Engine {
    /// `rusty_h264` with its VMX encoder thread.
    fn rusty(ctx: &Ctx) -> Self {
        let encoder = EncodeThread::start(ctx)
            .inspect_err(|e| {
                tracing::warn!(output = %ctx.name, error = %e,
                    "cannot start the VMX encoder thread; encoding on the output's thread");
            })
            .ok();
        Engine::Rusty { dec: Box::new(Decoder::new()), reorder: BTreeMap::new(), bframes: false, encoder }
    }
}

/// The video half of one output.
pub(crate) struct VideoOut {
    track: TrackInfo,
    cfg: Option<AvcConfig>,
    engine: Engine,
    /// The decoder must (re)start at a keyframe.
    need_key: bool,
    shape: Arc<Mutex<Shape>>,
    rate_known: bool,
    last_dts: Option<i64>,
    au: Vec<u8>,
}

impl VideoOut {
    pub fn new(track: TrackInfo, ctx: &Ctx) -> Self {
        let cfg = (track.codec == Codec::H264).then(|| parse_avcc(&track.init)).flatten();
        let engine = match (&cfg, track.codec) {
            (_, c) if c != Codec::H264 => {
                tracing::warn!(output = %ctx.name, codec = c.as_str(),
                    "OMT output sends H.264 sources only; this output carries audio only");
                Engine::Unsupported
            }
            (None, _) => {
                tracing::warn!(output = %ctx.name, "H.264 track without a usable avcC; this output carries audio only");
                Engine::Unsupported
            }
            (Some(c), _) => {
                let rusty_ok = RUSTY_PROFILES.contains(&c.profile) && c.yuv420_8bit && !ctx.options.decode_with_ffmpeg;
                let want = resolve_decode(ctx.decode, &track);
                match ffmpeg_mode(want, rusty_ok, ctx.options.ffmpeg.as_deref()) {
                    Some(mode) => {
                        tracing::info!(output = %ctx.name, profile = c.profile, decode = ?ctx.decode,
                            hwaccel = ?mode.hwaccel, threads = mode.threads, "decoding H.264 with ffmpeg");
                        Engine::Ffmpeg(None, mode, rusty_ok)
                    }
                    None if rusty_ok => {
                        if want != VideoDecode::Cpu {
                            tracing::warn!(output = %ctx.name, decode = ?want,
                                "no ffmpeg configured; decoding H.264 in process (one thread)");
                        }
                        Engine::rusty(ctx)
                    }
                    None => {
                        tracing::warn!(output = %ctx.name, profile = c.profile,
                            "this H.264 profile needs ffmpeg ([omt] ffmpeg); this output carries audio only");
                        Engine::Unsupported
                    }
                }
            }
        };
        let fps = track.video.and_then(|v| v.fps).filter(|f| f.is_finite() && *f > 0.0);
        VideoOut {
            shape: Arc::new(Mutex::new(Shape { rate: fps.map_or((30, 1), frame_rate) })),
            rate_known: fps.is_some(),
            track,
            cfg,
            engine,
            need_key: true,
            last_dts: None,
            au: Vec::new(),
        }
    }

    pub fn track(&self) -> &TrackInfo {
        &self.track
    }

    /// Forgets decoder state; the next picture decoded is a keyframe.
    fn idle(&mut self) {
        self.need_key = true;
        match &mut self.engine {
            Engine::Rusty { dec, reorder, .. } => {
                **dec = Decoder::new();
                reorder.clear();
            }
            Engine::Ffmpeg(f, ..) => *f = None,
            Engine::Unsupported => {}
        }
    }

    pub fn push(&mut self, f: &Frame, ctx: &Ctx) {
        let stats = &ctx.stats;
        OutputStats::add(&stats.video_in, 1);
        if matches!(self.engine, Engine::Unsupported) {
            return;
        }
        self.estimate_rate(f.dts);
        if ctx.sender.video_receivers() == 0 {
            if !self.need_key {
                self.idle();
            }
            OutputStats::add(&stats.video_skipped, 1);
            return;
        }
        if self.need_key && !f.keyframe {
            OutputStats::add(&stats.video_skipped, 1);
            return;
        }
        self.need_key = false;
        let Some(cfg) = &self.cfg else { return };
        to_annexb(cfg, f, &mut self.au);
        let t0 = Instant::now();
        match &mut self.engine {
            Engine::Rusty { dec, reorder, bframes, encoder } => {
                *bframes |= f.pts != f.dts;
                let decoded = dec.decode(&self.au);
                OutputStats::add(&stats.encode_nanos, t0.elapsed().as_nanos() as u64);
                match decoded {
                    Ok(Some(pic)) => {
                        reorder.insert(f.pts, pic);
                    }
                    Ok(None) => {}
                    Err(e) => {
                        tracing::debug!(output = %ctx.name, error = ?e, "rusty_h264 decode error; waiting for a keyframe");
                        OutputStats::add(&stats.errors, 1);
                        self.idle();
                        return;
                    }
                }
                let depth = if *bframes { REORDER_DEPTH } else { 0 };
                let shape = *self.shape.lock().expect("poisoned");
                while reorder.len() > depth {
                    let Some((pts, pic)) = reorder.pop_first() else { break };
                    let Some(planes) = even_planes(pic) else { continue };
                    let pic = (planes, self.track.to_micros(pts), shape);
                    let queued = match encoder {
                        Some(e) => e.send(pic),
                        None => Err(pic),
                    };
                    if let Err(pic) = queued {
                        send_picture(&ctx.sender, stats, &ctx.name, pic);
                    }
                }
            }
            Engine::Ffmpeg(slot, mode, rusty_ok) => {
                if slot.is_none() {
                    let size = self.track.video.map(|v| (v.width as usize & !1, v.height as usize & !1));
                    let Some(size) = size.filter(|&(w, h)| w > 0 && h > 0) else {
                        tracing::warn!(output = %ctx.name, "H.264 track without a size; cannot decode it");
                        self.engine = Engine::Unsupported;
                        return;
                    };
                    match FfmpegDecoder::start(ctx, &self.track, size, &self.shape, *mode) {
                        Ok(d) => *slot = Some(d),
                        Err(e) if *rusty_ok => {
                            tracing::warn!(output = %ctx.name, error = %e,
                                "cannot start ffmpeg; decoding in process from the next keyframe");
                            OutputStats::add(&stats.errors, 1);
                            self.engine = Engine::rusty(ctx);
                            self.need_key = true;
                            return;
                        }
                        Err(e) => {
                            tracing::warn!(output = %ctx.name, error = %e, "cannot start ffmpeg; retrying at the next keyframe");
                            OutputStats::add(&stats.errors, 1);
                            self.need_key = true;
                            return;
                        }
                    }
                }
                if let Some(d) = slot
                    && let Err(e) = d.write(f.pts, &self.au)
                {
                    tracing::warn!(output = %ctx.name, error = %e, "ffmpeg stopped; restarting at the next keyframe");
                    OutputStats::add(&stats.errors, 1);
                    self.idle();
                }
            }
            Engine::Unsupported => {}
        }
    }

    /// Takes the frame rate from the first dts step when the track does
    /// not declare one.
    fn estimate_rate(&mut self, dts: i64) {
        if self.rate_known {
            return;
        }
        if let Some(prev) = self.last_dts
            && dts > prev
        {
            let est = f64::from(self.track.timescale) / (dts - prev) as f64;
            let fps = if (1.0..=240.0).contains(&est) { est } else { 30.0 };
            self.shape.lock().expect("poisoned").rate = frame_rate(fps);
            self.rate_known = true;
        }
        self.last_dts = Some(dts);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn odd_pictures_are_cropped_to_even() {
        let pic = YuvFrame {
            width: 5,
            height: 3,
            y: (0..15).collect(),
            u: vec![100, 101, 102, 103, 104, 105],
            v: vec![200, 201, 202, 203, 204, 205],
        };
        let ((w, h), [y, u, v]) = even_planes(pic).unwrap();
        assert_eq!((w, h), (4, 2));
        assert_eq!(y, [0, 1, 2, 3, 5, 6, 7, 8]);
        assert_eq!((u, v), (vec![100, 101], vec![200, 201]));
    }

    fn track(width: u32, height: u32, fps: Option<f64>) -> TrackInfo {
        TrackInfo {
            id: caudal_core::TrackId(0),
            codec: Codec::H264,
            timescale: 90_000,
            init: bytes::Bytes::new(),
            lang: None,
            video: Some(caudal_core::VideoParams { width, height, fps }),
            audio: None,
        }
    }

    #[test]
    fn auto_decodes_on_the_cpu_up_to_1080p30() {
        let auto = |w, h, fps| resolve_decode(VideoDecode::Auto, &track(w, h, fps));
        assert_eq!(auto(1280, 720, Some(60.0)), VideoDecode::Cpu);
        assert_eq!(auto(1920, 1080, Some(30.0)), VideoDecode::Cpu);
        assert_eq!(auto(1920, 1080, Some(29.97)), VideoDecode::Cpu);
        assert_eq!(auto(1920, 1080, None), VideoDecode::Cpu, "unknown rate counts as 30");
        assert_eq!(auto(1920, 1080, Some(50.0)), VideoDecode::Hw);
        assert_eq!(auto(1920, 1080, Some(59.94)), VideoDecode::Hw);
        assert_eq!(auto(3840, 2160, Some(30.0)), VideoDecode::Hw);
        assert_eq!(auto(3840, 2160, None), VideoDecode::Hw);
        for d in [VideoDecode::Cpu, VideoDecode::Ffmpeg, VideoDecode::Hw] {
            assert_eq!(resolve_decode(d, &track(3840, 2160, Some(60.0))), d, "explicit choices stand");
        }
    }

    #[test]
    fn decoder_per_choice() {
        let ff = Some(std::path::Path::new("/nonexistent/caudal-test-ffmpeg"));
        let sw = Some(FfmpegMode { hwaccel: None, threads: FFMPEG_DECODE_THREADS });
        assert_eq!(ffmpeg_mode(VideoDecode::Cpu, true, ff), None, "rusty_h264");
        assert_eq!(ffmpeg_mode(VideoDecode::Cpu, false, ff), Some(FfmpegMode { hwaccel: None, threads: 1 }));
        assert_eq!(ffmpeg_mode(VideoDecode::Ffmpeg, true, ff), sw);
        // No hardware decoder opens with this ffmpeg: threaded software.
        assert_eq!(ffmpeg_mode(VideoDecode::Hw, true, ff), sw);
        // Without ffmpeg only rusty_h264 is left.
        assert_eq!(ffmpeg_mode(VideoDecode::Hw, true, None), None);
        assert_eq!(ffmpeg_mode(VideoDecode::Ffmpeg, false, None), None);
    }

    #[test]
    fn ffmpeg_decode_arguments() {
        let hw = decode_args(FfmpegMode { hwaccel: Some("cuda"), threads: 1 }, (3840, 2160));
        let at = |a: &[String], k: &str| a.iter().position(|s| s == k).map(|i| a[i + 1].clone());
        let input = hw.iter().position(|s| s == "-i").unwrap();
        assert_eq!(at(&hw, "-hwaccel").as_deref(), Some("cuda"));
        assert!(hw.iter().position(|s| s == "-hwaccel").unwrap() < input, "-hwaccel is an input option");
        assert_eq!(at(&hw, "-s").as_deref(), Some("3840x2160"));
        assert_eq!(at(&hw, "-pix_fmt").as_deref(), Some("yuv420p"));
        assert_eq!(hw.last().map(String::as_str), Some("pipe:1"));
        let sw = decode_args(FfmpegMode { hwaccel: None, threads: 4 }, (1920, 1080));
        assert_eq!(at(&sw, "-hwaccel"), None);
        assert_eq!(at(&sw, "-threads").as_deref(), Some("4"));
        assert!(!sw.contains(&"nobuffer".to_string()) && !sw.contains(&"+nobuffer".to_string()));
    }

    #[test]
    fn short_planes_are_refused() {
        let pic = YuvFrame { width: 4, height: 2, y: vec![0; 3], u: vec![0; 2], v: vec![0; 2] };
        assert!(even_planes(pic).is_none());
    }

    #[test]
    fn avcc_to_annexb_prepends_parameter_sets_on_keyframes() {
        let cfg = AvcConfig {
            profile: 66,
            yuv420_8bit: true,
            sps: vec![vec![0x67, 1]],
            pps: vec![vec![0x68, 2]],
            nal_len: 4,
        };
        let mut data = Vec::new();
        data.extend_from_slice(&[0, 0, 0, 2, 0x65, 9]);
        data.extend_from_slice(&[0, 0, 0, 9]); // truncated NAL: ignored
        let f =
            Frame { track: caudal_core::TrackId(0), dts: 0, pts: 0, keyframe: true, data: bytes::Bytes::from(data) };
        let mut out = Vec::new();
        to_annexb(&cfg, &f, &mut out);
        assert_eq!(out, [0, 0, 0, 1, 0x67, 1, 0, 0, 0, 1, 0x68, 2, 0, 0, 0, 1, 0x65, 9]);
    }
}
