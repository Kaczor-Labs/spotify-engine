# Session bridge (`session`)

`omarchy-spotify-backend session` serves Spotify login, search, library, playlists, devices, queue, and remote playback control over newline-delimited JSON on stdin and stdout. No network listener is opened. The examples below refer to `backend/target/release/omarchy-spotify-backend` as `engine`.

## Invocation

```bash
engine session [--idle-timeout <secs>] [--hashes-file <path>] [--device-name <name>] [--state-dir <dir>]
```

| Flag | Environment variable | Default | Purpose |
| --- | --- | --- | --- |
| `--idle-timeout <secs>` | — | `300` | Exit after this many idle seconds (`0` waits for stdin close; max `31536000`). |
| `--hashes-file <path>` | — | built-in | JSON file with override `searchDesktop` persisted-query hashes. |
| `--device-name <name>` | `SPOTIFY_ENGINE_DEVICE_NAME` | `Spotify Engine` | Device name reported to Spotify (1–64 bytes, no control characters). |
| `--state-dir <dir>` | `SPOTIFY_ENGINE_STATE_DIR` | `$XDG_STATE_HOME/spotify-engine` (fallback `~/.local/state/spotify-engine`) | Private (`0700`) per-device login directory. Pair each machine once; do not copy between machines. |

Exits `0` when stdin closes, on `SIGTERM`, `SIGINT`, or `SIGHUP`, or when `--idle-timeout` elapses with no requests in flight. Closing stdin aborts any requests still running, so keep stdin open until their responses arrive.

## Protocol

Each request line is a JSON object with a numeric `id` and a `command`. Responses carry `type: "response"`, `id`, an HTTP-like `status`, `data`, and `error`:

```json
{"id":1,"command":"status"}
{"data":{"logged_in":false},"error":"","id":1,"status":200,"type":"response"}
```

| Command | Behavior |
| --- | --- |
| `status` | Reports `{"logged_in": true \| false}` for this device's stored login. |
| `login` | Aborts in-flight requests (each receives `503`) and starts Spotify device pairing. Emits `{"type":"pairing","id":…,"url":…,"code":…}` first, then the final response once approved. |
| `logout` | Aborts in-flight requests (`503`), removes stored login files, and exits. |
| `request` | Executes one Web-API-shaped call using `method`, `path`, `query`, and `body` (search, catalog, library, liked songs, playlists, devices, queue, player control). |
| `cancel_request` | Aborts the in-flight request named by `request_id` (the aborted request emits no response). |
| `token` | Returns a short-lived access token for the current login. |

Common response statuses: `200` success, `400` malformed line or invalid request path/method, `401` no usable login, `403` non-Premium account, `409` duplicate in-flight request `id`, `501` unsupported route or option, `503` Spotify unreachable, busy, or stopped by login/logout.

## Playback control notes

Start a playlist at a specific track on a Soloist device by naming `device_id` and `offset`:

```json
{"id":2,"command":"request","method":"PUT","path":"/me/player/play","query":{"device_id":"<soloist device id>"},"body":{"context_uri":"spotify:playlist:<id>","offset":{"position":12}}}
```

- A play request with a non-zero `position_ms` (or `position_ms: 0` without `context_uri`/`uris`) returns `501` and plays nothing. Start playback first, then call `PUT /me/player/seek` with `position_ms` in `query`.
- Requests that include `device_id` target that device directly. Requests without `device_id` first read Spotify's device list to find the active device.

## Overriding `searchDesktop` hashes

Search uses Spotify's persisted `searchDesktop` query, whose hash Spotify rotates periodically. Built-in hashes are tried automatically; if all built-in hashes are retired, search answers `503`. Provide newer hashes without rebuilding via `--hashes-file`:

```json
{"searchDesktop":["<64 hex digits>"]}
```
