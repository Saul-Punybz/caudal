# Webhooks (`[hooks]`)

Caudal tells other systems what happened with signed HTTP POSTs: a stream
started, a viewer left, a push to YouTube failed, a recording closed. They
only notify: Caudal never waits for the answer and nothing a receiver says
changes what the server does. To allow or refuse a publish or play, use
`[auth.hook]` (docs/AUTH-HOOK.md); to route a name, `[auth.rewrite]`
(docs/REWRITE-HOOK.md).

## Config

```toml
[hooks]
urls = ["https://example.com/caudal-events"]   # get `events` below
secret = "whsec_..."                           # Standard Webhooks key
events = ["stream.*", "push.*", "recording.ended"]
bandwidth_kbps = 8000                          # stream.bandwidth threshold

# More receivers, each with its own events (and secret, optional).
[[hooks.endpoint]]
url = "https://stats.example.com/sessions"
events = ["viewer.*"]

[[hooks.endpoint]]
url = "https://hooks.slack.com/services/T000/B000/XXXX"
secret = "whsec_..."
events = ["push.failed", "pull.failed", "health.alert"]
```

- `events`: event names, a group (`push.*`) or `*` for all. Unknown names
  are refused at startup and on reload. **Without `events`, a receiver gets
  only `stream.started` and `stream.ended`**, the two events Caudal sent
  before the others existed, so an existing setup sees nothing new.
- `[[hooks.endpoint]]` without `secret` signs with `[hooks] secret`.
- `bandwidth_kbps`: see `stream.bandwidth`. Unset, it never fires.
- `[hooks]` reloads hot (SIGHUP or `POST /api/v1/config/reload`).

## Delivery

