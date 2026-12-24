//! HTTP with timeouts, retries and errors that do not reveal URLs. See docs/design.md, rules 11 and 12.

use std::error::Error;
use std::time::{Duration, SystemTime};

use anyhow::{Context, Result, anyhow, bail};
use log::debug;
use reqwest::header::{ETAG, HeaderName, RETRY_AFTER};
use reqwest::{Client, IntoUrl, Method, RequestBuilder, Response, StatusCode, Url, redirect};

const CONNECT_TIMEOUT: Duration = Duration::from_secs(10);
const REQUEST_TIMEOUT: Duration = Duration::from_secs(60);
/// Large calendars take the server a while.
pub const DOWNLOAD_TIMEOUT: Duration = Duration::from_secs(5 * 60);
/// Protects against endless responses.
const MAX_BODY_BYTES: usize = 256 * 1024 * 1024;
const RETRY_DELAY: Duration = Duration::from_millis(500);
const MAX_RETRY_AFTER: Duration = Duration::from_secs(30);
const MAX_ATTEMPTS: u32 = 3;

pub struct Http {
    client: Client,
    retry_delay: Duration,
    max_body_bytes: usize,
}

/// A response whose body has been read completely.
#[derive(Debug)]
pub struct Reply {
    pub status: StatusCode,
    pub body: Vec<u8>,
    pub etag: Option<String>,
    retry_after: Option<Duration>,
}

impl Http {
    pub fn following_redirects() -> Result<Self> {
        Self::new(redirect::Policy::default(), RETRY_DELAY)
    }

    /// For Nextcloud: a redirect can turn a DELETE into a GET, which would look like a success.
    pub fn without_redirects() -> Result<Self> {
        Self::new(redirect::Policy::none(), RETRY_DELAY)
    }

    fn new(redirects: redirect::Policy, retry_delay: Duration) -> Result<Self> {
        let client = Client::builder()
            .connect_timeout(CONNECT_TIMEOUT)
            .timeout(REQUEST_TIMEOUT)
            .redirect(redirects)
            // Would send the feed URL to the redirect target.
            .referer(false)
            .build()
            .map_err(redact)?;
        Ok(Self {
            client,
            retry_delay,
            max_body_bytes: MAX_BODY_BYTES,
        })
    }

    pub fn request(&self, method: Method, url: impl IntoUrl) -> RequestBuilder {
        self.client.request(method, url)
    }

    /// Sends the request, retrying failures that are likely to be temporary.
    /// Any status that remains is returned, not turned into an error.
    pub async fn send(&self, request: RequestBuilder) -> Result<Reply> {
        // Building first reports an invalid URL as such: a failed builder cannot be cloned.
        let (client, request) = request.build_split();
        let request = RequestBuilder::from_parts(client, request.map_err(redact)?);

        let mut backoff = self.retry_delay;
        let mut attempt = 1;
        loop {
            let request = request
                .try_clone()
                .context("Request body cannot be repeated")?;
            let result = send_once(request, self.max_body_bytes).await;

            let retry_after = match &result {
                Ok(Some(reply)) if is_temporary(reply.status) => reply.retry_after,
                Err(error) if !error.is_builder() && !error.is_redirect() => None,
                _ => return finish(result),
            };
            if attempt == MAX_ATTEMPTS {
                return finish(result);
            }
            let delay = delay(retry_after, backoff);
            debug!("Attempt {attempt} failed, retrying in {delay:?}");
            tokio::time::sleep(delay).await;
            backoff *= 2;
            attempt += 1;
        }
    }
}

impl Reply {
    /// Body of a successful response.
    pub fn into_body(self) -> Result<Vec<u8>> {
        if self.status.is_redirection() {
            bail!("Unexpected redirect (status {})", self.status);
        }
        if !self.status.is_success() {
            bail!("Server answered with status {}", self.status);
        }
        Ok(self.body)
    }
}

/// Scheme and host only.
pub fn display_url(url: &Url) -> String {
    format!("{}://{}", url.scheme(), url.host_str().unwrap_or_default())
}

