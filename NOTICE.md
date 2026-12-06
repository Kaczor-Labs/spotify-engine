# Notices

## Omarchy Spotify

This repository is a fork of [stappmus/Omarchy-Spotify](https://github.com/stappmus/Omarchy-Spotify). The `upstream` branch holds the unmodified upstream source, and `main` adds this fork's changes on top. Both are distributed under the MIT License in `LICENSE`.

Copyright (c) 2026 Omarchy Spotify contributors

## spotatui

`backend/src/spotify/` contains code adapted from [spotatui](https://github.com/LargeModGames/spotatui), MIT License. The full notice is in `THIRD_PARTY_NOTICES.md`.

## librespot

The engine links [librespot](https://github.com/librespot-org/librespot) through the commit-pinned fork [stappmus/librespot](https://github.com/stappmus/librespot), MIT License.

Copyright (c) 2015 Paul Lietar

## Other Rust dependencies

The built binary statically links the crates listed in `backend/Cargo.lock`. Each crate keeps its own license. To list them for the exact locked versions:

```bash
cargo install cargo-license
cd backend && cargo license
```

## Spotify

This project is not affiliated with or endorsed by Spotify. Spotify is a trademark of Spotify AB.
