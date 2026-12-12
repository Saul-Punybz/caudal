//! Hardware video encoding (and, with NVENC, decoding and scaling) for the
//! `Ffmpeg` engine, plus the hardware decoder probe the OMT output uses.
//!
//! Everything stays inside the ffmpeg child process, so a driver fault can
//! only crash ffmpeg, never Caudal. `[transcode] hw` names a backend or
//! `auto`; either way the backend is checked once per ffmpeg binary with a
//! short test encode ([`resolve`], cached), and a backend that fails falls
//! back to libx264 with a warning.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::Mutex;
use std::time::{Duration, Instant};

/// A video encoder backend for the `Ffmpeg` engine.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub enum Hw {
    /// libx264 (software).
    #[default]
    None,
    /// The first backend in [`Hw::candidates`] whose test encode works.
    Auto,
    /// NVIDIA NVENC (`h264_nvenc`); decode and scaling also on the GPU.
    Nvenc,
    /// Intel Quick Sync (`h264_qsv`).
    Qsv,
    /// AMD AMF (`h264_amf`, Windows).
    Amf,
    /// VA-API (`h264_vaapi`, Linux; Intel/AMD).
    Vaapi,
    /// Apple VideoToolbox (`h264_videotoolbox`).
    VideoToolbox,
}