/// None if the body is larger than allowed.
async fn send_once(request: RequestBuilder, max_body: usize) -> reqwest::Result<Option<Reply>> {
    let mut response = request.send().await?;
    let mut reply = Reply {
        status: response.status(),
        retry_after: header(&response, RETRY_AFTER).and_then(parse_retry_after),
        etag: header(&response, ETAG).map(str::to_string),
        body: Vec::new(),
    };
    while let Some(chunk) = response.chunk().await? {
        if reply.body.len() + chunk.len() > max_body {
            return Ok(None);
        }
        reply.body.extend_from_slice(&chunk);
    }
    Ok(Some(reply))
}

fn finish(result: reqwest::Result<Option<Reply>>) -> Result<Reply> {
    result.map_err(redact)?.context("The response is too large")
}

fn header(response: &Response, name: HeaderName) -> Option<&str> {
    response.headers().get(name)?.to_str().ok()
}

fn delay(retry_after: Option<Duration>, backoff: Duration) -> Duration {
    let requested = retry_after.unwrap_or_default().min(MAX_RETRY_AFTER);
    requested.max(backoff)
}

fn is_temporary(status: StatusCode) -> bool {
    status.is_server_error() || matches!(status, StatusCode::LOCKED | StatusCode::TOO_MANY_REQUESTS)
}

/// The header holds either seconds or a date.
fn parse_retry_after(value: &str) -> Option<Duration> {
    let value = value.trim();
    if let Ok(seconds) = value.parse() {
        return Some(Duration::from_secs(seconds));
    }
    let date = httpdate::parse_http_date(value).ok()?;
    date.duration_since(SystemTime::now()).ok()
}

/// Replaces a reqwest error, whose text and sources may contain URLs, by a description without them.
fn redact(error: reqwest::Error) -> anyhow::Error {
    let error = error.without_url();
    if error.is_timeout() {
        return anyhow!("Request timed out");
    }
    if error.is_redirect() {
        return anyhow!("Too many or invalid redirects");
    }
    if error.is_builder() {
        return anyhow!("Invalid request");
    }
    let summary = if error.is_connect() {
        "Could not connect"
    } else {
        "Connection failed"
    };
    let root_cause = std::iter::successors(error.source(), |&cause| cause.source())
        .filter(|cause| !cause.is::<reqwest::Error>())
        .map(|cause| cause.to_string())
        .filter(|text| !text.contains("://"))
        .last();
    match root_cause {
        Some(cause) => anyhow!("{summary}: {cause}"),
        None => anyhow!(summary),
    }
}

