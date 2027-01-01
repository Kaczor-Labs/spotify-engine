# Pinning in a host app

Build from a full commit SHA of `main`, never a floating branch name:

```bash
git clone https://github.com/Kaczor-Labs/spotify-engine.git
git -C spotify-engine switch --detach <full-commit-sha>
cd spotify-engine/backend && cargo build --release --locked
```

Compute the binary's SHA-256 (`sha256sum` on Linux, `shasum -a 256` on macOS):

```bash
sha256sum target/release/omarchy-spotify-backend
# macOS: shasum -a 256 target/release/omarchy-spotify-backend
```

Record both the commit SHA and the binary SHA-256 in your host app and verify the hash before shipping the binary. To update, pick a newer `main` commit with a green CI run and repeat.
