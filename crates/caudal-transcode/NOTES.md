# caudal-transcode notes

## Process layout (Ffmpeg engine)

One ffmpeg per source, producing every rendition: one decode, `split` +
`scale=-2:<h>,format=yuv420p` per rung, one libx264 (`veryfast`,
`zerolatency`, `-bf 0`, `-g`/`-keyint_min` = 2 s of frames,
`-sc_threshold 0`, plus `-force_key_frames` every 2 s of media time so all
rungs cut on the same frames) and one AAC encode per rung.

- **Input:** stdin. MPEG-TS from `caudal_ts::mux::TsMux` when the source
  audio is AAC (or absent). TsMux drops Opus, so for Opus sources (WHIP) the
  input is a minimal live Matroska stream written by `src/mkv.rs` instead;
  that is how a WHIP source's audio becomes AAC (and Safari-audible).
- **Output:** ONE MPEG-TS on stdout carrying all rungs, one PID per
  elementary stream in output order (`-mpegts_start_pid 0x100`: v0 a0 v1 a1
  ...). The reader routes packets by PID (PAT and PMT to every rung) into one
  `TsDemux` + `Demuxer` per rung. No named pipes, no extra fds, one process
  and one decode per source; the CPU cost is one decode + N encodes. (One
  ffmpeg per rung would be simpler to read but pays N decodes.)
- **Lifetime:** spawned with `process_group(0)`; the whole group is
  SIGKILLed (via `kill -KILL -<pgid>`, no `unsafe`) when the source ends
  (after up to 3 s for ffmpeg to flush), when the task is dropped, and on
  crash. The child is reaped afterwards. Crash while the source is live →
  restart with backoff 0.5 s doubling to 10 s (reset after a 20 s healthy
  run); the rendition streams stay published across restarts. ffmpeg's
  stderr goes to `debug` logs; the last lines are logged at `warn` on a
  crash. The process carries `-metadata service_name=<source>` so operators
  (and the tests) can find it with `pgrep -f "service_name=<source> pipe:1"`.
- **Backpressure:** input goes to a bounded queue; if ffmpeg falls behind,
  the feeder drops frames up to the next source keyframe instead of growing
  memory or stalling the source.

- **Reading rungs:** each rung's packets are fed to its demuxer on the
  first rung's PIDs (`0x100`/`0x101`, `pipe::rung_pid`). The PMT lists every
  rung and `TsDemux` keeps only the first video and audio PID it lists, so
  rungs past the first were silently never published (found 11 Dec 2026:
  a 720p+480p ladder published only `+720p`).

## Hardware encoding (`[transcode] hw`, `src/hw.rs`)

`Hw::{None, Auto, Nvenc, Qsv, Amf, Vaapi, VideoToolbox}`. A source's task
resolves it once (`hw::resolve`, cached per ffmpeg + value, run on the
blocking pool): a 5-frame `testsrc2` 320x240 encode through the same filter
and encoder options; `auto` tries `Hw::candidates()` in order; nothing
working → libx264 with one `warn`. Per backend: encoder options
(`encoder_args`, always `-bf 0` and forced keyframes as IDR), the pixel
format the encoder takes (`nv12` for hardware), input options (VA-API
device; for NVENC `-hwaccel cuda -hwaccel_output_format cuda`) and the scale
filter. NVENC keeps the whole picture path on the GPU: `hwupload` (a no-op
for GPU frames, an upload for what NVDEC could not decode, e.g. 4:2:2),
`bwdif_cuda` for MPEG-2, `scale_cuda=-2:<h>:format=nv12`. The keyframe
cadence (`-g`, `-keyint_min`, `-force_key_frames expr:...` every 2 s) and
`-copyts -fps_mode passthrough` are shared with x264, so rungs stay aligned.
A session that dies within `HEALTHY_RUN` steps down: GPU pipeline → CPU
decode/scale + hardware encode → libx264.

Measured on the Windows PC (Ryzen 9 3900XT, RTX 3080, ffmpeg 9.1), 1080p60
H.264 in, 3 rungs (1080/720/480), ffmpeg alone at real time (`-re`): x264
3.95 cores; NVENC with CPU decode and swscale 1.56; NVENC with
NVDEC + `scale_cuda` 0.19. Through Caudal (720p + 480p; 1080p is skipped
on a 1080p source): ffmpeg 1.54 cores (x264) → 0.15 (NVENC), GPU ~14 %,
NVENC ~28 %, NVDEC ~27 %; keyframes at the same pts on both rungs, every
2 s, IDR.