#[cfg(test)]
pub(crate) fn test_http() -> Http {
    Http::new(redirect::Policy::none(), Duration::from_millis(1)).unwrap()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Instant;
    use wiremock::matchers::any;
    use wiremock::{Mock, MockServer, ResponseTemplate};

    async fn get(http: &Http, url: &str) -> Result<Reply> {
        http.send(http.request(Method::GET, url)).await
    }

    async fn requests_for_status(status: u16) -> usize {
        let server = MockServer::start().await;
        Mock::given(any())
            .respond_with(ResponseTemplate::new(status))
            .mount(&server)
            .await;
        let reply = get(&test_http(), &server.uri()).await.unwrap();
        assert_eq!(reply.status.as_u16(), status);
        server.received_requests().await.unwrap().len()
    }

    #[tokio::test]
    async fn retries_only_temporary_statuses() {
        for status in [423, 429, 500, 503] {
            assert_eq!(requests_for_status(status).await, 3, "{status}");
        }
        for status in [200, 302, 400, 401, 404, 409, 412] {
            assert_eq!(requests_for_status(status).await, 1, "{status}");
        }
    }

    #[tokio::test]
    async fn succeeds_after_temporary_failure() {
        let server = MockServer::start().await;
        Mock::given(any())
            .respond_with(ResponseTemplate::new(503))
            .up_to_n_times(2)
            .mount(&server)
            .await;
        Mock::given(any())
            .respond_with(ResponseTemplate::new(200).set_body_string("ok"))
            .mount(&server)
            .await;
        let reply = get(&test_http(), &server.uri()).await.unwrap();
        assert_eq!(reply.into_body().unwrap(), b"ok");
    }

    #[tokio::test]
    async fn oversized_body_is_an_error_without_retry() {
        let server = MockServer::start().await;
        Mock::given(any())
            .respond_with(ResponseTemplate::new(200).set_body_string("12345"))
            .expect(2)
            .mount(&server)
            .await;
        let mut http = test_http();
        http.max_body_bytes = 5;
        assert!(get(&http, &server.uri()).await.is_ok());
        http.max_body_bytes = 4;
        let error = get(&http, &server.uri()).await.unwrap_err();
        assert!(error.to_string().contains("too large"));
    }

    #[tokio::test]
    async fn waits_for_retry_after() {
        let server = MockServer::start().await;
        Mock::given(any())
            .respond_with(ResponseTemplate::new(429).insert_header("Retry-After", "1"))
            .up_to_n_times(1)
            .mount(&server)
            .await;
        Mock::given(any())
            .respond_with(ResponseTemplate::new(200))
            .mount(&server)
            .await;
        let start = Instant::now();
        let reply = get(&test_http(), &server.uri()).await.unwrap();
        assert_eq!(reply.status, StatusCode::OK);
        assert!(start.elapsed() >= Duration::from_secs(1));
    }

    #[tokio::test]
    async fn truncated_body_is_retried_and_never_returned() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}/secret", listener.local_addr().unwrap());
        let server = tokio::spawn(async move {
            for _ in 0..MAX_ATTEMPTS {
                let (mut stream, _) = listener.accept().await.unwrap();
                let _ = stream.read(&mut [0; 4096]).await.unwrap();
                let answer = b"HTTP/1.1 200 OK\r\nContent-Length: 100\r\n\r\nBEGIN:VCALENDAR";
                stream.write_all(answer).await.unwrap();
            }
        });

        let error = format!("{:?}", get(&test_http(), &url).await.unwrap_err());
        assert!(!error.contains("secret"), "{error}");
        let all_attempts_seen = tokio::time::timeout(Duration::from_secs(5), server).await;
        all_attempts_seen.unwrap().unwrap();
    }

    #[tokio::test]
    async fn errors_do_not_reveal_the_url() {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let closed = listener.local_addr().unwrap();
        drop(listener);

        let server = MockServer::start().await;
        Mock::given(any())
            .respond_with(ResponseTemplate::new(302).insert_header("Location", "/secret/loop"))
            .mount(&server)
            .await;

        let http = Http::new(redirect::Policy::default(), Duration::from_millis(1)).unwrap();
        for (url, expected) in [
            (
                format!("http://user:secret@{closed}/secret?secret"),
                "Could not connect",
            ),
            (format!("{}/secret", server.uri()), "redirects"),
            ("http://[secret".to_string(), "Invalid request"),
            ("ftp://example.com/secret".to_string(), "Invalid request"),
        ] {
            let error = get(&http, &url).await.unwrap_err();
            let text = format!("{error} {error:?} {error:#?}");
            assert!(text.contains(expected), "{text}");
            assert!(!text.contains("secret"), "{text}");
        }
    }

    #[test]
    fn delays() {
        let seconds = Duration::from_secs;
        assert_eq!(delay(None, seconds(1)), seconds(1));
        assert_eq!(delay(Some(seconds(2)), seconds(1)), seconds(2));
        assert_eq!(delay(Some(seconds(0)), seconds(1)), seconds(1));
        assert_eq!(delay(Some(seconds(9999)), seconds(1)), MAX_RETRY_AFTER);

        assert_eq!(parse_retry_after(" 7 "), Some(seconds(7)));
        let date = httpdate::fmt_http_date(SystemTime::now() + seconds(100));
        let parsed = parse_retry_after(&date).unwrap();
        assert!(parsed > seconds(90) && parsed <= seconds(100));
        assert_eq!(parse_retry_after("soon"), None);
    }

    #[test]
    fn display_url_shows_scheme_and_host_only() {
        let url = Url::parse("https://user:pw@example.com:8443/token?a=b#c").unwrap();
        assert_eq!(display_url(&url), "https://example.com");
    }
}
