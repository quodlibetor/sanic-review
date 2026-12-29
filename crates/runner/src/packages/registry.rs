//! What asks crates.io for an archive.

use std::{pin::Pin, time::Duration};

use color_eyre::eyre::{Result, WrapErr};
use reqwest::{Client, StatusCode, header::RETRY_AFTER, redirect::Policy};
use sanic_core::lockfile::Crate;
use tokio::{sync::Mutex, time::Instant};

/// Where crates.io has its archives. Fixed: nothing that a PR, a package or an
/// agent says changes it.
const ARCHIVES: &str = "https://static.crates.io/crates";

/// What it's told of us, which is nothing of who or what it's for.
const USER_AGENT: &str = "code-review-tool";

/// Between two requests, as crates.io asks of crawlers.
const APART: Duration = Duration::from_secs(1);

/// How long to leave crates.io alone if it says so without saying how long, and
/// the most that its word on that counts for.
const LATER: Duration = Duration::from_secs(60);
const LATEST: Duration = Duration::from_hours(1);

const CONNECT: Duration = Duration::from_secs(10);
/// How long it may send nothing.
const SILENT: Duration = Duration::from_secs(30);

type Boxed<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;

/// Where archives come from.
pub trait Registry: Send + Sync {
    /// Asks for `krate`'s archive.
    fn open<'a>(&'a self, krate: &'a Crate) -> Boxed<'a, Result<Box<dyn Body>, NotSent>>;
}

/// An archive as it comes.
pub trait Body: Send {
    /// How large it says that it is.
    fn size(&self) -> Option<u64>;

    /// Its next piece, or `None` at its end.
    fn next(&mut self) -> Boxed<'_, Result<Option<Vec<u8>>, NotSent>>;
}

/// How long to wait before asking again.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Later(pub Duration);

/// Why an archive didn't come.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NotSent {
    Missing,
    /// It answered with this status.
    Refused(u16),
    /// It wants to be left alone, and is.
    Later(Later),
    /// Something that may not happen again.
    Broke(&'static str),
}

/// crates.io itself.
pub struct CratesIo {
    http: Client,
    archives: String,
    apart: Duration,
    pace: Mutex<Pace>,
}

struct Pace {
    /// When the next request may go.
    next: Instant,
    /// Until when crates.io wants none.
    closed: Instant,
}

impl CratesIo {
    pub fn new() -> Result<Self> {
        Self::at(ARCHIVES, true, APART)
    }

    fn at(archives: &str, https_only: bool, apart: Duration) -> Result<Self> {
        let http = Client::builder()
            .user_agent(USER_AGENT)
            .https_only(https_only)
            .redirect(Policy::none())
            .referer(false)
            .connect_timeout(CONNECT)
            .read_timeout(SILENT)
            .build()
            .wrap_err("building the client for crates.io")?;
        Ok(Self {
            http,
            archives: archives.to_owned(),
            apart,
            pace: Mutex::new(Pace {
                next: Instant::now(),
                closed: Instant::now(),
            }),
        })
    }

    /// Waits for this one's turn, unless crates.io wants to be left alone.
    async fn turn(&self) -> Result<(), NotSent> {
        let at = {
            let mut pace = self.pace.lock().await;
            let at = pace.next.max(Instant::now());
            pace.next = at + self.apart;
            at
        };
        tokio::time::sleep_until(at).await;
        // One that went before it may have been told so meanwhile.
        let closed = self.pace.lock().await.closed;
        match closed.checked_duration_since(Instant::now()) {
            Some(left) if !left.is_zero() => Err(NotSent::Later(Later(left))),
            _ => Ok(()),
        }
    }

    async fn get(&self, krate: &Crate) -> Result<Box<dyn Body>, NotSent> {
        self.turn().await?;
        // A name has nothing to escape, and a version only this.
        let version = krate.version().replace('+', "%2B");
        let url = format!("{}/{}/{version}/download", self.archives, krate.name());
        let answer = self.http.get(url).send().await.map_err(|err| broke(&err))?;
        match answer.status() {
            StatusCode::OK => Ok(Box::new(answer)),
            // What S3 says of a key it doesn't have, and may not say that of.
            StatusCode::NOT_FOUND | StatusCode::FORBIDDEN => Err(NotSent::Missing),
            StatusCode::TOO_MANY_REQUESTS | StatusCode::SERVICE_UNAVAILABLE => {
                let said = answer.headers().get(RETRY_AFTER);
                let said = said.and_then(|wait| wait.to_str().ok()?.trim().parse().ok());
                let wait = said.map_or(LATER, Duration::from_secs);
                let wait = wait.clamp(LATER, LATEST);
                let mut pace = self.pace.lock().await;
                pace.closed = pace.closed.max(Instant::now() + wait);
                Err(NotSent::Later(Later(wait)))
            }
            status if status.is_server_error() => Err(NotSent::Broke("crates.io had an error")),
            // A redirect too: it's never followed.
            status => Err(NotSent::Refused(status.as_u16())),
        }
    }
}

