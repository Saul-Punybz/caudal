# Transcoding (ABR ladders) and hardware encoding

Every stream matching a `[[transcode.ladder]]` also gets its renditions as
`<name>+<label>` streams, offered together in one LL-HLS multivariant
playlist. One ffmpeg child process per source does it all: one decode,
`split` + scale per rung, one H.264 + one AAC encode per rung, one MPEG-TS
back on stdout (details in `crates/caudal-transcode/NOTES.md`). A rendition
as tall as an H.264/H.265 source (or taller) is skipped: a 1080p ladder rung
on a 1080p source is not produced.

```toml
[transcode]
engine = "ffmpeg"            # or "rusty_h264" (in process, video only)
ffmpeg = "ffmpeg"            # path or a name on PATH
hw = "auto"                  # none (default) | auto | nvenc | qsv | amf | vaapi | videotoolbox

[[transcode.ladder]]
streams = ["main", "cam*"]
[[transcode.ladder.rendition]]
label = "720p"
height = 720
video_kbps = 3000
[[transcode.ladder.rendition]]
label = "480p"
height = 480
video_kbps = 1500
```

## `hw`: hardware encoding

| value | encoder | notes |
|---|---|---|
| `none` (default) | `libx264` `veryfast`, `zerolatency` | software |
| `auto` | the first that passes the test encode | Windows: nvenc, qsv, amf; Linux: nvenc, vaapi, qsv; macOS: videotoolbox |
| `nvenc` | `h264_nvenc` `p4`, `-tune ll`, CBR | NVIDIA. Decode (`-hwaccel cuda`), scaling (`scale_cuda`) and MPEG-2 deinterlacing (`bwdif_cuda`) stay on the GPU too |
| `qsv` | `h264_qsv` `veryfast`, no look-ahead, `async_depth 1` | Intel Quick Sync |
| `amf` | `h264_amf` `lowlatency`, `speed`, CBR | AMD, Windows |
| `vaapi` | `h264_vaapi` CBR | Linux, Intel/AMD (`/dev/dri`); frames uploaded after the CPU scale |
| `videotoolbox` | `h264_videotoolbox` `realtime` | Apple |

- **Checked before use.** When a source starts, the backend (or each
  `auto` candidate) runs a 5-frame test encode with the configured ffmpeg;
  the result is cached for the life of the process. If none passes, the
  log says so once (`transcode: no working hardware encoder; using libx264
  (software)`) and the ladder runs on libx264. `caudal doctor` runs the
  same test and prints the encoder it found (`transcode hw`).
- **Falls back while running.** If ffmpeg dies within 20 s of starting
  with the GPU pipeline (NVENC), the next start decodes and scales on the
  CPU; if it dies again, the next one uses libx264. Each step is logged at
  `warn`. Typical cause: consumer NVIDIA cards cap concurrent NVENC
  sessions (8 on current drivers) and every rung is one session, so only a
  couple of 3-rung ladders fit at once.
- **Same segment alignment as x264.** Every backend gets `-bf 0`,
  `-g`/`-keyint_min` = 2 s of frames, the same
  `-force_key_frames expr:...` every 2 s of media time, forced keyframes as
  IDR (`-forced-idr 1` / `-forced_idr 1`; VA-API and VideoToolbox do so by
  themselves) and no scene-cut keyframes, and the timestamps pass through
  (`-copyts`, `-fps_mode passthrough`), so all rungs cut on the same frames
  and LL-HLS segments line up across renditions. Rate control: CBR at
  `video_kbps` (`-b:v` = `-maxrate`, `-bufsize` 2x), as with x264.
- Everything stays in the ffmpeg child process: a driver fault ends that
  ffmpeg (restarted with backoff), never Caudal.

## Measured (11 Dec 2026)

Windows 11, Ryzen 9 3900XT (24 threads), RTX 3080 (driver 621.47), ffmpeg
9.1. Source: `testsrc2` 1920x1080 60 fps H.264 (x264, 6 Mb/s) + AAC over
RTMP; ladder 1080p/720p/480p, of which Caudal produces 720p and 480p (the
1080p rung is skipped on a 1080p source). 30 s windows on a shared machine.

| `hw` | ffmpeg CPU | caudal.exe | GPU / NVENC / NVDEC | renditions |
|---|---|---|---|---|
| `none` (libx264) | 1.54 cores | 0.07 | 2 % / 0 / 0 | 59.9 fps each, keyframes at the same pts every 2 s |
| `nvenc` (GPU decode + scale) | **0.15 cores** | 0.06 | 14 % / 28 % / 27 % | 59.9 fps each, keyframes (IDR) at the same pts every 2 s |

ffmpeg alone at real time with all three rungs (1080/720/480): libx264
3.95 cores; NVENC with CPU decode and scaling 1.56; NVENC with NVDEC and
`scale_cuda` 0.19. With a hardware encoder, the decode and the three
swscale passes are most of what is left on the CPU, so NVENC keeps them on
the GPU too.

Also found and fixed here: with more than one rung, only the first was
ever published (each rung's demuxer kept only the first video PID the PMT
lists, which belongs to rung 0); a 720p + 480p ladder published `+720p`
alone. See `crates/caudal-transcode/NOTES.md`.
