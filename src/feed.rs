//! Downloads the source feed. Its URL is a secret, see docs/design.md, rule 12.

use anyhow::{Context, Result};
use reqwest::{Method, Url};

use crate::http::{DOWNLOAD_TIMEOUT, Http, Reply, display_url};

pub async fn download(
    http: &Http,
    url: &Url,
    username: Option<&str>,
    password: Option<&str>,
) -> Result<Vec<u8>> {
    let mut request_url = url.clone();
    if username.is_some() {
        // Otherwise reqwest would send a second Authorization header.
        let _ = request_url.set_username("");
        let _ = request_url.set_password(None);
    }
    let mut request = http
        .request(Method::GET, request_url)
        .timeout(DOWNLOAD_TIMEOUT);
    if let Some(username) = username {
        request = request.basic_auth(username, password);
    }

    http.send(request)
        .await
        .and_then(Reply::into_body)
        .with_context(|| format!("Failed to download the feed from {}", display_url(url)))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::http::test_http;
    use wiremock::matchers::{basic_auth, method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    async fn server(response: ResponseTemplate) -> (MockServer, Url) {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/secret.ics"))
            .and(basic_auth("bob", "pw"))
            .respond_with(response)
            .mount(&server)
            .await;
        let url = Url::parse(&format!("{}/secret.ics?key=secret", server.uri())).unwrap();
        (server, url)
    }

    #[tokio::test]
    async fn credentials_from_variables_or_url() {
        let (_server, mut url) = server(ResponseTemplate::new(200).set_body_bytes(b"\xc3")).await;
        let body = download(&test_http(), &url, Some("bob"), Some("pw")).await;
        assert_eq!(body.unwrap(), b"\xc3");

        url.set_username("bob").unwrap();
        url.set_password(Some("pw")).unwrap();
        let body = download(&test_http(), &url, None, None).await;
        assert_eq!(body.unwrap(), b"\xc3");
    }

    #[tokio::test]
    async fn errors_are_redacted() {
        let response = ResponseTemplate::new(403).set_body_string("no secret");
        let (_server, url) = server(response).await;
        let error = download(&test_http(), &url, Some("bob"), Some("pw")).await;
        let error = format!("{:?}", error.unwrap_err());
        assert!(error.contains("http://127.0.0.1"), "{error}");
        assert!(!error.contains("secret"), "{error}");
    }
}
