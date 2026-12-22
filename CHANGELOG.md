# Changelog

Changes to this fork. The upstream Omarchy-Spotify history lives on the `upstream` branch.

## Unreleased

- Give up on a Soloist build server that sends nothing for 10 seconds, and on a renewal that takes over 60 seconds, so neither holds up a build that still works.
- Refuse a play request with a `position_ms` instead of ignoring the position and answering `200`.
- Send a play that follows a pause, instead of skipping it while the last push still says that the player runs.
- Keep the pairing going through a network drop or a failing Spotify server while its code is valid.
- Let a search that waits for Spotify hold up only calls for the same search, not every other one, and give its failure to all of them.
- Answer `401`, not `503`, when Spotify no longer takes the stored login, so the host can offer a new one.
- Answer `503`, not `401`, when Spotify refuses the token of a running session, and connect again for the next request.
- Keep the login in its place during a connect, so a signal, a crash or a power loss no longer signs the user out, and keep a new login whose account type is late.
- Replace the stored login only after the account check of a new one, so a cancelled or refused login leaves it in place, and give each connect its own folder, so two engines on one state directory do not mix their logins.
- Remove every login file on logout, those a killed process left behind too.
- Answer a failed Spotify call with the status Spotify sent, so a `412` stays `412`, and answer `503` for a collection reply that does not decode. Retry passing server errors on more idempotent reads.
- Move to the next search hash only on HTTP `412` or `PersistedQueryNotFound`. Report any other search error instead of calling every hash retired.
- Forget the cached playlist list after a playlist edit, and list the same playlists in `me/playlists` and `me/library/contains`.
- Answer `POST me/playlists` with the sent description and the real `snapshot_id`.
- Give a `spotify:local:` track `external_ids` and `popularity`, so it parses as a full Web API track.
- Do not cache a library set cut off at the page limit. Lock each library set on its own, and cache a uri saved twice in one request once.
- Refuse a play request whose context, offset or track uri is not a Spotify uri.
- Refuse a dealer connection without a connection id.
- Shut the librespot session down when a connect is cancelled or fails after login.
- Keep the Soloist WebSocket when publishing on D-Bus fails, start a new track at position 0, and send `CanSeek` only when it changes.
- Remove the Soloist staging directory on every way out of `ensure`, log a build `prune` cannot remove and keep its crash record.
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
- Read the player state from Spotify again when the last push is older than 60 seconds, so a dead dealer or a machine that slept no longer reports old playback, and a resume is no longer skipped because of it.
- Give up on a device registration after 15 seconds and on closing the dealer after 3, so a network change no longer blocks every request.
- Answer `503` for each request that a login or logout stops, instead of leaving the host waiting.