impl Hw {
    /// The `[transcode] hw` spelling.
    pub fn parse(s: &str) -> Option<Hw> {
        Some(match s {
            "none" => Hw::None,
            "auto" => Hw::Auto,
            "nvenc" => Hw::Nvenc,
            "qsv" => Hw::Qsv,
            "amf" => Hw::Amf,
            "vaapi" => Hw::Vaapi,
            "videotoolbox" => Hw::VideoToolbox,
            _ => return None,
        })
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Hw::None => "none",
            Hw::Auto => "auto",
            Hw::Nvenc => "nvenc",
            Hw::Qsv => "qsv",
            Hw::Amf => "amf",
            Hw::Vaapi => "vaapi",
            Hw::VideoToolbox => "videotoolbox",
        }
    }

    /// What `auto` tries on this platform, in order.
    pub fn candidates() -> &'static [Hw] {
        if cfg!(target_os = "macos") {
            &[Hw::VideoToolbox]
        } else if cfg!(windows) {
            &[Hw::Nvenc, Hw::Qsv, Hw::Amf]
        } else {
            &[Hw::Nvenc, Hw::Vaapi, Hw::Qsv]
        }
    }

    /// The ffmpeg encoder name (libx264 for `None`/`Auto`).
    pub fn encoder(self) -> &'static str {
        match self {
            Hw::None | Hw::Auto => "libx264",
            Hw::Nvenc => "h264_nvenc",
            Hw::Qsv => "h264_qsv",
            Hw::Amf => "h264_amf",
            Hw::Vaapi => "h264_vaapi",
            Hw::VideoToolbox => "h264_videotoolbox",
        }
    }

    /// Whether this backend decodes, scales (and deinterlaces) on the GPU
    /// too, keeping frames there (`-hwaccel cuda`, `scale_cuda`). Measured
    /// on an RTX 3080 (1080p60 → 3 rungs): 0.19 cores against 1.56 with
    /// the decode and scaling on the CPU.
    pub fn gpu_pipeline(self) -> bool {
        self == Hw::Nvenc
    }

    /// Options before `-i` (devices, hardware decode).
    pub fn input_args(self, gpu_decode: bool) -> Vec<String> {
        let a: &[&str] = match self {
            Hw::Nvenc if gpu_decode => &[
                "-init_hw_device",
                "cuda=gpu",
                "-filter_hw_device",
                "gpu",
                "-hwaccel",
                "cuda",
                "-hwaccel_device",
                "gpu",
                "-hwaccel_output_format",
                "cuda",
            ],
            Hw::Vaapi => &["-init_hw_device", "vaapi=gpu", "-filter_hw_device", "gpu"],
            _ => &[],
        };
        a.iter().map(|s| s.to_string()).collect()
    }

    /// The first filter of the chain with `gpu_decode`: `hwupload` passes
    /// GPU frames through and uploads the frames the GPU could not decode
    /// (ffmpeg then decodes in software: High 10, 4:2:2 ...), so any input
    /// works.
    pub fn upload_filter(self, gpu_decode: bool) -> Option<&'static str> {
        (self.gpu_pipeline() && gpu_decode).then_some("hwupload")
    }

    /// Scales to `height` and hands the encoder the pixel format it takes.
    pub fn scale_filter(self, height: u32, gpu_decode: bool) -> String {
        match self {
            Hw::Nvenc if gpu_decode => format!("scale_cuda=-2:{height}:format=nv12"),
            Hw::None | Hw::Auto => format!("scale=-2:{height},format=yuv420p"),
            Hw::Vaapi => format!("scale=-2:{height},format=nv12,hwupload"),
            _ => format!("scale=-2:{height},format=nv12"),
        }
    }

    /// The deinterlacer for MPEG-2 sources (interlaced frames only).
    pub fn deinterlace_filter(self, gpu_decode: bool) -> &'static str {
        if self == Hw::Nvenc && gpu_decode {
            "bwdif_cuda=mode=send_frame:deint=interlaced"
        } else {
            "bwdif=mode=send_frame:deint=interlaced"
        }
    }

    /// Encoder options shared by every rung: no B-frames, no scene-cut
    /// keyframes, low latency, and forced keyframes as IDR (the caller adds
    /// `-force_key_frames`, `-g` and the bitrates, as for libx264), so all
    /// rungs cut on the same frames and every segment starts with an IDR.
    pub fn encoder_args(self) -> Vec<String> {
        let a: &[&str] = match self {
            Hw::None | Hw::Auto => {
                &["-c:v", "libx264", "-preset", "veryfast", "-tune", "zerolatency", "-bf", "0", "-sc_threshold", "0"]
            }
            Hw::Nvenc => &[
                "-c:v",
                "h264_nvenc",
                "-preset",
                "p4",
                "-tune",
                "ll",
                "-rc",
                "cbr",
                "-profile:v",
                "high",
                "-bf",
                "0",
                "-no-scenecut",
                "1",
                "-forced-idr",
                "1",
            ],
            Hw::Qsv => &[
                "-c:v",
                "h264_qsv",
                "-preset",
                "veryfast",
                "-profile:v",
                "high",
                "-bf",
                "0",
                "-look_ahead",
                "0",
                "-async_depth",
                "1",
                "-forced_idr",
                "1",
            ],
            Hw::Amf => &[
                "-c:v",
                "h264_amf",
                "-usage",
                "lowlatency",
                "-quality",
                "speed",
                "-rc",
                "cbr",
                "-profile:v",
                "high",
                "-bf",
                "0",
                "-forced_idr",
                "1",
            ],
            // VA-API and VideoToolbox code forced keyframes as IDR.
            Hw::Vaapi => &["-c:v", "h264_vaapi", "-rc_mode", "CBR", "-profile:v", "high", "-bf", "0"],
            Hw::VideoToolbox => &["-c:v", "h264_videotoolbox", "-realtime", "1", "-profile:v", "high", "-bf", "0"],
        };
        a.iter().map(|s| s.to_string()).collect()
    }

    /// The short test encode `resolve` runs.
    fn probe_args(self) -> Vec<String> {
        let mut a: Vec<String> =
            ["-hide_banner", "-nostdin", "-loglevel", "error"].iter().map(|s| s.to_string()).collect();
        a.extend(self.input_args(false));
        a.extend(["-f", "lavfi", "-i", "testsrc2=s=320x240:r=30", "-frames:v", "5", "-vf"].map(String::from));
        a.push(self.scale_filter(240, false));
        a.extend(self.encoder_args());
        a.extend(["-f", "null", "-"].map(String::from));
        a
    }
}

/// How long a probe may take before it counts as failed.
const PROBE_TIMEOUT: Duration = Duration::from_secs(15);

