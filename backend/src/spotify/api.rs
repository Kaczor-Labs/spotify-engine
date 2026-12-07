//! What every Web API handler shares: the request query, paging, the address
//! of the next page and the error a refusal carries.
use reqwest::StatusCode;

const WEB_API: &str = "https://api.spotify.com/v1";

/// A refusal with the status and text the host shows.
#[derive(Debug)]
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

/// The Web API status for a failed native call.
pub fn upstream_error(error: librespot_core::Error) -> anyhow::Error {
    use librespot_core::error::ErrorKind;
    let status = match error.kind {
        ErrorKind::NotFound => StatusCode::NOT_FOUND,
        ErrorKind::PermissionDenied => StatusCode::FORBIDDEN,
        ErrorKind::Unauthenticated => StatusCode::UNAUTHORIZED,
        ErrorKind::ResourceExhausted => StatusCode::TOO_MANY_REQUESTS,
        ErrorKind::InvalidArgument | ErrorKind::FailedPrecondition => StatusCode::BAD_REQUEST,
        _ => StatusCode::SERVICE_UNAVAILABLE,
    };
    api_error(status, error.to_string())
}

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

    /// `offset` and `limit`, with the Web API's defaults.
    pub fn paging(self, default_limit: usize) -> Paging {
        let number = |key| self.get(key).and_then(|value| value.parse().ok());
        Paging {
            offset: number("offset").unwrap_or(0),
            limit: number("limit").unwrap_or(default_limit).max(1),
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
}
