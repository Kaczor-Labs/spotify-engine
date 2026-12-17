# Notices

## Omarchy Spotify

This repository is a fork of [stappmus/Omarchy-Spotify](https://github.com/stappmus/Omarchy-Spotify). The `upstream` branch holds the unmodified upstream source, and `main` holds this fork's version of its backend crate. Both are distributed under the MIT License in `LICENSE`.

Copyright (c) 2026 Omarchy Spotify contributors

## spotatui

`backend/src/spotify/` contains code adapted from [spotatui](https://github.com/LargeModGames/spotatui), MIT License. The full notice is in `THIRD_PARTY_NOTICES.md`.

## librespot

The binary links the `librespot-core`, `librespot-metadata` and `librespot-protocol` crates of [librespot](https://github.com/librespot-org/librespot) at the commit pinned in `backend/Cargo.toml`, MIT License. No playback crate is linked.

Copyright (c) 2015 Paul Lietar

## Spotify Soloist

Spotify Soloist is Spotify's own software. It is not part of this repository and is not redistributed by it. `soloist ensure` downloads it from Spotify's server onto the user's machine, where Spotify's terms for Soloist apply. Its third-party licenses ship inside each downloaded build as `THIRD_PARTY_LICENSES.txt`.

## Other Rust dependencies

The built binary statically links the crates listed in `backend/Cargo.lock`. Each crate keeps its own license. To list them for the exact locked versions:

```bash
cargo install cargo-license
cd backend && cargo license
```

## Spotify

This project is not affiliated with or endorsed by Spotify. Spotify is a trademark of Spotify AB.
