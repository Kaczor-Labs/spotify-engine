# Changelog

Changes to this fork. The upstream Omarchy-Spotify history lives on the `upstream` branch.

## Unreleased

- Remove the upstream Omarchy plugin with its scripts, tests, docs and workflows from `main`. They stay on the `upstream` branch.
- Saturate out-of-range MPRIS positions and lengths instead of aborting the `mpris` bridge.
- Reject a `NaN` MPRIS volume instead of muting.
- Keep the stored login when Spotify sends no account type in time; only a non-Premium answer drops it.
- Close the dealer when a session ends, and retire the session when the connect-state observer stops or fails to register again, so the next request reconnects.
- Advance `next` page links by the requested window, so items Spotify cannot hydrate are neither repeated nor end the paging early.
- Embed the first page of episodes in `GET /shows/{id}`.
- End `GET /me/following` when its `after` artist is no longer followed, instead of restarting from the first artist.
- Answer `400`, not `503`, for a request whose path or method is invalid.
- Cap a page at 100 items, whatever `limit` asks for.
- Refuse a Spotify uri with an empty kind or id, so a library, queue or playlist-add request with one answers `400`.
- Answer `501` for a path with an empty id, such as `/albums//tracks`.
- Refuse a playlist move whose `range_length` is not a whole number.
- Give a `spotify:local:` track a length of `0` when its seconds are negative or too large, and keep a literal `&` in its names.
- Report an MPRIS `Seeked` position inside the track, as `Position` does.
- Keep a Soloist build time or crash count at the edge of its number range from wrapping.
- Say that a device name is limited to 64 bytes, not 64 characters.