The process handling, the TS reader, the rendition publisher, the clock
shift and the Matroska writer are public in `src/pipe.rs`
(`caudal_transcode::pipe`), shared with `caudal-omt`'s raw-frame feed.

## Timestamp alignment

Renditions carry the **source's own clock** (same frame → same time), so a
player can switch rungs cleanly:

1. Frames go into ffmpeg shifted onto a private clock: `t - origin + 10 s`,
   where `origin` is the first source frame ever fed (fixed for the life of
   the source, so restarts continue on the same timeline; the 10 s headroom
   keeps slightly older audio from going negative on the 33-bit TS clock).
2. ffmpeg runs with `-copyts -fps_mode passthrough` and the TS muxer with
   `-mpegts_copyts 1 -muxdelay 0 -muxpreload 0`, so output PTS equal input
   PTS exactly (checked: a 21.4 s input comes out at 21.4 s; AAC comes out
   one frame earlier because of encoder priming, ~21 ms).
3. The per-rung `Demuxer` rebases to its first unit's timestamp; we record
   that raw value and add it back, then undo step 1.

The test publishes a source with an arbitrary 123.456789 s offset and checks
every rendition video frame lands within 2 ms of a source frame time (Matroska
input is millisecond-precise, TS input is exact).

## RustyH264 engine

`rusty_h264 = "=0.16.0"`, `default-features = false, features = ["std"]`:
its defaults install a process-wide `#[global_allocator]` (not acceptable in
a library) and pull `rusty_h264-accel` (nasm-built asm; `nasm` is not
installed on this Mac). So this is the pure safe-Rust scalar build.

Pipeline, on one OS thread per source: decode each access unit
(`Decoder::decode`, AVCC → Annex B with SPS/PPS before keyframes) → reorder
by PTS (depth 4 once B-frames are seen) → bilinear scale (`src/scale.rs`, 2x2
box pre-shrink when shrinking over 2x) → one `Encoder` per rung (High/CABAC,
ABR at `video_kbps`, `lookahead = 0`, `scenecut = 0`, no B-frames, IDR forced
every 2 s of source time on all rungs together). Output PTS = the source
picture's PTS. Audio: AAC passes through untouched; other audio codecs are
dropped with an info log (use the Ffmpeg engine for Opus sources). H.265
sources are refused with an error log. Works live: the test transcodes the
256x144 B-frame fixture to 96p in a debug build without dropping a frame.

## Benchmark (18 Sep 2026, this Mac, load ≈ 3)

Same 10 s 1280x720 30 fps clip (`testsrc2`, x264 veryfast, no B-frames,
4 Mb/s) to 640x360 at 1000 kb/s, video only, keyframe every 60 frames. PSNR
with `ffmpeg -lavfi psnr` against the source scaled to 640x360 (bilinear).

| | wall | CPU (user+sys) | CPU% | output | PSNR Y / avg |
|---|---|---|---|---|---|
| ffmpeg libx264 veryfast zerolatency (default threads) | 0.23 s | 1.18 s | ≈ 510% | 1.02 Mb/s | 45.32 / 43.20 dB |
| ffmpeg libx264, 1 thread | 0.38 s | 0.75 s | ≈ 200% | 1.01 Mb/s | 45.40 / 43.26 dB |
| rusty_h264 0.16 scalar (decode + scale + encode, 1 thread) | 2.06 s | 2.04 s | ≈ 100% | 1.00 Mb/s | 40.65 / 39.37 dB |

rusty_h264 per frame: decode 2.00 ms, scale 0.29 ms, encode 4.56 ms
(≈ 146 fps, ≈ 4.9x real time for one 720p source → one 360p rung). Release
build with `CARGO_PROFILE_RELEASE_LTO=thin`.

Reading: rusty_h264 (scalar) costs ≈ 2–3x the CPU of ffmpeg/x264 and gives
≈ 4.7 dB less luma PSNR at the same bitrate (part of the gap is our bilinear
scaler vs ffmpeg's bicubic; both are measured against an ffmpeg-bilinear
reference). It is usable for small ladders where shipping without an ffmpeg
binary matters; ffmpeg stays the default. Its SIMD features were not
measured (they need the global allocator / nasm route above).
