# Open Media Transport (OMT)

OMT is an open, low-latency video protocol for local networks (the one vMix
and the OBS OMT plugin speak): VMX-compressed video, float audio and XML
metadata over TCP, sources found by mDNS (`_omt._tcp`) or a discovery server.
Milestone 12 adds it to Caudal in both directions:

- **`[[omt.pull]]`**: receive an OMT source and publish it as a normal Caudal
  stream. VMX is decoded in Rust (`vmx-codec`); ffmpeg, run as a separate
  process, encodes H.264 + AAC. From there the stream goes wherever any
  stream goes: LL-HLS, WebRTC, SRT, RTMP restream, recording, transcode.
- **`[[omt.output]]`**: send any H.264 stream (an ingest or a transcode
  rendition, `name+label`) out as an OMT source that vMix/OBS can pick.
- A source list (`GET /api/v1/omt/sources`), per-stream OMT fields in the
  stream API, `caudal_omt_*` metrics, tally both ways, and live reload.
- Management from the API and the dashboard: add or remove a pull
  (`POST/DELETE /api/v1/pulls`, by source name or `omt://` address) and an
  output (`GET/POST/DELETE /api/v1/omt/outputs`). The dashboard's Ingest
  page lists the sources on the network with an **Add** button each, plus
  an "Add by address" field and the OMT pulls with their live status; a
  stream's Outputs tab has an **OMT output** card to enable or disable it.