Every request is a `POST` with `Content-Type: application/json` and the
[Standard Webhooks](https://www.standardwebhooks.com) headers
`webhook-id`, `webhook-timestamp` and `webhook-signature`; verify them with
any Standard Webhooks library and the endpoint's secret. A request times out
after 5 s. A 5xx or a network error is retried after 1 s, 5 s and 25 s (four
attempts); a 4xx is not retried. Each event is delivered on its own, so two
events close together can arrive out of order: order by `timestamp`, and use
`webhook-id` to drop a retried duplicate. Logs show only a receiver's scheme
and host, never its path (a Slack URL carries its secret there).

## Body

```json
{"type": "viewer.ended", "timestamp": "2026-12-11T10:15:02.418Z", "data": {...}}
```

`type` is the event name, `timestamp` RFC 3339 UTC, `data` the fields below.
Fields are only ever added, never renamed or removed; ignore the ones you do
not know. URLs in `target`/`source` are redacted the way the API and logs
redact them (no stream key, password or query values).

| Event | When | `data` |
|---|---|---|
| `stream.started` | a publisher (or a pull) started a stream | `stream` |
| `stream.ended` | its publisher went away | `stream`, `duration_secs`, `bytes_in` |
| `stream.bandwidth` | the incoming bitrate, sampled every 5 s, went over `bandwidth_kbps`; again only after it fell back under | `stream`, `kbps`, `threshold_kbps` |
| `viewer.started` | a viewer session opened (docs/SESSIONS.md) | `session`, `stream`, `protocol`, `ip` |
| `viewer.ended` | it closed | `session`, `stream`, `protocol`, `ip`, `duration_secs`, `bytes`, `kicked` |
| `push.started` | a push (`[[restream]]`, `[[srt.push]]`, `[[webrtc.push]]`, `[[multicast]]`/`[[udp.push]]`, `[[push.auto]]`) connected | `stream`, `protocol`, `target` |
| `push.ended` | a connected push stopped | `stream`, `protocol`, `target`, `duration_secs`, `bytes`, `error` |
| `push.failed` | a push could not connect; once per outage, not per retry | `stream`, `protocol`, `target`, `error` |
| `pull.connected` | a pull (`[[*.pull]]`, `[[omt.pull]]`) connected and published its stream | `stream`, `protocol`, `source` |
| `pull.disconnected` | a connected pull stopped | `stream`, `protocol`, `source`, `duration_secs`, `bytes`, `error` |
| `pull.failed` | a pull could not connect; once per outage | `stream`, `protocol`, `source`, `error` |
| `recording.started` | `[record]` opened a recording | `stream`, `id`, `path` |
| `recording.ended` | it closed | `stream`, `id`, `path`, `duration_ms`, `bytes`, `segments`, `error` |
| `config.reloaded` | a reload was applied | `applied`, `restarted`, `requires_restart` (section names, as the reload API answers) |
| `health.alert` / `health.resolved` | a `[health]` rule fired or cleared (needs `[health]` set up, docs in caudal.example.toml) | `stream`, `rule`, `value`, `threshold` |
| `failover.switched` | a `[[failover]]` changed source | `stream`, `from`, `to`, `reason` |

Field notes:

- `protocol`: viewers `srt`, `rtmp`, `rtsp`, `hls`, `http-ts`, `mp4`,
  `audio`, `whep`, `moq`; pushes `rtmp`, `rtmps`, `srt`, `whip`, `udp`, `rtp`;
  pulls `rtmp`, `rtmps`, `srt`, `rtsp`, `udp`, `rtp`, `http`, `hls`, `omt`.
- `ip` is `null` when the protocol has no address (MoQ). `bytes` for a
  viewer is what was sent to it (as in `GET /api/v1/sessions`).
- `push.ended`/`pull.disconnected` `error` is `null` when the stream ended
  (push) or the source ended it cleanly (pull), else why it dropped;
  `"stopped"` when a reload removed it or the server shut down. `bytes` is
  `null` where the engine does not count it (pulls, UDP and WHIP pushes).
- An LL-HLS viewer session ends 10 s after its last request, so
  `viewer.ended` for `hls` comes that much after the player stopped.

Examples:

```json
{"type":"push.ended","timestamp":"2026-12-11T10:20:00Z","data":{"stream":"main","protocol":"rtmps","target":"rtmps://a.rtmp.youtube.com/live2/****","duration_secs":3600,"bytes":1843200000,"error":null}}
{"type":"recording.ended","timestamp":"2026-12-11T10:20:01Z","data":{"stream":"main","id":"20261211T092000Z","path":"recordings/main/20261211T092000Z","duration_ms":3599800,"bytes":1790000000,"segments":900,"error":null}}
{"type":"pull.failed","timestamp":"2026-12-11T10:21:00Z","data":{"stream":"cam1","protocol":"rtsp","source":"rtsp://10.0.0.5:554/stream1","error":"connection refused"}}
{"type":"stream.bandwidth","timestamp":"2026-12-11T10:22:05Z","data":{"stream":"main","kbps":9120,"threshold_kbps":8000}}
```

## MistServer triggers

`caudal import-mist` turns the notification triggers below into
`[[hooks.endpoint]]`s (one per handler URL, with the events of every trigger
pointing at it), and `LIVE_BANDWIDTH`'s `params` (bytes per second) into
`bandwidth_kbps`. The payload is signed JSON, not MistServer's
newline-separated text: handlers need porting. MistServer's per-handler
stream list has no equivalent (filter on `data.stream`).

| MistServer trigger | Caudal | Difference |
|---|---|---|
| `STREAM_READY` | `stream.started` | cannot refuse the stream |
| `STREAM_END` | `stream.ended` | `bytes_in` and duration; no viewer totals |
| `PUSH_INPUT_CLOSE` | `stream.ended` | for every publisher, not only pushes |
| `LIVE_BANDWIDTH` | `stream.bandwidth` | once per crossing, not every keyframe; cannot kill the stream |
| `USER_NEW` (non-blocking) | `viewer.started` | not imported; blocking: `[auth.hook]` |
| `USER_END` | `viewer.ended` | no upload bytes or tags |
| `CONN_CLOSE` | `viewer.ended` | per session, not per connection |
| `PUSH_OUT_START` | `push.started` | after connecting; cannot change the target |
| `PUSH_END` | `push.ended` (+ `push.failed`) | no log lines |
| `RECORDING_END` | `recording.ended` | |
| `OUTPUT_END` | `recording.ended` | recordings only |
| `INPUT_ABORT` | `pull.failed` | |
| `STREAM_BUFFER` | `health.alert` / `health.resolved` | needs `[health]`; not imported |
| `STREAM_PUSH`, `USER_NEW`, `CONN_PLAY` (blocking) | `[auth.hook]` | docs/AUTH-HOOK.md |
| `PUSH_REWRITE`, `PLAY_REWRITE` | `[auth.rewrite]` | docs/REWRITE-HOOK.md |
| `STREAM_SOURCE` | `[auth.source]` | docs/ON-DEMAND.md |
| `LIVE_TRACK_LIST`, `OUTPUT_START`/`STOP`, `SYSTEM_START`/`STOP`, `STREAM_ADD`/`CONFIG`/`REMOVE`, `STREAM_LOAD`/`UNLOAD`, `DEFAULT_STREAM`, `SRT_ACCEPT`, `RTMP_PUSH_REWRITE`, `CONN_OPEN`, `LIVEPEER_SEGMENT_REJECTED` | none | reported by `import-mist` |

Caudal-only events: `pull.connected`, `pull.disconnected`,
`recording.started`, `config.reloaded`, `failover.switched`.