/// Of `err` only its kind, for logs and the agent.
fn broke(err: &reqwest::Error) -> NotSent {
    NotSent::Broke(if err.is_timeout() {
        "crates.io said nothing for too long"
    } else if err.is_connect() {
        "crates.io couldn't be reached"
    } else {
        "the connection broke"
    })
}

impl Registry for CratesIo {
    fn open<'a>(&'a self, krate: &'a Crate) -> Boxed<'a, Result<Box<dyn Body>, NotSent>> {
        Box::pin(self.get(krate))
    }
}

impl Body for reqwest::Response {
    fn size(&self) -> Option<u64> {
        self.content_length()
    }

    fn next(&mut self) -> Boxed<'_, Result<Option<Vec<u8>>, NotSent>> {
        Box::pin(async {
            let piece = self.chunk().await.map_err(|err| broke(&err))?;
            Ok(piece.map(|piece| piece.to_vec()))
        })
    }
}

#[cfg(test)]
mod tests {
    use wiremock::{
        Mock, MockServer, ResponseTemplate,
        matchers::{any, method, path},
    };

    use super::*;

    const NONE: Duration = Duration::ZERO;

    fn rings(version: &str) -> Crate {
        Crate::new("gold-rings", version, &"a".repeat(64)).unwrap()
    }

    async fn answering(answer: ResponseTemplate) -> (MockServer, CratesIo) {
        let server = MockServer::start().await;
        Mock::given(any()).respond_with(answer).mount(&server).await;
        let registry = CratesIo::at(&server.uri(), false, NONE).unwrap();
        (server, registry)
    }

    #[tokio::test]
    async fn it_hears_a_name_and_a_version_and_nothing_else() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/gold-rings/1.0.0%2Bsha.5/download"))
            .respond_with(ResponseTemplate::new(200).set_body_bytes(b"rings"))
            .expect(1)
            .mount(&server)
            .await;
        let registry = CratesIo::at(&server.uri(), false, NONE).unwrap();
        let mut body = registry.open(&rings("1.0.0+sha.5")).await.unwrap();
        assert_eq!(body.size(), Some(5));
        assert_eq!(body.next().await.unwrap().unwrap(), b"rings");
        assert_eq!(body.next().await, Ok(None));

        let sent = server.received_requests().await.unwrap().remove(0);
        let mut names: Vec<_> = sent.headers.keys().map(ToString::to_string).collect();
        names.sort();
        assert_eq!(names, ["accept", "host", "user-agent"]);
        assert_eq!(sent.headers["user-agent"], USER_AGENT);
        assert!(sent.body.is_empty() && sent.url.query().is_none());
    }

    #[tokio::test]
    async fn a_redirect_isnt_followed() {
        let (elsewhere, _) = answering(ResponseTemplate::new(200)).await;
        let to = ResponseTemplate::new(302).insert_header("location", elsewhere.uri());
        let (_server, registry) = answering(to).await;
        let refused = registry.open(&rings("1.0.0")).await.err();
        assert_eq!(refused, Some(NotSent::Refused(302)));
        assert_eq!(elsewhere.received_requests().await.unwrap().len(), 0);
    }

    #[tokio::test]
    async fn what_isnt_there_and_what_went_wrong_are_told_apart() {
        for (status, said) in [
            (404, NotSent::Missing),
            (403, NotSent::Missing),
            (500, NotSent::Broke("crates.io had an error")),
            (418, NotSent::Refused(418)),
        ] {
            let (_server, registry) = answering(ResponseTemplate::new(status)).await;
            let refused = registry.open(&rings("1.0.0")).await.err();
            assert_eq!(refused, Some(said), "{status}");
        }
    }

    #[tokio::test]
    async fn its_left_alone_once_it_says_so() {
        let busy = ResponseTemplate::new(429).insert_header("retry-after", "120");
        let (server, registry) = answering(busy).await;
        let first = registry.open(&rings("1.0.0")).await.err();
        assert_eq!(first, Some(NotSent::Later(Later(Duration::from_secs(120)))));
        let second = registry.open(&rings("2.0.0")).await.err();
        assert!(matches!(second, Some(NotSent::Later(_))), "{second:?}");
        assert_eq!(server.received_requests().await.unwrap().len(), 1);
    }

    #[tokio::test]
    async fn requests_are_spaced_out() {
        let server = MockServer::start().await;
        let answer = ResponseTemplate::new(200);
        Mock::given(any()).respond_with(answer).mount(&server).await;
        let apart = Duration::from_millis(150);
        let registry = CratesIo::at(&server.uri(), false, apart).unwrap();
        let began = Instant::now();
        let krate = rings("1.0.0");
        let (a, b, c) = tokio::join!(
            registry.open(&krate),
            registry.open(&krate),
            registry.open(&krate)
        );
        assert!(a.is_ok() && b.is_ok() && c.is_ok());
        assert!(began.elapsed() >= apart * 2);
    }

    #[test]
    fn crates_io_itself_is_only_asked_over_https() {
        assert!(ARCHIVES.starts_with("https://static.crates.io/"));
        assert!(CratesIo::new().is_ok());
    }
}
