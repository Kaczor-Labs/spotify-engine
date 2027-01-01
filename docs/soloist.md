# Soloist installer and lifecycle

`omarchy-spotify-backend soloist` installs, verifies, renews, and tracks crash rollbacks for [Spotify Soloist](https://developer.spotify.com/documentation/soloist), Spotify's official headless player. The examples below refer to `backend/target/release/omarchy-spotify-backend` as `engine`.

## `soloist ensure`

```bash
engine soloist ensure [--data-dir <dir>] [--check-only] [--launch] [--json]
```

Run before every Soloist start. It downloads the release archive for this OS and architecture from `https://soloist-builds.spotifycdn.com/`, verifies it, and activates it.

- **Lifetime and renewal:** Spotify builds expire 90 days after their build date. `ensure` fetches a newer build once 30 days or less remain, and makes no network requests before that.
- **Timeouts:** Aborts if the build server sends nothing for 10 seconds, or if a download exceeds 60 seconds while an installed build is usable (15 minutes otherwise). An unexpired installed build stays in use if renewal fails.
- **Platforms:** `macos/aarch64`, `linux/x86_64`, `linux/aarch64`, and `linux/arm`.

### Data directory layout

Defaults to `~/Library/Application Support/spotify-engine` on macOS and `$XDG_DATA_HOME/spotify-engine` (fallback `~/.local/share/spotify-engine`) on Linux. It must be a real directory owned by the current user; `ensure` keeps it at mode `0700`.

```text
<data-dir>/
  builds/<sha256>/soloist    one unpacked archive per build, never edited
  builds/<sha256>/build.json recorded metadata and binary SHA-256
  current  -> builds/<sha256>
  previous -> builds/<sha256>
  trial.json
```

### Verification

A downloaded build becomes `current` only after all checks pass:

1. The archive is at most 80 MB and unpacks to at most 160 MB of regular files (at most 1024 entries). Any link, device file, or path traversal fails the archive.
2. On macOS, `/usr/bin/codesign --verify --strict --deep` accepts the executable as a Developer ID signature of Spotify's team `2FNC3A47ZF` (`verified_by: "apple-developer-id:2FNC3A47ZF"`). Spotify publishes no signature for Linux archives, so only HTTPS covers them (`verified_by: "https-only"`).
3. `soloist --version` exits cleanly and prints a valid Soloist version line.

Subsequent runs re-verify the installed executable against its recorded SHA-256 and platform signature.

### JSON report and exit codes

`--json` prints a single JSON object containing:

- `status`: `ok`, `renewal_due`, `expired`, `missing`, or `invalid`
- `usable`: boolean (`true` for `ok` and `renewal_due`)
- `action`: `none`, `installed`, `renewed`, or `rolled_back`
- `data_dir`, `binary`, `build` (`sha256`, `version`, `artifact`, `built_at`, `expires_at`, `days_left`, `bad`), `previous`, `verified_by`, and `detail`

Exit code is `0` when `usable` is `true`, and `1` otherwise. `--check-only` reports current state without downloading or writing anything.

## Crash rollback (`--launch` and `soloist exited`)

Tell the engine when Soloist starts and how it exited so bad builds roll back automatically:

```bash
engine soloist ensure --launch
"<data-dir>/current/soloist" --device-name "Living room" --ws 127.0.0.1:0
engine soloist exited --code $?
```

- A failure within 60 seconds of start counts as an early crash.
- Two consecutive early crashes (three for a build that previously ran past 60 seconds) mark the build bad and switch `current` back to `previous`.
- Exit code `0`, Soloist's expired-build exit code `10`, and stops by `SIGTERM`, `SIGINT`, `SIGHUP`, or `SIGKILL` (or their `128+sig` codes) do not count as crashes.
- `--code` accepts either an exit code or a signal name such as systemd's `$EXIT_STATUS`. Pass `--json` to `soloist exited` for machine-readable output.

## `soloist setup-key`

```bash
engine soloist setup-key [--data-dir <dir>] [--soloist-data-dir <dir>] < key-file
```

Runs the active build's `soloist setup-api-key` and forwards stdin directly to it so the key never appears in command-line arguments or environment variables. Do not start Soloist with `--api-key`.
