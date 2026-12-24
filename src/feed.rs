//! Downloads the source feed. Its URL is a secret, see docs/design.md, rule 12.

use anyhow::{Context, Result};
use reqwest::{Method, Url};

use crate::http::{Http, Reply, display_url};

pub async fn download(
    http: &Http,
    url: &Url,
    username: Option<&str>,
    password: Option<&str>,
) -> Result<String> {
    let mut request_url = url.clone();
    if username.is_some() {
        // Otherwise reqwest would send a second Authorization header.
        let _ = request_url.set_username("");
        let _ = request_url.set_password(None);
    }
    let mut request = http.request(Method::GET, request_url);
    if let Some(username) = username {
        request = request.basic_auth(username, password);
    }

    http.send(request)
        .await
        .and_then(Reply::into_text)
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
        let (_server, mut url) = server(ResponseTemplate::new(200).set_body_string("ü")).await;
        let text = download(&test_http(), &url, Some("bob"), Some("pw")).await;
        assert_eq!(text.unwrap(), "ü");

        url.set_username("bob").unwrap();
        url.set_password(Some("pw")).unwrap();
        let text = download(&test_http(), &url, None, None).await;
        assert_eq!(text.unwrap(), "ü");
    }

    #[tokio::test]
    async fn errors_are_redacted() {
        for response in [
            ResponseTemplate::new(403).set_body_string("no secret"),
            ResponseTemplate::new(200).set_body_bytes(b"secret \xff".to_vec()),
        ] {
            let (_server, url) = server(response).await;
            let error = download(&test_http(), &url, Some("bob"), Some("pw")).await;
            let error = format!("{:?}", error.unwrap_err());
            assert!(error.contains("http://127.0.0.1"), "{error}");
            assert!(!error.contains("secret"), "{error}");
        }
    }
}
