use std::{
    fmt,
    time::{Duration, SystemTime, UNIX_EPOCH},
};

use color_eyre::eyre::{self, WrapErr, eyre};
use reqwest::{
    RequestBuilder, Response, StatusCode,
    header::{self, HeaderMap},
};

use crate::{budget::Budget, token::Token};

const USER_AGENT: &str = concat!("sanic-review/", env!("CARGO_PKG_VERSION"));
/// Used when GitHub rate-limits without saying for how long.
const DEFAULT_RETRY: Duration = Duration::from_mins(1);

/// Failures the poller handles differently from "log and carry on".
#[derive(Debug)]
pub enum ApiError {
    /// Wait this long before calling GitHub again.
    RateLimited {
        retry_after: Duration,
    },
    /// The token was rejected; retrying won't help.
    Unauthorized,
    Other(eyre::Report),
}

impl fmt::Display for ApiError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::RateLimited { retry_after } => {
                write!(f, "rate limited by GitHub for {}s", retry_after.as_secs())
            }
            Self::Unauthorized => {
                f.write_str("GitHub rejected the token; run `gh auth login` or update GITHUB_TOKEN")
            }
            Self::Other(report) => write!(f, "{report:?}"),
        }
    }
}

impl std::error::Error for ApiError {}

impl ApiError {
    /// The halt this is, if it's one: a rate limit or a rejected token,
    /// which stop every request after it, not only this one.
    #[must_use]
    pub fn halt(&self) -> Option<Halt> {
        match self {
            Self::RateLimited { retry_after } => Some(Halt::RateLimited {
                retry_after: *retry_after,
            }),
            Self::Unauthorized => Some(Halt::Unauthorized),
            Self::Other(_) => None,
        }
    }
}

/// An [`ApiError`] that stops polling, which every request it stops
/// fails with too.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Halt {
    RateLimited { retry_after: Duration },
    Unauthorized,
}

impl From<Halt> for ApiError {
    fn from(halt: Halt) -> Self {
        match halt {
            Halt::RateLimited { retry_after } => Self::RateLimited { retry_after },
            Halt::Unauthorized => Self::Unauthorized,
        }
    }
}

impl From<eyre::Report> for ApiError {
    fn from(report: eyre::Report) -> Self {
        Self::Other(report)
    }
}

impl From<reqwest::Error> for ApiError {
    fn from(err: reqwest::Error) -> Self {
        Self::Other(err.into())
    }
}

#[derive(Debug, Clone)]
pub struct Client {
    http: reqwest::Client,
    api_url: String,
    token: Token,
    /// What GitHub reports is left of the token's rate limits, shared by
    /// every clone.
    budget: Budget,
}

impl Client {
    pub fn new(api_url: &str, token: Token) -> eyre::Result<Self> {
        let http = reqwest::Client::builder()
            .user_agent(USER_AGENT)
            .build()
            .wrap_err("building HTTP client")?;
        Ok(Self {
            http,
            api_url: api_url.trim_end_matches('/').to_owned(),
            token,
            budget: Budget::default(),
        })
    }

    /// What GitHub's answers to this client and its clones last reported
    /// of the token's rate limits.
    #[must_use]
    pub fn budget(&self) -> &Budget {
        &self.budget
    }

    pub(crate) fn url(&self, path: &str) -> String {
        format!("{}{path}", self.api_url)
    }

    pub(crate) fn get(&self, url: &str) -> RequestBuilder {
        self.authed(self.http.get(url))
    }

    pub(crate) fn post(&self, url: &str) -> RequestBuilder {
        self.authed(self.http.post(url))
    }

    fn authed(&self, req: RequestBuilder) -> RequestBuilder {
        req.bearer_auth(self.token.expose())
            .header(header::ACCEPT, "application/vnd.github+json")
            .header("X-GitHub-Api-Version", "2022-11-28")
    }

    /// Sends `req`, turning rate limits and auth failures into [`ApiError`]
    /// variants. `304 Not Modified` is returned as a response, not an error.
    pub(crate) async fn send(&self, req: RequestBuilder, what: &str) -> Result<Response, ApiError> {
        self.send_answered(req, what)
            .await
            .map_err(|failed| failed.err)
    }

    /// [`Client::send`], but `None` for a `404 Not Found`.
    pub(crate) async fn send_or_missing(
        &self,
        req: RequestBuilder,
        what: &str,
    ) -> Result<Option<Response>, ApiError> {
        self.send_inner(req, what, true)
            .await
            .map_err(|failed| failed.err)
    }

    /// [`Client::send`], saying also whether GitHub answered with a client
    /// error, so a write it refused is known not to have happened.
    pub(crate) async fn send_answered(
        &self,
        req: RequestBuilder,
        what: &str,
    ) -> Result<Response, Failed> {
        let resp = self.send_inner(req, what, false).await?;
        resp.ok_or_else(|| Failed {
            err: eyre!("GitHub returned 404 Not Found for {what}").into(),
            refused: true,
            status: Some(StatusCode::NOT_FOUND),
        })
    }

