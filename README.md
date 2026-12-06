# spotify-engine

A headless Spotify Connect playback engine for Linux and macOS. It is a fork of [stappmus/Omarchy-Spotify](https://github.com/stappmus/Omarchy-Spotify) for apps that embed the Rust backend in `backend/` and bring their own UI. It needs a Spotify Premium account.

## Status

Experimental.

## Branches

- `upstream` is an unmodified copy of an Omarchy-Spotify commit. Nothing else is committed there.
- `main` is `upstream` plus this fork's changes: a macOS build with a CoreAudio output, and CI.

`upstream` is the base for every diff, so `git diff upstream main` shows exactly what the fork changes.

## Build

The Rust toolchain is pinned in `rust-toolchain.toml`; `rustup` installs it on first use. Dependencies are pinned in `backend/Cargo.lock`, so always pass `--locked`.

Linux needs the PulseAudio and OpenSSL headers:

```bash
sudo apt-get install pkg-config libpulse-dev libssl-dev
```

macOS needs only the Xcode command line tools (`xcode-select --install`).

Then, on either system:

```bash
cd backend
cargo build --release --locked
```

The binary is `backend/target/release/omarchy-spotify-backend`.

## Use

```bash
omarchy-spotify-backend --version
omarchy-spotify-backend --config-path engine.toml check
omarchy-spotify-backend --config-path engine.toml session
```

`session` speaks newline-delimited JSON on stdin and stdout and exits when stdin closes. Without a subcommand the binary runs as a daemon on a Unix socket (`--socket-path`). On macOS set `backend = "coreaudio"` in the config; Linux uses PulseAudio or PipeWire. `backend/README.md` describes the protocol and the runtime.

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

- `backend/` is the engine crate. `backend/src/coreaudio_sink.rs` is the macOS output.
- `.github/workflows/ci.yml` runs the checks below on Linux and macOS.
- `NOTICE.md` and `THIRD_PARTY_NOTICES.md` hold the attributions.
- Everything else is the upstream Omarchy plugin, kept unchanged so upstream commits merge cleanly.

## Develop and test

```bash
cd backend
cargo fmt --all -- --check
cargo clippy --locked --all-targets -- -D warnings
cargo test --locked
```

On a Mac with an audio output, also run the tests that open the real device and play silence:

```bash
cargo test --locked -- --ignored
```

A change to `backend/Cargo.lock` is a dependency change and needs its own review.

## License

MIT, see `LICENSE`. Attributions are in `NOTICE.md`.
