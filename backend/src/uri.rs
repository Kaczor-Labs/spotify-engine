//! Spotify uris and cover size names, shared by the bridge and the MPRIS
//! bridge.

/// A `spotify:<kind>:<id>` uri; the id is everything after the kind. Neither
/// part is empty.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Uri<'a> {
    pub kind: &'a str,
    pub id: &'a str,
}

impl<'a> Uri<'a> {
    pub fn parse(uri: &'a str) -> Option<Self> {
        let (kind, id) = uri.strip_prefix("spotify:")?.split_once(':')?;
        (!kind.is_empty() && !id.is_empty()).then_some(Self { kind, id })
    }
}

impl std::fmt::Display for Uri<'_> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "spotify:{}:{}", self.kind, self.id)
    }
}

/// The edge length in pixels a named cover size stands for.
pub fn cover_size(name: &str) -> Option<u32> {
    match name {
        "xlarge" => Some(1280),
        "large" => Some(640),
        "default" => Some(300),
        "small" => Some(64),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_uri_needs_the_spotify_prefix_a_kind_and_an_id() {
        assert_eq!(
            Uri::parse("spotify:track:abc"),
            Some(Uri {
                kind: "track",
                id: "abc"
            })
        );
        assert_eq!(
            Uri::parse("spotify:user:a:playlist:b").map(|uri| uri.id),
            Some("a:playlist:b"),
            "the id is everything after the kind"
        );
        for refused in [
            "",
            "spotify",
            "spotify:",
            "spotify::",
            "spotify:track",
            "spotify:track:",
            "spotify::abc",
            "track:abc",
            "Spotify:track:abc",
            " spotify:track:abc",
            "https://open.spotify.com/track/abc",
        ] {
            assert_eq!(Uri::parse(refused), None, "{refused:?}");
        }
    }
}