/// Runs `ffmpeg args` with no window, stdin/stdout closed; true if it exits
/// 0 within [`PROBE_TIMEOUT`].
fn run_ok(ffmpeg: &Path, args: &[String]) -> bool {
    let mut cmd = Command::new(ffmpeg);
    cmd.args(args).stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::null());
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        cmd.creation_flags(0x0800_0000); // CREATE_NO_WINDOW
    }
    let Ok(mut child) = cmd.spawn() else { return false };
    let start = Instant::now();
    loop {
        match child.try_wait() {
            Ok(Some(status)) => return status.success(),
            Ok(None) if start.elapsed() < PROBE_TIMEOUT => std::thread::sleep(Duration::from_millis(20)),
            _ => {
                let _ = child.kill();
                let _ = child.wait();
                return false;
            }
        }
    }
}

/// Whether `ffmpeg` encodes with `hw` here (a 5-frame test encode).
/// Blocking; `None` always works (libx264 is checked when it runs).
pub fn probe(ffmpeg: &Path, hw: Hw) -> bool {
    match hw {
        Hw::None => true,
        Hw::Auto => Hw::candidates().iter().any(|&h| probe(ffmpeg, h)),
        h => run_ok(ffmpeg, &h.probe_args()),
    }
}

/// The backend to use for `hw` with this ffmpeg: `hw` itself if its test
/// encode works, the first working candidate for `auto`, else `None`
/// (libx264), logged once. Cached per (ffmpeg, hw); blocking the first
/// time (about a second per backend tried).
pub fn resolve(ffmpeg: &Path, hw: Hw) -> Hw {
    static CACHE: Mutex<Vec<(PathBuf, Hw, Hw)>> = Mutex::new(Vec::new());
    if hw == Hw::None {
        return Hw::None;
    }
    if let Some(&(_, _, r)) = CACHE.lock().expect("poisoned").iter().find(|(p, h, _)| p == ffmpeg && *h == hw) {
        return r;
    }
    let tried: &[Hw] = if hw == Hw::Auto { Hw::candidates() } else { std::slice::from_ref(&hw) };
    let found = tried.iter().copied().find(|&h| probe(ffmpeg, h));
    match found {
        Some(h) => tracing::info!(
            hw = hw.as_str(),
            using = h.as_str(),
            encoder = h.encoder(),
            "transcode: hardware encoder test passed"
        ),
        None => tracing::warn!(hw = hw.as_str(), tried = ?tried.iter().map(|h| h.as_str()).collect::<Vec<_>>(),
            ffmpeg = %ffmpeg.display(), "transcode: no working hardware encoder; using libx264 (software)"),
    }
    let r = found.unwrap_or(Hw::None);
    CACHE.lock().expect("poisoned").push((ffmpeg.to_path_buf(), hw, r));
    r
}

/// Hardware decoders (`-hwaccel` names) tried for the OMT output, in order.
pub fn hwaccel_candidates() -> &'static [&'static str] {
    if cfg!(target_os = "macos") {
        &["videotoolbox"]
    } else if cfg!(windows) {
        &["cuda", "d3d11va"]
    } else {
        &["cuda", "vaapi"]
    }
}