    async fn send_inner(
        &self,
        req: RequestBuilder,
        what: &str,
        missing_ok: bool,
    ) -> Result<Option<Response>, Failed> {
        let unanswered = |err: ApiError| Failed {
            err,
            refused: false,
            status: None,
        };
        let resp = req
            .send()
            .await
            .wrap_err_with(|| format!("requesting {what}"))
            .map_err(|err| unanswered(err.into()))?;
        self.budget.record(resp.headers());
        let status = resp.status();
        if status.is_success() || status == StatusCode::NOT_MODIFIED {
            return Ok(Some(resp));
        }
        if missing_ok && status == StatusCode::NOT_FOUND {
            return Ok(None);
        }
        let refused = |err: ApiError| Failed {
            err,
            refused: status.is_client_error(),
            status: Some(status),
        };
        if status == StatusCode::UNAUTHORIZED {
            return Err(refused(ApiError::Unauthorized));
        }
        if let Some(retry_after) = rate_limit(status, resp.headers()) {
            return Err(refused(ApiError::RateLimited { retry_after }));
        }
        let body = resp.text().await.unwrap_or_default();
        // Secondary rate limits can arrive as a bare 403 whose only signal
        // is the message.
        if status == StatusCode::FORBIDDEN && body.to_ascii_lowercase().contains("rate limit") {
            return Err(refused(ApiError::RateLimited {
                retry_after: DEFAULT_RETRY,
            }));
        }
        Err(refused(
            eyre!("GitHub returned {status} for {what}: {body}").into(),
        ))
    }
}

/// A request [`Client::send_answered`] got no success for.
pub(crate) struct Failed {
    pub(crate) err: ApiError,
    /// GitHub answered with a client error: it didn't do what was asked.
    pub(crate) refused: bool,
    /// What it answered with, if it answered.
    pub(crate) status: Option<StatusCode>,
}

/// Recognizes GitHub's primary (`x-ratelimit-remaining: 0`) and secondary
/// (`retry-after`) rate limits.
fn rate_limit(status: StatusCode, headers: &HeaderMap) -> Option<Duration> {
    if status != StatusCode::FORBIDDEN && status != StatusCode::TOO_MANY_REQUESTS {
        return None;
    }
    let number = |name: &str| -> Option<u64> { headers.get(name)?.to_str().ok()?.parse().ok() };
    if let Some(secs) = number("retry-after") {
        return Some(Duration::from_secs(secs));
    }
    if number("x-ratelimit-remaining") == Some(0) {
        let now = SystemTime::now().duration_since(UNIX_EPOCH).ok()?.as_secs();
        let wait = number("x-ratelimit-reset").map_or(DEFAULT_RETRY, |reset| {
            Duration::from_secs(reset.saturating_sub(now) + 1)
        });
        return Some(wait);
    }
    (status == StatusCode::TOO_MANY_REQUESTS).then_some(DEFAULT_RETRY)
}

/// The `rel="next"` URL from a `Link` header.
pub(crate) fn next_link(headers: &HeaderMap) -> Option<String> {
    let link = headers.get(header::LINK)?.to_str().ok()?;
    link.split(',').find_map(|part| {
        let (url, params) = part.split_once(';')?;
        params
            .split(';')
            .any(|p| p.trim() == r#"rel="next""#)
            .then(|| {
                url.trim()
                    .trim_start_matches('<')
                    .trim_end_matches('>')
                    .to_owned()
            })
    })
}

#[cfg(test)]
mod tests {
    use reqwest::header::HeaderValue;

    use super::*;

    fn headers(pairs: &[(&'static str, &str)]) -> HeaderMap {
        pairs
            .iter()
            .map(|(k, v)| {
                (
                    header::HeaderName::from_static(k),
                    HeaderValue::from_str(v).unwrap(),
                )
            })
            .collect()
    }

    #[test]
    fn finds_next_link() {
        let h = headers(&[(
            "link",
            r#"<https://api.github.com/x?page=2>; rel="next", <https://api.github.com/x?page=5>; rel="last""#,
        )]);
        assert_eq!(
            next_link(&h).as_deref(),
            Some("https://api.github.com/x?page=2")
        );
        assert_eq!(next_link(&headers(&[])), None);
    }

    #[test]
    fn recognizes_rate_limits() {
        assert_eq!(
            rate_limit(StatusCode::FORBIDDEN, &headers(&[("retry-after", "30")])),
            Some(Duration::from_secs(30))
        );
        assert!(
            rate_limit(
                StatusCode::FORBIDDEN,
                &headers(&[("x-ratelimit-remaining", "0")])
            )
            .is_some()
        );
        // A plain 403 is a permissions problem, not a rate limit.
        assert_eq!(rate_limit(StatusCode::FORBIDDEN, &headers(&[])), None);
    }
}
