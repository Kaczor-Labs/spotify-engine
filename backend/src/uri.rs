//! Spotify uris and cover size names, shared by the bridge and the MPRIS
//! bridge.

/// A `spotify:<kind>:<id>` uri; the id is everything after the kind.
/// `kind` is non-empty lowercase ASCII letters, digits, `-` or `_`;
/// `id` is non-empty printable ASCII without whitespace or `/`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Uri<'a> {
    pub kind: &'a str,
    pub id: &'a str,
}

fn valid_kind(kind: &str) -> bool {
    !kind.is_empty()
        && kind
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-' || b == b'_')
}

fn valid_id(id: &str) -> bool {
    !id.is_empty() && id.bytes().all(|b| b.is_ascii_graphic() && b != b'/')
}

impl<'a> Uri<'a> {
    pub fn parse(uri: &'a str) -> Option<Self> {
        let (kind, id) = uri.strip_prefix("spotify:")?.split_once(':')?;
        (valid_kind(kind) && valid_id(id)).then_some(Self { kind, id })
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
        assert_eq!(
            Uri::parse("spotify:start-group:f:Folder"),
            Some(Uri {
                kind: "start-group",
                id: "f:Folder"
            })
        );
        assert_eq!(
            Uri::parse("spotify:local:Some+Artist:Album:My+Song%21:215"),
            Some(Uri {
                kind: "local",
                id: "Some+Artist:Album:My+Song%21:215"
            })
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
            "spotify:Track:abc",
            " spotify:track:abc",
            "https://open.spotify.com/track/abc",
            "spotify:/\0:_ł",
            "spotify:tr/ack:abc",
            "spotify:tr\0ack:abc",
            "spotify:tr ack:abc",
            "spotify:track:a/b",
            "spotify:track:../foo",
            "spotify:track:a\0b",
            "spotify:track:a\nb",
            "spotify:track:a\tb",
            "spotify:track:a\x1bb",
            "spotify:track:a\x7fb",
            "spotify:track:a\u{85}b",
            "spotify:track:a b",
            "spotify:track:_ł",
        ] {
            assert_eq!(Uri::parse(refused), None, "{refused:?}");
        }
    }

    #[test]
    fn prop_uri_parse_roundtrips_and_rejects_invalid_parts() {
        use crate::prop;
        use rand::Rng;

        const VALID_KIND_CHARS: &[char] = &['a', 't', 'p', 'z', '0', '9', '-', '_'];
        const VALID_ID_CHARS: &[char] = &[
            'a', 'Z', '0', '9', ':', '.', '&', '%', '+', '-', '_', '=', '!',
        ];
        const BAD_CHARS: &[char] = &[
            '/', '\0', '\n', '\r', '\t', '\x1b', '\x7f', ' ', '\u{85}', 'ł',
        ];

        prop::check("uri_parse", |rng, case| {
            // 1. Valid kind + valid id always parse and round-trip.
            let kind = prop::string_from(rng, VALID_KIND_CHARS, 12);
            let id = prop::string_from(rng, VALID_ID_CHARS, 24);
            let candidate = format!("spotify:{kind}:{id}");
            if kind.is_empty() || id.is_empty() {
                assert_eq!(Uri::parse(&candidate), None, "case {case}: {candidate:?}");
            } else {
                let uri = Uri::parse(&candidate).expect("valid kind and id must parse");
                assert_eq!(uri.kind, kind, "case {case}");
                assert_eq!(uri.id, id, "case {case}");
                assert_eq!(uri.to_string(), candidate, "case {case}");
            }

            // 2. Injecting any forbidden char (control, whitespace, '/', non-ASCII)
            // into kind or id must always be rejected.
            if !kind.is_empty() && !id.is_empty() {
                let bad = *prop::pick(rng, BAD_CHARS);
                let bad_kind = format!("spotify:{kind}{bad}:{id}");
                let bad_id = format!("spotify:{kind}:{id}{bad}");
                assert_eq!(Uri::parse(&bad_kind), None, "case {case}: {bad_kind:?}");
                assert_eq!(Uri::parse(&bad_id), None, "case {case}: {bad_id:?}");
            }

            // 3. Any arbitrary hostile string that does parse satisfies every invariant.
            let raw = prop::hostile_string(rng, 32);
            if let Some(uri) = Uri::parse(&raw) {
                assert!(!uri.kind.is_empty() && !uri.id.is_empty(), "case {case}");
                assert!(
                    uri.kind
                        .bytes()
                        .all(|b| matches!(b, b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_')),
                    "case {case}: bad kind {:?}",
                    uri.kind
                );
                assert!(
                    uri.id.is_ascii()
                        && !uri
                            .id
                            .chars()
                            .any(|c| c.is_control() || c.is_whitespace() || c == '/'),
                    "case {case}: bad id {:?}",
                    uri.id
                );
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
