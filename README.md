# spotify-engine

A small companion binary for apps that play Spotify through [Spotify Soloist](https://developer.spotify.com/documentation/soloist), Spotify's official headless player. Soloist plays the audio; this binary has no audio code. It does three things for a host app on Linux or macOS: it installs and renews Soloist, it gives the app login, search, library and remote control over stdin and stdout, and on Linux it publishes Soloist as an MPRIS2 player. It needs a Spotify Premium account and a Soloist API key from Spotify for Developers.

It is a fork of [stappmus/Omarchy-Spotify](https://github.com/stappmus/Omarchy-Spotify).

## Status

Experimental.

## Build

The Rust toolchain is pinned in `rust-toolchain.toml`; `rustup` installs it on first use. Dependencies are pinned in `backend/Cargo.lock`, so always pass `--locked`.

Linux needs the OpenSSL headers. D-Bus needs no C library.

```bash
sudo apt-get install pkg-config libssl-dev
```

macOS needs only the Xcode command line tools (`xcode-select --install`).

Then, on either system:

```bash
cd backend
cargo build --release --locked
```

The binary is `backend/target/release/omarchy-spotify-backend`. The examples below call it `engine`.

## Use

```bash
engine version
engine soloist ensure --json
engine session
engine mpris
```

`engine <command> --help` lists every flag.

### `soloist ensure`: install and renew Soloist

```bash
engine soloist ensure [--data-dir <dir>] [--check-only] [--launch] [--json]
```

Run it before every Soloist start. It downloads the build for this system from `https://soloist-builds.spotifycdn.com/`, checks it, and keeps it until it needs renewal. A Soloist build stops working 90 days after its build date; `ensure` fetches the next one when 30 days or less are left, and does not touch the network before that. It gives up on a build server that sends nothing for 10 seconds, and on any download after 60 seconds while an installed build works, or after 15 minutes otherwise. An installed build that has not expired stays in use.

The data directory defaults to `~/Library/Application Support/spotify-engine` on macOS and `$XDG_DATA_HOME/spotify-engine` on Linux. It must be a real directory owned by you; `ensure` keeps it at mode `0700`.

```text
<data-dir>/
  builds/<sha256>/soloist    one unpacked archive per build, never edited
  current  -> builds/<sha256>
  previous -> builds/<sha256>
  trial.json
```

A download becomes `current` only after all of these pass:

1. The archive is at most 80 MB and unpacks to at most 160 MB of regular files. A link, a device file or a path that leaves the build directory fails the whole archive.
2. On macOS, `/usr/bin/codesign --verify --strict --deep` accepts the executable as a Developer ID signature of Spotify's team `2FNC3A47ZF`. Spotify publishes no signature for the Linux archives, so only HTTPS covers those; the report says so in `verified_by`.
3. `soloist --version` runs and prints a version.

Each later run checks the executable again against the hash recorded at install time.

The JSON report has `status` (`ok`, `renewal_due`, `expired`, `missing` or `invalid`), `usable`, `action` (`none`, `installed`, `renewed` or `rolled_back`), `binary`, `build` and `detail`. The exit code is `0` when `usable` is true and `1` otherwise. `--check-only` reports without downloading or writing anything.

To get crash rollback, tell the engine when Soloist starts and how it ended:

```bash
engine soloist ensure --launch
"<data-dir>/current/soloist" --device-name "Living room" --ws 127.0.0.1:0
engine soloist exited --code $?
```

A failure within 60 seconds of the start is an early crash. Two in a row (three for a build that already ran longer once) mark the build bad and move `current` back to `previous`. A stop by `SIGTERM`, `SIGINT`, `SIGHUP` or `SIGKILL`, exit code `0` and Soloist's own "build expired" code `10` do not count. `--code` also takes the signal name that systemd puts in `$EXIT_STATUS`.

### `soloist setup-key`: store the API key

```bash
engine soloist setup-key [--data-dir <dir>] [--soloist-data-dir <dir>] < key-file
```

It runs `soloist setup-api-key` and hands it your stdin, so the key never appears in a process list. Do not start Soloist with `--api-key`.

### `session`: login, search, library and remote control

```bash
engine session [--idle-timeout <secs>] [--hashes-file <path>] [--device-name <name>] [--state-dir <dir>]
```

The host starts it on demand and talks newline-delimited JSON on stdin and stdout. It exits `0` when stdin closes, on `SIGTERM`, `SIGINT` or `SIGHUP`, and also after `--idle-timeout` seconds without a request (default `300`; `0` waits for stdin only).

```json
{"id":1,"command":"status"}
{"type":"response","id":1,"status":200,"data":{"logged_in":false},"error":""}
```

| Command | What it does |
| --- | --- |
| `status` | Says whether this device has a usable login. |
| `login` | Stops the requests still running, each with a `503`, and starts Spotify's device pairing. A `{"type":"pairing","id":…,"url":…,"code":…}` line comes first; the response follows when the user has approved. |
| `logout` | Forgets the login and ends the session. |
| `request` | Runs one Web-API-shaped call given as `method`, `path`, `query` and `body`: search, library, liked songs, playlists, devices, queue and player control. |
| `cancel_request` | Aborts the request named by `request_id`, which then gets no response. |
| `token` | Returns a short-lived access token for this login. |

A response carries the HTTP-like `status`: `400` for a line or a request the engine cannot read, `401` without a login that Spotify takes, `403` when the account is not Premium, `503` when Spotify cannot be reached.

To start a playlist at a track on the Soloist device, name the device and the position:

```json
{"id":2,"command":"request","method":"PUT","path":"/me/player/play","query":{"device_id":"<soloist device id>"},"body":{"context_uri":"spotify:playlist:<id>","offset":{"position":12}}}
```

A play request with a `position_ms` answers `501` and plays nothing, because the engine cannot start inside a track. Start playback, then send `PUT /me/player/seek` with `position_ms` in the query. Only a `position_ms` of `0` next to a `context_uri` or `uris` is accepted.

A request that names a `device_id` goes straight to that device. Requests without one first connect to Spotify's device list to find the active device.

The login is stored per device under `--state-dir` (default `$XDG_STATE_HOME/spotify-engine`, else `~/.local/state/spotify-engine`), mode `0700`. Pair each machine once; do not copy this directory between machines.

Search uses Spotify's `searchDesktop` query, which is addressed by a hash that Spotify changes every few months. A few hashes are built in. When all of them are retired, search answers `503`; put a newer hash in a file and pass it with `--hashes-file`:

```json
{"searchDesktop":["<64 hex digits>"]}
```

`--device-name` (or `SPOTIFY_ENGINE_DEVICE_NAME`) sets the name this session reports to Spotify; the default is `Spotify Engine`.

### `mpris`: MPRIS2 for Soloist (Linux)

```bash
engine mpris [--ws-url ws://127.0.0.1:<port> | --soloist-data-dir <dir>] [--exit-with-host]
```

Start Soloist with `--ws 127.0.0.1:0`. The bridge reads `ws.addr` and `ws.port` from Soloist's data directory (default `$XDG_DATA_HOME/soloist`), connects, and owns `org.mpris.MediaPlayer2.SpotifyEngine.instance<pid>` on the session bus. Media keys, `playerctl` and desktop widgets then see title, artist, album, cover, position, volume, shuffle and repeat, and can play, pause, skip, seek and set the volume.

Soloist's WebSocket has no authentication, so the bridge connects only to `127.0.0.1` and refuses any other address. It keeps running while Soloist is stopped or restarts, and shows a stopped player meanwhile. It exits `0` on `SIGTERM`, and with `--exit-with-host` also when its stdin closes. A user service keeps it alive across shell reloads:

```ini
[Service]
ExecStart=%h/.local/bin/omarchy-spotify-backend mpris
Restart=on-failure
```

## Pin it in your app

Build from one full commit SHA of `main`, never from a branch name:

```bash
git clone https://github.com/Kaczor-Labs/spotify-engine.git
git -C spotify-engine switch --detach <full-commit-sha>
cd spotify-engine/backend && cargo build --release --locked
shasum -a 256 target/release/omarchy-spotify-backend
```

Record the commit SHA and the binary's SHA-256 in your app, and check the hash before you ship the binary. To update, pick a newer `main` commit whose CI run is green and repeat.

## Map of the repo

- `backend/` is the crate. `src/soloist/` installs Soloist, `src/spotify/` is the session bridge, `src/mpris/` is the MPRIS bridge.
- `.github/workflows/ci.yml` runs the checks below on Linux.
- `NOTICE.md` and `THIRD_PARTY_NOTICES.md` hold the attributions.
- The `upstream` branch is an unmodified copy of an Omarchy-Spotify commit, with the Omarchy plugin that `main` does not carry; `git diff origin/upstream origin/main -- backend` shows what this fork changes in the crate.

## Develop and test

```bash
cd backend
cargo fmt --all -- --check
cargo clippy --locked --all-targets -- -D warnings
cargo test --locked
```

The tests need no network and no Spotify account. The MPRIS tests build and run only on Linux; the code signature tests only on macOS.

A change to `backend/Cargo.lock` is a dependency change and needs its own review.

## Links

- [Spotify Soloist documentation](https://developer.spotify.com/documentation/soloist)
- [Soloist WebSocket API](https://developer.spotify.com/documentation/soloist/reference/websocket-api)

## License

MIT, see `LICENSE`. Attributions are in `NOTICE.md`.
