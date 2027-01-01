# spotify-engine

Companion binary for Linux and macOS apps that play Spotify through [Spotify Soloist](https://developer.spotify.com/documentation/soloist), Spotify's official headless player. Soloist plays the audio; this binary has no audio code and instead installs and renews Soloist, serves login, search, library, and remote control over stdin/stdout JSON lines, and publishes Soloist as an MPRIS2 player on Linux. Requires a Spotify Premium account and a Soloist API key from Spotify for Developers.

## Status

Experimental.

## Build

The Rust toolchain is pinned in `rust-toolchain.toml` (`rustup` installs it on first use), and dependencies are locked in `backend/Cargo.lock`.

- Linux: `sudo apt-get install pkg-config libssl-dev`
- macOS: `xcode-select --install`

```bash
cd backend
cargo build --release --locked
```

This builds `backend/target/release/omarchy-spotify-backend`.

## Use

- `soloist ensure` / `soloist exited` / `soloist setup-key` — install, verify, renew, roll back, and configure Spotify Soloist ([docs/soloist.md](docs/soloist.md)).
- `session` — newline-delimited JSON bridge on stdin/stdout for login, search, library, and playback control ([docs/session.md](docs/session.md)).
- `mpris` — publish a running Soloist on the Linux session D-Bus as an MPRIS2 player ([docs/mpris.md](docs/mpris.md)).
- `version`, `--licenses`, `<command> --help` — print version, third-party notices, or flags.

Example (`session` login check, run from the repo root; keep stdin open until the response arrives, because closing stdin aborts in-flight requests):

```bash
(printf '{"id":1,"command":"status"}\n'; sleep 5) | ./backend/target/release/omarchy-spotify-backend session
# {"data":{"logged_in":false},"error":"","id":1,"status":200,"type":"response"}
```

## Map of the repo

- `backend/` — Rust crate (`src/soloist/` installer, `src/spotify/` session bridge, `src/mpris/` Linux MPRIS2 bridge).
- `docs/` — Reference documentation for each subcommand and host-app pinning.
- `.github/workflows/` — Linux CI workflow.

## Develop and test

```bash
cd backend
cargo fmt --all -- --check
cargo clippy --locked --all-targets -- -D warnings
cargo test --locked
```

Tests require no network and no Spotify account (MPRIS tests run on Linux; code-signature tests on macOS). CI runs these checks plus `cargo build --release --locked` in [`.github/workflows/ci.yml`](.github/workflows/ci.yml).

A change to `backend/Cargo.lock` is a dependency change and needs its own review.

## Links

[Soloist installer](docs/soloist.md) · [Session protocol](docs/session.md) · [MPRIS bridge](docs/mpris.md) · [Pinning in a host app](docs/pinning.md) · [Spotify Soloist docs](https://developer.spotify.com/documentation/soloist) · [Soloist WebSocket API](https://developer.spotify.com/documentation/soloist/reference/websocket-api)

## License

MIT ([LICENSE](LICENSE)). Fork of [stappmus/Omarchy-Spotify](https://github.com/stappmus/Omarchy-Spotify); third-party attributions are in [NOTICE.md](NOTICE.md) and [THIRD_PARTY_NOTICES.md](THIRD_PARTY_NOTICES.md). Not affiliated with or endorsed by Spotify; Spotify is a trademark of Spotify AB.
