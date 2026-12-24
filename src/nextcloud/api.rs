//! CalDAV requests. See docs/design.md, rules 3, 5 and 11.

use std::future::Future;

use anyhow::{Context, Result, bail};
use futures::{StreamExt, stream};
use log::{debug, warn};
use reqwest::{Method, RequestBuilder, StatusCode};

use super::models::Multistatus;
use crate::config::Account;
use crate::http::{Http, Reply};

const PROPFIND_BODY: &str = r#"<?xml version="1.0" encoding="UTF-8"?>
  <d:propfind xmlns:d="DAV:" xmlns:cs="http://calendarserver.org/ns/">
    <d:prop>
      <d:displayname/>
      <cs:getctag/>
      <d:resourcetype/>
      <d:owner/>
    </d:prop>
  </d:propfind>"#;

const MAX_ERROR_BODY_CHARS: usize = 500;

#[derive(Debug)]
enum Outcome {
    Done,
    /// Not done for the given reason, but nothing the user has to fix.
    Skipped(&'static str),
}

pub struct Upload<'a> {
    pub key: &'a str,
    pub body: &'a str,
    /// The calendar has no event with this UID.
    pub is_new: bool,
}

/// Result of a batch of uploads or deletes.
#[derive(Debug, Default)]
pub struct Tally {
    pub done: usize,
    pub skipped: usize,
    pub failures: Vec<String>,
}

pub struct Nextcloud<'a> {
    http: Http,
    account: &'a Account,
}

impl<'a> Nextcloud<'a> {
    pub fn new(http: Http, account: &'a Account) -> Self {
        Self { http, account }
    }

    pub async fn calendar_ids(&self) -> Result<Vec<String>> {
        let Account { url, username, .. } = self.account;
        let request = self
            .request(
                Method::from_bytes(b"PROPFIND")?,
                &format!("{url}/remote.php/dav/calendars/{username}/"),
            )
            .header("Depth", "1")
            .header("Content-Type", "application/xml")
            .body(PROPFIND_BODY);
        let xml = self
            .http
            .send(request)
            .await
            .and_then(Reply::into_body)
            .context("Failed to fetch the calendar list, check the NEXTCLOUD_* variables")?;
        let multistatus: Multistatus = serde_xml_rs::from_reader(xml.as_slice())
            .context("Failed to parse the calendar list")?;

        Ok(multistatus
            .responses
            .iter()
            .filter(|response| response.is_available())
            .filter_map(|response| calendar_id(&response.href, username))
            .collect())
    }

    /// iCalendar data of all events in the calendar.
    pub async fn export(&self, calendar_url: &str) -> Result<Vec<u8>> {
        let request = self.request(Method::GET, &format!("{calendar_url}?export"));
        self.http
            .send(request)
            .await
            .and_then(Reply::into_body)
            .with_context(|| format!("Failed to download the calendar {calendar_url}"))
    }

    pub async fn upload_all(
        &self,
        calendar_url: &str,
        events: Vec<Upload<'_>>,
        max_concurrent: usize,
    ) -> Tally {
        let tasks = events.into_iter().map(|event| async move {
            let result = self.upload(calendar_url, &event).await;
            (format!("Upload of {}", event.key), result)
        });
        run_all(tasks, max_concurrent).await
    }

    pub async fn delete_all(
        &self,
        calendar_url: &str,
        keys: &[String],
        max_concurrent: usize,
    ) -> Tally {
        let tasks = keys.iter().map(|key| async move {
            let result = self.delete(calendar_url, key).await;
            (format!("Deletion of {key}"), result)
        });
        run_all(tasks, max_concurrent).await
    }

