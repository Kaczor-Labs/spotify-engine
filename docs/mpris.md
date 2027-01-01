# MPRIS2 bridge (`mpris`, Linux)

`omarchy-spotify-backend mpris` translates a running Spotify Soloist's local WebSocket into an MPRIS2 player on the Linux session D-Bus. Media keys, `playerctl`, and desktop widgets can inspect metadata, position, volume, shuffle, and repeat, and send play, pause, skip, seek, URI open, and volume commands. The example below refers to `backend/target/release/omarchy-spotify-backend` as `engine`.

## Invocation

```bash
engine mpris [--ws-url ws://127.0.0.1:<port> | --soloist-data-dir <dir>] [--exit-with-host]
```

Start Soloist with `--ws 127.0.0.1:0`.

- **Endpoint discovery:** Without `--ws-url`, the bridge reads `ws.addr` and `ws.port` from `--soloist-data-dir` (default `$XDG_DATA_HOME/soloist`, fallback `~/.local/share/soloist`) on every connect attempt, picking up new ports when Soloist restarts.
- **Loopback only:** Because Soloist's WebSocket has no authentication, the bridge accepts only `127.0.0.1` (for both `--ws-url` and discovery files) and refuses any other host or scheme.
- **D-Bus identity:** Owns `org.mpris.MediaPlayer2.SpotifyEngine.instance<pid>` on the session bus with identity `Spotify` and desktop entry `spotify`.
- **Lifecycle:** Stays running across Soloist stops and restarts, reporting a stopped player while disconnected and reconnecting with exponential backoff (1–8 s). Exits `0` on `SIGTERM` or `SIGINT`, and with `--exit-with-host` also when stdin closes.

## Running as a user service

A systemd user service keeps the bridge running across shell reloads:

```ini
[Service]
ExecStart=%h/.local/bin/omarchy-spotify-backend mpris
Restart=on-failure
```
