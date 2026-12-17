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