/// The first `-hwaccel` whose device this ffmpeg can open, cached per
/// ffmpeg; `None` if none can. Blocking the first time. ffmpeg itself
/// falls back to software decoding for a stream the device cannot decode.
/// Measured (RTX 3080, decode to I420 on a pipe, 2160p60): `cuda` 0.31
/// cores, `d3d11va` 0.88, software 1.06-1.25.
pub fn hwaccel(ffmpeg: &Path) -> Option<&'static str> {
    static CACHE: Mutex<Option<HashMap<PathBuf, Option<&'static str>>>> = Mutex::new(None);
    if let Some(r) = CACHE.lock().expect("poisoned").as_ref().and_then(|m| m.get(ffmpeg)) {
        return *r;
    }
    let found = hwaccel_candidates().iter().copied().find(|h| {
        let args: Vec<String> = [
            "-hide_banner",
            "-nostdin",
            "-loglevel",
            "error",
            "-init_hw_device",
            h,
            "-f",
            "lavfi",
            "-i",
            "nullsrc=s=64x64",
            "-frames:v",
            "1",
            "-f",
            "null",
            "-",
        ]
        .iter()
        .map(|s| s.to_string())
        .collect();
        run_ok(ffmpeg, &args)
    });
    tracing::info!(ffmpeg = %ffmpeg.display(), hwaccel = ?found, "hardware decoder probe");
    CACHE.lock().expect("poisoned").get_or_insert_default().insert(ffmpeg.to_path_buf(), found);
    found
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn names_round_trip() {
        for h in [Hw::None, Hw::Auto, Hw::Nvenc, Hw::Qsv, Hw::Amf, Hw::Vaapi, Hw::VideoToolbox] {
            assert_eq!(Hw::parse(h.as_str()), Some(h));
        }
        assert_eq!(Hw::parse("cuda"), None);
        assert_eq!(Hw::parse("NVENC"), None, "names are lower case, like every other option");
        assert!(!Hw::candidates().contains(&Hw::Auto) && !Hw::candidates().contains(&Hw::None));
    }

    #[test]
    fn every_backend_forces_idr_without_b_frames() {
        for h in [Hw::None, Hw::Nvenc, Hw::Qsv, Hw::Amf, Hw::Vaapi, Hw::VideoToolbox] {
            let a = h.encoder_args();
            let at = |k: &str| a.iter().position(|s| s == k).map(|i| a[i + 1].as_str());
            assert_eq!(at("-c:v"), Some(h.encoder()), "{h:?}");
            assert_eq!(at("-bf"), Some("0"), "{h:?}: B-frames would break the low-latency cut");
        }
        assert_eq!(Hw::Nvenc.encoder_args().iter().filter(|s| *s == "-forced-idr").count(), 1);
        assert!(Hw::Qsv.encoder_args().contains(&"-forced_idr".to_string()));
        assert!(Hw::Amf.encoder_args().contains(&"-forced_idr".to_string()));
        assert!(Hw::None.encoder_args().contains(&"-sc_threshold".to_string()));
    }

    #[test]
    fn filters_per_backend() {
        assert_eq!(Hw::None.scale_filter(720, false), "scale=-2:720,format=yuv420p");
        assert_eq!(Hw::Nvenc.scale_filter(720, false), "scale=-2:720,format=nv12");
        assert_eq!(Hw::Nvenc.scale_filter(720, true), "scale_cuda=-2:720:format=nv12");
        assert_eq!(Hw::Nvenc.upload_filter(true), Some("hwupload"));
        assert_eq!(Hw::Nvenc.upload_filter(false), None);
        assert_eq!(Hw::Qsv.upload_filter(true), None);
        assert_eq!(Hw::Qsv.scale_filter(480, false), "scale=-2:480,format=nv12");
        assert_eq!(Hw::Vaapi.scale_filter(480, false), "scale=-2:480,format=nv12,hwupload");
        assert!(Hw::Nvenc.deinterlace_filter(true).contains("bwdif_cuda"));
        assert!(!Hw::Nvenc.deinterlace_filter(false).contains("cuda"));
        assert!(Hw::Nvenc.input_args(true).contains(&"cuda".to_string()));
        assert!(Hw::Nvenc.input_args(false).is_empty());
        assert!(Hw::None.input_args(true).is_empty());
        assert!(Hw::Vaapi.input_args(false).contains(&"vaapi=gpu".to_string()));
    }

    #[test]
    fn probe_args_are_a_short_test_encode() {
        let a = Hw::Nvenc.probe_args();
        assert!(a.windows(2).any(|w| w == ["-frames:v", "5"]));
        assert!(a.contains(&"h264_nvenc".to_string()));
        assert_eq!(a.last().map(String::as_str), Some("-"));
    }

    #[test]
    fn a_missing_ffmpeg_falls_back_to_software() {
        let missing = Path::new("/nonexistent/caudal-test-ffmpeg");
        assert_eq!(resolve(missing, Hw::Nvenc), Hw::None);
        assert_eq!(resolve(missing, Hw::Auto), Hw::None);
        assert_eq!(resolve(missing, Hw::None), Hw::None);
        assert_eq!(hwaccel(missing), None);
    }
}
