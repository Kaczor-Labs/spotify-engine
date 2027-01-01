//! What every Web API handler shares: the request query, paging, the address
//! of the next page and the error a refusal carries.
use reqwest::StatusCode;

const WEB_API: &str = "https://api.spotify.com/v1";

/// A refusal with the status and text the host shows.
#[derive(Clone, Debug)]
pub struct SpotifyApiError {
    pub status: StatusCode,
    pub body: String,
}

impl std::fmt::Display for SpotifyApiError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}: {}", self.status, self.body)
    }
}

impl std::error::Error for SpotifyApiError {}

pub fn api_error(status: StatusCode, body: impl Into<String>) -> anyhow::Error {
    SpotifyApiError {
        status,
        body: body.into(),
    }
    .into()
}

/// The most items one page holds, whatever the request asks for. One request
/// must not make the engine look up a whole library.
const MAX_PAGE_SIZE: usize = 100;

/// The query of one Web API request.
#[derive(Clone, Copy, Debug, Default)]
pub struct Query<'a>(&'a [(String, String)]);

impl<'a> Query<'a> {
    pub fn new(pairs: &'a [(String, String)]) -> Self {
        Self(pairs)
    }

    pub fn get(self, key: &str) -> Option<&'a str> {
        self.0
            .iter()
            .find(|(name, _)| name == key)
            .map(|(_, value)| value.as_str())
    }

    /// `offset` and `limit`, with the Web API's defaults. A limit outside
    /// 1 to [`MAX_PAGE_SIZE`] is moved to the nearer end.
    pub fn paging(self, default_limit: usize) -> Paging {
        let number = |key| self.get(key).and_then(|value| value.parse().ok());
        Paging {
            offset: number("offset").unwrap_or(0),
            limit: number("limit")
                .unwrap_or(default_limit)
                .clamp(1, MAX_PAGE_SIZE),
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Paging {
    pub offset: usize,
    pub limit: usize,
}

impl Paging {
    pub fn window<'a, T>(&self, items: &'a [T]) -> &'a [T] {
        let start = self.offset.min(items.len());
        let end = start.saturating_add(self.limit).min(items.len());
        &items[start..end]
    }
}

/// The Web API address of the page a handler answers, so the page can name
/// the next one. The position (`offset`, `after`) is left out: each page sets
/// its own.
#[derive(Clone, Debug, PartialEq)]
pub struct PageUrl {
    path: String,
    query: Vec<(String, String)>,
}

impl PageUrl {
    pub fn new(path: &str, query: Query) -> Self {
        Self {
            path: path.into(),
            query: query
                .0
                .iter()
                .filter(|(key, _)| key != "offset" && key != "after")
                .cloned()
                .collect(),
        }
    }

    /// The same filters on a nested list, such as an album's tracks.
    pub fn for_path(&self, path: &str) -> Self {
        Self {
            path: path.into(),
            query: self.query.clone(),
        }
    }

    /// This address with `key` set to `value`.
    pub fn with(&self, key: &str, value: &str) -> String {
        let query = url::form_urlencoded::Serializer::new(String::new())
            .extend_pairs(&self.query)
            .append_pair(key, value)
            .finish();
        format!("{WEB_API}{}?{query}", self.path)
    }
}

#[cfg(test)]
pub fn pairs(items: &[(&str, &str)]) -> Vec<(String, String)> {
    items
        .iter()
        .map(|(key, value)| (key.to_string(), value.to_string()))
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn paging_reads_the_query_and_clamps_the_window() {
        let query = pairs(&[("offset", "2"), ("limit", "5")]);
        let paging = Query::new(&query).paging(20);
        assert_eq!(
            paging,
            Paging {
                offset: 2,
                limit: 5
            }
        );
        assert_eq!(paging.window(&[1, 2, 3, 4]), &[3, 4]);
        assert!(
            Paging {
                offset: 9,
                limit: 5
            }
            .window(&[1, 2])
            .is_empty()
        );
        assert_eq!(Query::default().paging(50).limit, 50);
    }

    #[test]
    fn a_hostile_page_size_or_offset_stays_inside_the_list() {
        let paging = |offset: &str, limit: &str| {
            let query = pairs(&[("offset", offset), ("limit", limit)]);
            Query::new(&query).paging(20)
        };
        assert_eq!(paging("0", "0").limit, 1);
        assert_eq!(paging("0", "100").limit, 100);
        assert_eq!(paging("0", "101").limit, 100);
        assert_eq!(paging("0", "18446744073709551615").limit, 100);
        assert_eq!(Query::default().paging(100).limit, 100, "no default is cut");
        for unreadable in ["-1", "1.5", "abc", "", " 5", "18446744073709551616"] {
            assert_eq!(paging("0", unreadable).limit, 20, "{unreadable:?}");
            assert_eq!(paging(unreadable, "5").offset, 0, "{unreadable:?}");
        }
        let far = paging("18446744073709551615", "100");
        assert!(far.window(&[1, 2, 3]).is_empty());
    }

    #[test]
    fn prop_paging_always_clamps_limit_and_stays_in_slice_bounds() {
        use crate::prop;
        use rand::Rng;

        prop::check("api_paging", |rng, case| {
            let default_limit = rng.random_range(1..=MAX_PAGE_SIZE);
            let num_or_junk = |rng: &mut rand::rngs::StdRng| -> String {
                match rng.random_range(0..4) {
                    0 => prop::edge_u64(rng).to_string(),
                    1 => prop::edge_i64(rng).to_string(),
                    2 => prop::edge_f64(rng).to_string(),
                    _ => prop::hostile_string(rng, 16),
                }
            };
            let offset_str = num_or_junk(rng);
            let limit_str = num_or_junk(rng);
            let query = pairs(&[("offset", &offset_str), ("limit", &limit_str)]);
            let paging = Query::new(&query).paging(default_limit);

            assert!(
                (1..=MAX_PAGE_SIZE).contains(&paging.limit),
                "case {case}: limit={} out of bounds for {limit_str:?}",
                paging.limit
            );
            let len = rng.random_range(0..=150);
            let items: Vec<usize> = (0..len).collect();
            let window = paging.window(&items);
            let expected_len = len.saturating_sub(paging.offset).min(paging.limit);
            assert_eq!(window.len(), expected_len, "case {case}");
            if let Some(&first) = window.first() {
                assert_eq!(first, paging.offset, "case {case}");
            }
        });
    }
}