    async fn upload(&self, calendar_url: &str, event: &Upload<'_>) -> Result<Outcome> {
        let url = resource_url(calendar_url, event.key).context("Invalid key")?;
        let mut request = self
            .change_request(Method::PUT, &url)
            .header("Content-Type", "text/calendar; charset=utf-8")
            .body(event.body.to_string());
        if event.is_new {
            // The export does not show file names: an event with another UID may use ours.
            request = request.header("If-None-Match", "*");
        }
        let reply = self.http.send(request).await?;
        match reply.status {
            StatusCode::OK | StatusCode::CREATED | StatusCode::NO_CONTENT => Ok(Outcome::Done),
            StatusCode::PRECONDITION_FAILED if event.is_new => Ok(Outcome::Skipped(
                "already uploaded, or another event is stored under this name",
            )),
            _ if is_uid_conflict(&reply) => Ok(Outcome::Skipped(
                "an event with this UID is stored under another name",
            )),
            _ => bail!(describe(&reply)),
        }
    }

    async fn delete(&self, calendar_url: &str, key: &str) -> Result<Outcome> {
        let Some(url) = resource_url(calendar_url, key) else {
            return Ok(Outcome::Skipped("the UID was not written by this tool"));
        };
        let request = self
            .change_request(Method::DELETE, &url)
            .header("Schedule-Reply", "F");
        let reply = self.http.send(request).await?;
        match reply.status {
            StatusCode::OK | StatusCode::NO_CONTENT => Ok(Outcome::Done),
            StatusCode::NOT_FOUND => Ok(Outcome::Skipped(
                "already gone or stored under another name",
            )),
            _ => bail!(describe(&reply)),
        }
    }

    /// Without the header, Nextcloud mails a cancellation to all attendees when an event uploaded by
    /// version 1.0.1 is replaced or deleted.
    fn change_request(&self, method: Method, url: &str) -> RequestBuilder {
        self.request(method, url).header("x-nc-scheduling", "false")
    }

    fn request(&self, method: Method, url: &str) -> RequestBuilder {
        self.http
            .request(method, url)
            .basic_auth(&self.account.username, Some(&self.account.password))
    }
}

async fn run_all<F>(tasks: impl Iterator<Item = F>, max_concurrent: usize) -> Tally
where
    F: Future<Output = (String, Result<Outcome>)>,
{
    let mut results = stream::iter(tasks).buffer_unordered(max_concurrent);
    let mut tally = Tally::default();
    while let Some((action, result)) = results.next().await {
        match result {
            Ok(Outcome::Done) => {
                debug!("{action} succeeded");
                tally.done += 1;
            }
            Ok(Outcome::Skipped(reason)) => {
                warn!("{action} skipped: {reason}");
                tally.skipped += 1;
            }
            Err(error) => tally.failures.push(format!("{action} failed: {error:#}")),
        }
    }
    tally
}

/// Keys are already percent-encoded. Anything else comes from an event this tool did not write, and could
/// address another resource: `#` as key would delete the whole calendar.
fn resource_url(calendar_url: &str, key: &str) -> Option<String> {
    let allowed = |c: char| c.is_ascii_alphanumeric() || "-_.~%".contains(c);
    let has_slash = key.to_ascii_uppercase().contains("%2F");
    let is_key = !key.is_empty() && key.chars().all(allowed) && !has_slash;
    is_key.then(|| format!("{calendar_url}{key}.ics"))
}

/// Current Nextcloud versions send 409 with a `no-uid-conflict` element, older ones 400 with only a message.
fn is_uid_conflict(reply: &Reply) -> bool {
    let body = String::from_utf8_lossy(&reply.body).to_lowercase();
    let has_message = matches!(reply.status, StatusCode::BAD_REQUEST | StatusCode::CONFLICT)
        && body.contains("uid already exists");
    has_message || (reply.status.is_client_error() && body.contains("no-uid-conflict"))
}

fn describe(reply: &Reply) -> String {
    let body = String::from_utf8_lossy(&reply.body);
    let body: String = body.trim().chars().take(MAX_ERROR_BODY_CHARS).collect();
    format!("status {}: {body}", reply.status)
}

