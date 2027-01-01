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

    #[test]
    fn prop_uri_parse_roundtrips_and_requires_non_empty_parts() {
        use crate::prop;
        use rand::Rng;

        prop::check("uri_parse", |rng, case| {
            let kind = prop::string_from(rng, &['a', 't', 'p', '0', '-', '_'], 12);
            let id = prop::hostile_string(rng, 24);
            let candidate = format!("spotify:{kind}:{id}");
            let parsed = Uri::parse(&candidate);
            if kind.is_empty() || id.is_empty() {
                assert_eq!(parsed, None, "case {case}: {candidate:?}");
            } else {
                let uri = parsed.expect("non-empty kind and id must parse");
                assert_eq!(uri.kind, kind, "case {case}");
                assert_eq!(uri.id, id, "case {case}");
                assert_eq!(uri.to_string(), candidate, "case {case}");
            }

            let raw = prop::hostile_string(rng, 32);
            if let Some(uri) = Uri::parse(&raw) {
                assert!(!uri.kind.is_empty() && !uri.id.is_empty(), "case {case}");
                assert!(!uri.kind.contains(':'), "case {case}");
                assert_eq!(uri.to_string(), raw, "case {case}");
            }
            if rng.random_bool(0.5) {
                let prefix = prop::pick(rng, &["", " ", "Spotify:", "spotify", "https://"]);
                let bad = format!("{prefix}{kind}:{id}");
                if !bad.starts_with("spotify:") {
                    assert_eq!(Uri::parse(&bad), None, "case {case}: {bad:?}");
                }
            }
        });
    }
}