The protocol crates (`open-media-transport`, `vmx-codec`) are our own, MIT OR
Apache-2.0, pure Rust, pinned to a commit of
[Saul-Punybz/open-media-transport](https://github.com/Saul-Punybz/open-media-transport)
while M12 is developed (crates.io before a release).

## Config

```toml
[omt]
# ffmpeg = "ffmpeg"                   # default: [transcode] ffmpeg
# discovery_server = "omt://10.0.0.2" # omt://host[:port] (6399); absent = mDNS only
# interfaces = ["en0"]                # mDNS only on these (name or address); empty = all
# exclude_interfaces = ["bridge100"]

[[omt.pull]]
stream = "cam1"
source = "STUDIO-PC (Camera 1)"      # full name, as /api/v1/omt/sources lists it
quality = "high"                     # default | low | medium | high (a suggestion to the sender)
video_kbps = 6000                    # H.264 bitrate published (default 6000)
audio_kbps = 128                     # AAC bitrate (default 128)

[[omt.pull]]
stream = "cam2"
url = "omt://10.0.0.7:6400"          # an address instead of a name
allowed_sources = ["10.0.0.0/24"]

[[omt.output]]
stream = "program"                   # any H.264 stream, or a rendition "program+720p"
name = "Caudal Program"              # announced as "MACHINE (Caudal Program)"
quality = "default"                  # default follows what receivers ask for
encoder_threads = 0                  # VMX encoder threads; 0 = half the hardware threads, 1-8
decode = "auto"                      # cpu | ffmpeg | hw | auto (in process up to 1080p30, hw above)
```

### `[omt]`

| key | default | |
|---|---|---|
| `ffmpeg` | `[transcode] ffmpeg` | The ffmpeg every pull runs. `caudal doctor` checks it when a pull exists. |
| `discovery_server` | none | `omt://host[:port]` (port 6399 when absent). Sources are found through it and outputs register with it instead of announcing over mDNS; mDNS browsing stays on. For networks without multicast. |
| `interfaces` | all | mDNS only on these interfaces: names (`en0`, `eth1`) or an address on the interface. Loopback is never used. |
| `exclude_interfaces` | none | Never use these for mDNS. |

All pulls and outputs share **one** discovery (one mDNS responder, one
directory of sources). It starts when something needs it: a pull by name or
any output (at startup or on a reload), or the first
`GET /api/v1/omt/sources`. A server with no OMT config never opens the mDNS
socket. If it cannot start (no multicast-capable interface, a bad server
host), the error is logged, pulls by `url` still work, and the next use
tries again.

### `[[omt.pull]]`

| key | default | |
|---|---|---|
| `stream` | required | Stream name to publish. Unique among pulls of every kind (`[[rtsp.pull]]`, `[[srt.pull]]`, ...), and not also a `[[channel]]` or `[[failover]]` stream. |
| `source` / `url` | one required | `source`: the full name `MACHINE (Name)`. `url`: `omt://host:port`. Exactly one. |
| `quality` | `default` | Suggested to the sender with the video subscription. |
| `video_kbps` | 6000 | 100..=200000. |
| `audio_kbps` | 128 | 16..=1024. |
| `follow_redirects` | `false` | Follow a redirect the source sends (OMT §9). `false`: none is followed; `true`: every one is (libomtnet's behaviour). |
| `allowed_sources` | any | CIDRs (a bare address is one host) the pull may connect to. A `url` with a literal IP outside them is a config error; for names, see Security: **not enforced yet**. |

What a pull does, briefly (details in `crates/caudal-omt/src/ingest.rs`):
one thread per pull; the newest picture is decoded and older queued ones
dropped when behind (VMX is intra-only, any picture can go); a full ffmpeg
queue drops rather than blocks. A short source outage (under 5 s) keeps the
stream published and re-anchors the clock; longer ends it, and the next
frame publishes it again. Tally goes to the source: program while the
stream has viewers, preview while it is published.

### `[[omt.output]]`

| key | default | |
|---|---|---|
| `stream` | required | Any stream, renditions included. H.264 8-bit 4:2:0 and AAC-LC/Opus decode in-process; other H.264 and AAC go through ffmpeg (`[omt] ffmpeg`, else `[transcode] ffmpeg`). The same stream may go out under several names. |
| `name` | required | 1-128 characters, no parentheses or control characters, unique among outputs. |
| `quality` | `default` | VMX encoder quality; `default` follows receivers' suggestions. |
| `encoder_threads` | 0 | 0..=64; 0 picks half the machine's hardware threads, 1 to 8 (the sender fixes the count before the frame size is known). |
| `bind` | all interfaces | Listen on this address only. |
| `allow` | any | CIDRs receivers may connect from. **Not enforced yet.** |
| `max_connections` | 128 (the OMT library's cap) | 1..=1000 receiver connections at once; more are closed as they arrive. |
| `decode` | `auto` | Where H.264 is decoded before the VMX encode. `cpu`: in process (`rusty_h264`, one thread, lowest latency; ffmpeg only for profiles it lacks). `ffmpeg`: an ffmpeg process, software, 4 threads (each thread past the first adds a frame of latency). `hw`: an ffmpeg process on the first hardware decoder that opens (`-hwaccel cuda`, then `d3d11va` on Windows; `cuda`, `vaapi` on Linux; `videotoolbox` on macOS), software if none does. `auto`: `cpu` up to 1920x1080 at 30 fps (pixels per second; unknown frame rate counts as 30), `hw` above. Without ffmpeg everything `rusty_h264` can decode stays in process. `caudal doctor` prints the hardware decoder found (`omt output decode`). |

#### Decode at 1080p60 and 2160p60

`rusty_h264` decodes a picture on one thread, so one output tops out around
1080p60 (that thread near 80 % of a core with real content) and cannot do
2160p60. `decode = "auto"` moves anything above 1080p30 to ffmpeg; ffmpeg's
raw I420 comes back on a pipe and is VMX-encoded on a thread of its own
while the next picture is read. Measured on the Windows PC (Ryzen 9 3900XT,
RTX 3080, ffmpeg 9.1), `testsrc2` H.264 over RTMP into one output, one
`omt recv` receiver, 20 s:

| source | `decode` | caudal.exe | ffmpeg | GPU / NVDEC | received | dropped |
|---|---|---|---|---|---|---|
| 1080p60 | before (in process) | 1.13 cores, decode thread 48 % | - | - | 60 fps | 0 |
| 1080p60 | `cpu` | 1.28, decode thread 57 % | - | - | 60 fps | 0 |
| 1080p60 | `auto` (= `hw`, cuda) | 0.61, busiest thread 8 % | 0.19 | 13 % / 17 % | 60 fps | 0 |
| 1080p60 | `ffmpeg` (4 threads) | 0.89 | 0.48 | - | 60 fps | 0 |
| 2160p60 | before (in process) | 2.29, decode thread 97 % | - | - | 31-36 fps | 653 in 20 s |
| 2160p60 | `cpu` | 2.14, decode thread 99 % | - | - | 27-31 fps | 697 |
| 2160p60 | `auto` (= `hw`, cuda) | 2.6-2.9 | 1.0-1.1 | 24 % / 52 % | 60 fps | 0 |
| 2160p60 | `ffmpeg` (4 threads) | 2.4-3.3 | 1.5-1.8 | - | 60 fps | 0 |

At 2160p60 the rest of the cost is the VMX encode (receiver side: ~300
Mbit/s) and the raw picture on the pipe (~750 MB/s; a Windows pipe moved
about 80 fps of 2160p I420 at most here, so there is little headroom). One
`hw` run of three, with other builds running on the machine, got 51-54 fps;
before the pipe read and the VMX encode were split onto two threads both
ffmpeg modes got 52-56 fps. `hw` has no frame-thread latency (software
ffmpeg with 4 threads holds up to 3 more pictures: 50 ms at 60 fps), which
is why `auto` picks it. The hardware decoder is probed when the output
starts, so the first receiver does not wait for the probe.

### Reload

`POST /api/v1/config/reload` (or SIGHUP) applies `[[omt.pull]]`,
`[[omt.output]]` and the pulls' ffmpeg live: an unchanged pull or output
keeps running untouched, removed ones stop (a pull's stream ends, an
output's source is withdrawn), changed or new ones start. The reload report
lists them as `omt.pull` / `omt.output`. The discovery keys
(`discovery_server`, `interfaces`, `exclude_interfaces`) apply live only
while discovery has not started; after that they are reported under
`requires_restart` as `omt.discovery`.

## API

`GET /api/v1/omt/sources` (behind `[admin]` login like the rest of
`/api/v1`): the sources discovered now, sorted by name. The first call that
starts discovery waits 1.5 s for answers.

```json
[{"name": "STUDIO-PC (Camera 1)", "host": "studio-pc.local.", "port": 6400,
  "addresses": ["192.168.1.20"], "url": "omt://192.168.1.20:6400"}]
```

`name` is what `source` takes, `url` what `url` takes. 503 with
`{"error": ...}` when discovery cannot start.

`GET /api/v1/streams/{name}` (and each entry of `/api/v1/streams`) gains an
`omt` object on streams a pull publishes or an output sends; other streams
are unchanged:

```json
"omt": {
  "pull": {"source": "STUDIO-PC (Camera 1)", "connected": true,
           "video_in": 3600, "audio_in": 3600, "bytes_in": 214000000,
           "reconnects": 0, "publishes": 1,
           "dropped": {"behind": 0, "busy": 0, "decode": 0, "invalid": 0, "queue_full": 0, "timing": 0},
           "tally": {"preview": true, "program": true}},
  "outputs": [{"name": "Caudal Program", "full_name": "CAUDAL-HOST (Caudal Program)",
               "url": "omt://CAUDAL-HOST:6401", "receivers": 1, "frames_sent": 3600,
               "dropped": {...}, "tally": {"preview": false, "program": true}}]
}
```

### Adding and removing pulls and outputs

These edit `caudal.toml` and apply it, like the other pull and push routes
(`docs/STREAM-API.md`): the file is changed with its comments and layout
kept, validated exactly as at startup, written atomically, then reloaded.
A refused edit never touches the file. Success is `200` with the reload
report (`{"applied": [...], "restarted": [...], "requires_restart": [...]}`;
`omt.pull` / `omt.output` in `applied`). Errors are `{"error": "..."}`:
`400` invalid (bad stream name, stream already pulled, a name with
parentheses...), `409` the same entry exists (or no `--config` file to
edit), `404` nothing to remove. Behind the `[admin]` login and its CSRF
check like the rest of the management API.

**Pull** — `POST /api/v1/pulls` with `stream` and either `source` (the full
name from `/api/v1/omt/sources`; the pull follows the source if its address
changes) or `url` (`omt://host:port`; any other pull scheme works too and
goes to its own section):

```sh
curl -X POST http://127.0.0.1:8080/api/v1/pulls -H 'content-type: application/json' \
  -d '{"stream": "vmix", "source": "STUDIO-PC (vMix - Output 1)"}'
curl -X POST http://127.0.0.1:8080/api/v1/pulls -H 'content-type: application/json' \
  -d '{"stream": "cam2", "url": "omt://10.0.0.7:6400"}'
```

`GET /api/v1/pulls` lists OMT pulls with the others, `section`
`"[[omt.pull]]"` and `url` the address or the source name:

```json
{"stream": "vmix", "url": "STUDIO-PC (vMix - Output 1)", "section": "[[omt.pull]]",
 "on_demand": false, "state": "live", "viewers": 0}
```

`DELETE /api/v1/pulls/{stream}` removes it (`?url=` narrows to one entry; it
matches the source name too):

```sh
curl -X DELETE http://127.0.0.1:8080/api/v1/pulls/vmix
```

**Output** — `POST /api/v1/omt/outputs` with `stream` and `name`
(announced as `MACHINE (name)`), optionally `quality` (`default`, `low`,
`medium`, `high`) and `encoder_threads` (0-64):

```sh
curl -X POST http://127.0.0.1:8080/api/v1/omt/outputs -H 'content-type: application/json' \
  -d '{"stream": "program", "name": "Caudal Program", "encoder_threads": 8}'
```

`GET /api/v1/omt/outputs` lists every `[[omt.output]]` with its live
`status` (the same object as the stream API's `omt.outputs[]`; `null`
until it runs):

```json
[{"stream": "program", "name": "Caudal Program", "quality": "default", "encoder_threads": 8,
  "status": {"name": "Caudal Program", "full_name": "CAUDAL-HOST (Caudal Program)",
             "url": "omt://CAUDAL-HOST:6401", "receivers": 1, "frames_sent": 3600,
             "dropped": {...}, "tally": {"preview": false, "program": true}}}]
```

`DELETE /api/v1/omt/outputs/{stream}` removes the stream's outputs;
`?name=` only the one with that name:

```sh
curl -X DELETE 'http://127.0.0.1:8080/api/v1/omt/outputs/program?name=Caudal%20Program'
```

Other keys (`quality`, `video_kbps`, `follow_redirects`, `allowed_sources`
for pulls; `bind`, `allow`, `max_connections` for outputs) are set in the
file; an entry edited by hand is listed and removed by the API like any
other.

## Metrics

Pulls are labelled `stream`; outputs `stream` and `output` (the source name).

| metric | type | |
|---|---|---|
| `caudal_omt_frames_in_total{stream,kind}` | counter | Frames received, `kind` = `video` / `audio`. |
| `caudal_omt_bytes_in_total{stream}` | counter | Bytes received. |
| `caudal_omt_reconnects_total{stream}` | counter | Reconnections after the first connect. |
| `caudal_omt_publishes_total{stream}` | counter | Times the pull (re)published its stream. |
| `caudal_omt_connected{stream}` | gauge | 1 while connected. |
| `caudal_omt_frames_out_total{stream,output}` | counter | Video frames sent. |
| `caudal_omt_receivers{stream,output}` | gauge | Video receivers now. |
| `caudal_omt_tally{direction,stream,[output,]state}` | gauge | 1 while on `preview`/`program`: for a pull what Caudal tells the source, for an output what receivers tell Caudal. |
| `caudal_omt_frames_dropped_total{direction,stream,[output,]reason}` | counter | Pull reasons: `behind`, `queue_full`, `decode`, `invalid`, `timing`, `busy`. |

## Security

**OMT has no authentication and no encryption.** Anyone who can reach a
sender's port can watch it; anyone who can reach a receiver's source can
feed it; mDNS answers anyone on the segment. It is a trusted-LAN protocol,
like NDI.

- Keep OMT on a production LAN or VLAN. Firewall it off from everything
  else. **Never expose TCP 6400-6600 (senders) or 6399 (discovery server) to
  the internet.**
- Across a WAN, don't tunnel OMT: pull it into Caudal on the LAN and carry
  it with Caudal's own protocols, which do authenticate: SRT with a
  passphrase, WebRTC (WHIP/WHEP) or LL-HLS with `[auth]` tokens, and
  `[[access.rules]]` for IP/country limits.
- Treat a pulled source as untrusted input. The VMX decoder runs on
  whatever the network sends; it is fuzzed (`fuzz/`, `omt_vmx_decode`, in
  CI on every push) and its errors drop the frame, never the server.

**What is not enforced yet.** The config accepts, validates and documents
these, but the pinned OMT library (rev `ec11ec2`, the version verified against
OBS Studio and libomtnet) cannot apply them; the server logs a warning for
each at startup and on reload. Redirect policy, `bind` and the connection cap
are enforced since that rev.

| setting | what happens today | needs |
|---|---|---|
| pull `allowed_sources` with a `source` name | A name resolves to whatever mDNS or the discovery server says. (A `url` with an IP outside the list is refused at config check.) | A resolution hook / address filter in the library. |
| output `allow` | Any receiver may connect. | Sender allow-list in the library. |

Until then, the firewall/VLAN is the control. The list lives in
`omt_unenforced` (`crates/caudal/src/config.rs`).

## Formats and limits

- Pulls decode VMX to 8-bit UYVY; ffmpeg converts to 4:2:0 for H.264. A
  10-bit source arrives as 8-bit (VMX's 8-bit decode path, as libomtnet
  does for that preference); alpha is dropped. **10-bit and alpha are not
  carried yet.** Audio: up to 8 channels.
- Outputs are designed for H.264 streams only for now (no HEVC/AV1); the
  output is still being built, so its exact audio handling is documented
  when it lands.
- No VMX passthrough (pull → output without decoding), no relay, no VMX
  recording, no discovery-server mode inside Caudal: later. The dashboard
  and API add pulls and outputs with their basic keys; the rest
  (bitrates, security keys, `bind`) are edited in the file.

## What is verified, and what is not

Verified (and how):

- Config parsing and every validation error, the reload diff, the API
  shapes and the metrics text: unit tests in `crates/caudal` (the output
  side against a placeholder until `output.rs` lands).
- The pull, on one Mac (Apple M4): loopback tests against our own sender
  (codecs, timestamps, A/V offset 12 ms, reconnect keeping the stream,
  reload, tally) and one external check: a **libomtnet** sender (the .NET
  reference implementation, through the OMT repo's harness) into the pull,
  640x360 30 fps; the published H.264/AAC decoded cleanly with ffmpeg, and
  our tally reached libomtnet. See `crates/caudal-omt/NOTES.md`.
- The VMX decoder under fuzzing: Caudal's `omt_vmx_decode` target, 30 s
  locally (650 k runs, no failure) plus the OMT repo's own target.

- **vMix 30 and OBS 33 (OMT plugin 1.0.0.19) on Windows 11, 1080p60**, both
  directions, pull by name through mDNS, tally, and a restart of each side:
  see [the Windows test run](#test-run-on-a-windows-pc-with-vmix) below.

Not verified:

- A Raspberry Pi or any other real OMT product beyond vMix and OBS on one
  Windows PC.
- 1080p60 on Linux (the `bench.yml` OMT scenarios below measure it on
  GitHub's Linux runners; no result yet), and Linux in general beyond CI.
- 10-bit and alpha (not supported), and everything in the Security table
  above (not enforced).

## Test run on a Windows PC with vMix

CI covers Windows as far as a runner without a GPU can: the `caudal-omt`
loopback tests and, in the smoke test, `caudal.exe` sending a stream out as
OMT and pulling it back in (`.github/workflows/windows.yml`). That is our
sender against our receiver. vMix needs a PC with a graphics card; this is
the run to do there. It was done on 2026-12-10/11; the
[results](#results-2026-12-1011) follow the steps.

Needs: Windows 10/11 x64 with a GPU, a vMix version with OMT inputs and
outputs, `caudal.exe` (the `caudal-windows-x86_64` artifact of a Windows
CI run on `main`), ffmpeg (`docs/WINDOWS.md`), and the firewall rule from
`docs/WINDOWS.md` (OMT senders listen on TCP 6400-6600; mDNS is UDP 5353).

`C:\Caudal\caudal.toml`:

```toml
[server]
# Loopback: without an [admin] section Caudal refuses to open the UI and
# management API on all interfaces.
http_bind = "127.0.0.1:8080"

[transcode]
ffmpeg = 'C:\ffmpeg\bin\ffmpeg.exe'

# A test picture to send to vMix (the ffmpeg line below feeds it).
[[udp.pull]]
stream = "bars"
url = "udp://127.0.0.1:5000"

[[omt.output]]
stream = "bars"
name = "Caudal Bars"
```

```powershell
C:\Caudal\caudal.exe doctor --config C:\Caudal\caudal.toml
C:\Caudal\caudal.exe --config C:\Caudal\caudal.toml
# in a second window: 1080p60 bars + tone
ffmpeg -re -f lavfi -i testsrc2=size=1920x1080:rate=60 -f lavfi -i sine=frequency=440:sample_rate=48000 -c:v libx264 -preset veryfast -g 60 -b:v 8M -c:a aac -f mpegts "udp://127.0.0.1:5000?pkt_size=1316"
```

1. **Caudal → vMix.** In vMix add an OMT input and pick
   `<PC NAME> (Caudal Bars)`. Check: it is listed by name (mDNS), picture
   and tone play, 60 fps without stutter for 10 minutes. Put it on Preview,
   then on Output, and read
   `curl.exe http://127.0.0.1:8080/api/v1/streams/bars`: `omt.outputs[0]`
   must show `receivers` 1, `frames_sent` growing, `dropped` at 0 and
   `tally` following vMix.
2. **vMix → Caudal.** Turn on an OMT output in vMix (Settings → Outputs /
   NDI / OMT / SRT, the `OMT` button on the Output 1 row; not the Output 1
   of Recording Setup).
   `curl.exe http://127.0.0.1:8080/api/v1/omt/sources` must list it. Add
   the pull with the `name` it reports, then apply it without a restart:

   ```toml
   [[omt.pull]]
   stream = "vmix"
   source = "<PC NAME> (<vMix output name>)"
   ```

   ```powershell
   curl.exe -X POST http://127.0.0.1:8080/api/v1/config/reload
   ```

   Open `http://127.0.0.1:8080/play/vmix`. Check: picture and sound in
   sync, and after 10 minutes `omt.pull` in
   `/api/v1/streams/vmix` shows `video_in` at vMix's frame rate, every
   `dropped` counter at 0 and `reconnects` 0. vMix should show the output
   as on program while the page plays (our tally).
3. **Restart each side once.** Close and reopen vMix (the pull must come
   back by itself; under 5 s the stream stays up), then stop and start
   `caudal.exe` (vMix's input must come back).
4. **Record**: Windows and vMix versions, the graphics card, resolution and
   frame rate, `caudal.exe` and `ffmpeg.exe` CPU in Task Manager during
   each direction, and anything vMix shows differently from a vMix-to-vMix
   OMT link. If the vMix output is 10-bit or has alpha, note what arrived
   (Caudal carries 8-bit without alpha today).

To keep the raw result of step 2 for inspection, the ignored test writes
what Caudal publishes to `pull.h264` / `pull.aac` (needs Rust on the PC):

```powershell
$env:CAUDAL_OMT_SOURCE = "omt://127.0.0.1:<port>"; $env:CAUDAL_OMT_OUT = "<dir>"
cargo test -p caudal-omt --test pull -- --ignored external
```

### Results (2026-12-10/11)

Setup: Windows 11 Pro for Workstations 10.0.26300, AMD Ryzen 9 3900XT (12
cores / 24 threads), NVIDIA GeForce RTX 3080; vMix 30.0.0.42 x64 (trial);
OBS Studio 33.0.3 with OMTPlugin 1.0.0.19; ffmpeg 9.1 (Gyan full build);
`caudal.exe` from the Windows CI artifact of `main` at 28fd640, then the same
tree built locally with the fixes below. Source: the ffmpeg line above,
1080p60. Every soak below is 10 minutes, counters read every 30 s.

| Run | Result |
|---|---|
| 1. Caudal → vMix, 1080p60, `encoder_threads` automatic | **Fail**: 57.3 fps average (min 46.8), 1626 video frames dropped as `video_behind` (~4.5 %), in bursts |
| 1. Caudal → OBS, same | **Fail**: 53.8 fps average (min 47.2), 3535 dropped (~10.3 %); 121 "OMT output is behind; skipping to the next keyframe" |
| 1. Caudal → OBS, 1080p30, automatic | ~0.7 % dropped |
| 1. Caudal → OBS, 1080p60, `encoder_threads = 8` | **Pass**: 60.0 fps, 0 drops, 0 errors |
| 1. Caudal → vMix, 1080p60, `encoder_threads = 8` | **Pass**: 60.0 fps, 0 drops; tally preview/program followed vMix |
| 2. vMix → Caudal, 1080p60, at 28fd640 | **Fail**: connected, 60 fps in, 0 drops, tally right, but the published picture was flat grey |
| 2. vMix → Caudal, 1080p60, with the DefaultDuration fix | **Pass**: 60.0 fps, 0 drops of any reason, 0 reconnects, clean picture at ~6.3 Mbit/s; vMix showed program while `/play/vmix` played |
| 3. Restart `caudal.exe` | **Pass**: vMix's input and the pull back in under 7 s |
| 3. Restart vMix | **Pass**: the pull saw the reset, ended the stream after the 5 s grace and republished 4 s after vMix came back |
| Both directions at once, before the output and reload fixes (`encoder_threads = 8`) | ~1 % of output frames dropped (about one keyframe skip a minute) |
| Both directions at once, with all fixes, `encoder_threads` automatic | **Pass**: output 60.0 fps to vMix's 2 receivers, 0 drops; pull 60.0 fps, 0 drops, 0 reconnects, tally program; `caudal.exe` ~2 cores (output decode thread ~80 %, pull ~32 %) |
| Reload a changed `[[omt.output]]` (`encoder_threads` 0 → 4 → 2 → 0) with a receiver connected | **Pass** with the reload fix: old sender stopped, new one started on the same port 1 ms later; the receiver reconnected within ~1 s and went on at 60 fps, 0 drops (it stalled at 0 frames before) |

Found and what was done:

- **Output thread count.** With the automatic `encoder_threads` the output
  falls behind at 1080p60 and skips to the next keyframe (with `-g 60`, up to
  a second of picture: the visible stutter). The machine was ~10 % busy;
  one `caudal.exe` thread sat at ~87 % of a core. With 8 threads the process
  uses ~1.25 cores and nothing drops. Same failure with vMix and OBS, so it
  is ours. Cause: `encoder_threads = 0` was passed on as 1, so the output's
  one thread decoded the H.264 (`rusty_h264`, ~10-14 ms a 1080p picture
  here) and VMX-encoded it (~8 ms on one thread) inside a 16.7 ms frame.
  Fixed: 0 now picks half the hardware threads (1 to 8), and decoded
  pictures are encoded and sent on a thread of their own. Same PC, own
  build, 45 s of the same 1080p60 source into `omt recv` with the machine
  ~50 % busy: before, 921 of 2704 frames dropped as `video_behind` (0.87
  cores, one thread at 84 %); after, 0 dropped (1.43 cores: decoding 78 %,
  encoder thread 10 % plus its workers), and 0 dropped even with
  `encoder_threads = 1` (decoding 79 %, encoding 52 %). Decoding is now
  the limit: `rusty_h264` decodes a picture on one thread.
- **Pull published grey (fixed).** The VMX decode was correct: `omt recv
  --snapshot` decoded vMix cleanly, and a copy of what Caudal writes to
  ffmpeg's stdin held clean UYVY pictures. The Matroska `V_UNCOMPRESSED`
  track had no DefaultDuration, so ffmpeg read its rate off the microsecond
  TimecodeScale as 1 000 000 fps and x264 spread `video_kbps` over a million
  frames a second: a few bits per picture, grey from vMix, slowly refreshing
  stripes from Caudal's own output pulled back in. The raw track now
  carries DefaultDuration from the source's frame rate (`caudal-transcode`
  `MkvTrack::RawVideo::frame_ns`). The Mac check at 640x360 30 fps did not
  show it.
- **Both directions at once**: before the output fix the output skipped
  about one keyframe a minute (~1 % of frames; `caudal.exe` ~1.7 cores: the
  output thread ~68 %, the pull ~26 %; machine 29 %). With the output's
  decode and encode on separate threads it ran 10 minutes with 0 drops in
  both directions.
- **Reloading a changed `[[omt.output]]` stalled it (fixed).** The new
  sender started before the old one was gone ("… is already announced here,
  on port 6400") and retried after 5 s; while it retried it threw away the
  queued stream attach and track info, which the reader sends only once,
  so once up it had nothing to encode: the receiver that reconnected got 0
  frames, and OBS no longer listed the source. Now a restarted output's
  worker waits for the old one of the same name to end (sender closed, name
  withdrawn) before starting, and a sender that has to retry keeps the
  latest attach and tracks. Regression tests in
  `crates/caudal-omt/tests/output.rs`. Reloading pulls worked before.
- **Stopping a pull waited for a connect in flight (fixed).** On Windows a
  refused loopback connect is reported only after SYN retries (~2 s), and
  the pull thread blocked in `Receiver::connect_address`, so shutdown took
  ~0.5 s and `unreachable_source_retries_and_stops_promptly` failed in
  Windows CI. Each attempt now runs on a short-lived thread that stopping
  does not wait for (it ends within the connect timeout and drops whatever
  it got). A cancellable connect in open-media-transport would make that
  thread unnecessary.
- **A pull's retry backoff reaches 30 s** while its source is gone, so a
  source that comes back (vMix reopened after ~35 minutes) can take up to
  30 s to be picked up. Not changed; reconnecting as soon as discovery sees
  the name again would make it immediate.
- **Ports**: when vMix's OMT output starts first it takes 6400 and Caudal's
  output moves to 6401 by itself; nothing to configure.
- vMix's own OMT log repeats an mDNS "unreachable host" socket error every
  8 s (IPv6 interfaces on this PC). It is in vMix's libomtnet, harmless here.
- OBS does not always reconnect by itself after `caudal.exe` restarts (once
  it did, once it kept the last frame until the source was picked again).

## Benchmarks and soak

- **CPU at 1080p60**: `bench.yml` with input `omt = ingest,output` runs
  `bench/omt.py` on a GitHub Linux runner (never on a laptop). *ingest*:
  `omt send` 1920x1080 at 60 fps → `[[omt.pull]]` by URL → ffmpeg; reports
  the cores used by Caudal plus its ffmpeg, the sender's cores, frames per
  second actually received, and drops by reason. *output*: ffmpeg `testsrc2`
  1080p60 H.264 + AAC over RTMP → `[[omt.output]]` → `omt recv`; reports
  Caudal's cores, frames sent per second and what the receiver saw.
- **Soak (planned, not built)**: `bench/soak.py` is built around RTMP
  publishers and HLS/RTSP/WHEP viewers; OMT churn does not fit it without
  restructuring, so it stays a plan. An `--omt` mode would add one `omt send`
  source pulled by URL and one output with an `omt recv` receiver, restart
  the sender every churn period (the pull must reconnect and keep the stream
  within the 5 s grace, then end and republish when the outage is longer),
  reconnect the receiver, and add `omt.pull`/`omt.output` changes to the
  one reload. Pass rules on top of the existing ones: RSS slope under
  1 MB/h after warm-up (the open v0.1 soak finding is per churn event, so
  OMT churn is exactly what to watch), `caudal_omt_reconnects_total` equal to
  the number of sender restarts, no `decode`/`invalid` drops, thread count
  flat (each pull is a thread; each receiver and sender start their own).