/// Last path segment of a calendar's href, still percent-encoded. None for the calendar home itself.
fn calendar_id(href: &str, username: &str) -> Option<String> {
    let encoded = urlencoding::encode(username);
    [username, encoded.as_ref()]
        .iter()
        .find_map(|name| href.split_once(&format!("/calendars/{name}/")))
        .map(|(_, id)| id.trim_matches('/').to_string())
        .filter(|id| !id.is_empty())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::http::test_http;
    use std::time::{Duration, Instant};
    use wiremock::matchers::{any, basic_auth, body_string, method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    fn account(server: &MockServer) -> Account {
        Account {
            url: server.uri(),
            username: "alice".to_string(),
            password: "pw".to_string(),
        }
    }

    async fn answering(response: ResponseTemplate) -> MockServer {
        let server = MockServer::start().await;
        Mock::given(any())
            .respond_with(response)
            .mount(&server)
            .await;
        server
    }

    async fn upload(server: &MockServer, key: &str, body: &str) -> Tally {
        Nextcloud::new(test_http(), &account(server))
            .upload_all(
                &format!("{}/cal/", server.uri()),
                vec![Upload {
                    key,
                    body,
                    is_new: true,
                }],
                4,
            )
            .await
    }

    async fn delete(server: &MockServer, keys: &[&str], max_concurrent: usize) -> Tally {
        let keys: Vec<String> = keys.iter().map(|key| key.to_string()).collect();
        Nextcloud::new(test_http(), &account(server))
            .delete_all(&format!("{}/cal/", server.uri()), &keys, max_concurrent)
            .await
    }

    #[tokio::test]
    async fn upload_does_not_encode_the_key_again() {
        let server = MockServer::start().await;
        Mock::given(method("PUT"))
            .and(path("/cal/a%40b%20c.ics"))
            .and(basic_auth("alice", "pw"))
            .and(body_string("text"))
            .respond_with(ResponseTemplate::new(201))
            .expect(1)
            .mount(&server)
            .await;
        let tally = upload(&server, "a%40b%20c", "text").await;
        assert_eq!((tally.done, tally.failures.len()), (1, 0));
    }

    #[tokio::test]
    async fn every_attempt_suppresses_scheduling() {
        let server = answering(ResponseTemplate::new(503)).await;
        upload(&server, "a", "body").await;
        delete(&server, &["a"], 4).await;

        let requests = server.received_requests().await.unwrap();
        let methods: Vec<_> = requests.iter().map(|r| r.method.as_str()).collect();
        assert_eq!(methods, ["PUT", "PUT", "PUT", "DELETE", "DELETE", "DELETE"]);
        for request in requests {
            assert_eq!(request.headers["x-nc-scheduling"], "false");
            if request.method.as_str() == "DELETE" {
                assert_eq!(request.headers["schedule-reply"], "F");
            }
        }
    }

    #[tokio::test]
    async fn uid_conflict_is_skipped() {
        let current = r#"<?xml version="1.0" encoding="utf-8"?>
<d:error xmlns:d="DAV:" xmlns:s="http://sabredav.org/ns" xmlns:cal="urn:ietf:params:xml:ns:caldav">
  <s:exception>OCA\DAV\Exception\UidConflict</s:exception>
  <s:message></s:message>
  <cal:no-uid-conflict/>
</d:error>"#;
        let older = "<s:message>Calendar object with uid already exists in this calendar collection.</s:message>";
        for (status, body) in [(409, current), (400, older), (409, older)] {
            let server = answering(ResponseTemplate::new(status).set_body_string(body)).await;
            let tally = upload(&server, "a", "body").await;
            assert_eq!((tally.skipped, tally.failures.len()), (1, 0), "{status}");
        }
    }

    #[tokio::test]
    async fn other_upload_errors_fail() {
        for (status, body) in [
            (400, "Validation error in iCalendar"),
            (409, ""),
            (301, ""),
            (500, "uid already exists"),
        ] {
            let server = answering(ResponseTemplate::new(status).set_body_string(body)).await;
            let tally = upload(&server, "a", "body").await;
            assert_eq!((tally.skipped, tally.failures.len()), (0, 1), "{status}");
            assert!(tally.failures[0].contains(body));
        }
    }

    #[tokio::test]
    async fn one_failed_delete_does_not_stop_the_others() {
        let server = MockServer::start().await;
        for (name, status) in [("a", 403), ("b", 404), ("c", 204), ("d", 204)] {
            Mock::given(method("DELETE"))
                .and(path(format!("/cal/{name}.ics")))
                .respond_with(ResponseTemplate::new(status))
                .expect(1)
                .mount(&server)
                .await;
        }
        let tally = delete(&server, &["a", "b", "c", "d"], 1).await;
        assert_eq!((tally.done, tally.skipped), (2, 1));
        assert_eq!(tally.failures.len(), 1);
        assert!(tally.failures[0].contains("Deletion of a"));
    }

    #[tokio::test]
    async fn uids_that_are_no_keys_never_reach_the_server() {
        let server = answering(ResponseTemplate::new(204)).await;
        let keys = ["", "#", "?x", "../other/a", "..%2fa", "a b"];
        let tally = delete(&server, &keys, 4).await;
        assert_eq!(tally.skipped, keys.len());
        assert!(server.received_requests().await.unwrap().is_empty());
    }

    #[tokio::test]
    async fn concurrency_is_limited() {
        let delay = Duration::from_millis(100);
        let server = answering(ResponseTemplate::new(204).set_delay(delay)).await;
        let start = Instant::now();
        let tally = delete(&server, &["1", "2", "3", "4", "5", "6"], 2).await;
        assert_eq!(tally.done, 6);
        assert!(start.elapsed() >= delay * 3);
    }

    #[tokio::test]
    async fn export_url() {
        let server = answering(ResponseTemplate::new(200).set_body_string("text")).await;
        let body = Nextcloud::new(test_http(), &account(&server))
            .export(&format!("{}/cal/", server.uri()))
            .await;
        assert_eq!(body.unwrap(), b"text");
        let requests = server.received_requests().await.unwrap();
        assert_eq!(requests[0].url.path(), "/cal/");
        assert_eq!(requests[0].url.query(), Some("export"));
    }

    #[tokio::test]
    async fn calendar_list() {
        let response = |name: &str, resource_type: &str| {
            format!(
                "<d:response><d:href>/remote.php/dav/calendars/alice/{name}</d:href>\
                 <d:propstat><d:prop><d:resourcetype>{resource_type}</d:resourcetype></d:prop>\
                 <d:status>HTTP/1.1 200 OK</d:status></d:propstat></d:response>"
            )
        };
        let xml = format!(
            "<?xml version=\"1.0\"?><d:multistatus xmlns:d=\"DAV:\" \
             xmlns:x1=\"http://nextcloud.com/ns\">{}{}{}</d:multistatus>",
            response("", "<d:collection/>"),
            response("work/", "<d:collection/>"),
            response("old/", "<x1:deleted-calendar/>"),
        );
        let server = answering(ResponseTemplate::new(207).set_body_string(xml)).await;
        let ids = Nextcloud::new(test_http(), &account(&server))
            .calendar_ids()
            .await;
        assert_eq!(ids.unwrap(), ["work"]);
    }

    #[tokio::test]
    async fn calendar_list_reports_unauthorized() {
        let server = answering(ResponseTemplate::new(401).set_body_string("<d:error/>")).await;
        let ids = Nextcloud::new(test_http(), &account(&server))
            .calendar_ids()
            .await;
        let error = format!("{:?}", ids.unwrap_err());
        assert!(error.contains("401"), "{error}");
        assert_eq!(server.received_requests().await.unwrap().len(), 1);
    }

    #[test]
    fn calendar_id_from_href() {
        let href = "/remote.php/dav/calendars/a%20b/work/";
        assert_eq!(calendar_id(href, "a b").as_deref(), Some("work"));
        assert_eq!(calendar_id("/remote.php/dav/calendars/x/", "x"), None);
    }
}
