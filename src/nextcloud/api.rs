//! CalDAV requests. See docs/design.md, rules 3, 5 and 11.

use std::cell::Cell;
use std::future::Future;

use anyhow::{Context, Result, bail};
use futures::{StreamExt, stream};
use log::{debug, warn};
use reqwest::{Method, RequestBuilder, StatusCode};

use super::models::Multistatus;
use crate::config::Account;
use crate::event_group::{ServerGroup, is_valid_key, server_groups};
use crate::http::{DOWNLOAD_TIMEOUT, Http, Reply};
use crate::ical;
use crate::plan::{is_ours, may_replace};

/// Without `deleted-at`, Nextcloud describes calendars in the trash bin as normal calendars.
const CALENDARS_BODY: &str = r#"<?xml version="1.0" encoding="UTF-8"?>
  <d:propfind xmlns:d="DAV:" xmlns:nc="http://nextcloud.com/ns">
    <d:prop>
      <d:resourcetype/>
      <nc:deleted-at/>
    </d:prop>
  </d:propfind>"#;

const OBJECT_BODY: &str = r#"<?xml version="1.0" encoding="UTF-8"?>
  <d:propfind xmlns:d="DAV:" xmlns:cal="urn:ietf:params:xml:ns:caldav">
    <d:prop>
      <d:getetag/>
      <cal:calendar-data/>
    </d:prop>
  </d:propfind>"#;

const MAX_ERROR_BODY_CHARS: usize = 500;
const MISSING: &str = "already gone or stored under another name";
const CHANGED: &str = "changed in Nextcloud in the meantime, the next sync tries again";
const REFUSED: &str = "Nextcloud refused the change although the event is still the same. \
     A proxy may be changing the If-Match header";

/// After this many operations in a row that found the server unavailable, a small request checks whether
/// it really is. If so, the rest is not attempted: retrying every event could take hours.
const MAX_CONSECUTIVE_OUTAGES: usize = 5;

/// What the server did with one event. Not being able to ask it is an `Err`.
#[derive(Debug)]
enum Outcome {
    Done,
    Failed(String),
    /// Not done for the given reason, but nothing the user has to fix.
    Skipped(&'static str),
}

pub struct Upload<'a> {
    pub key: &'a str,
    pub body: String,
    /// The calendar has no event with this UID.
    pub is_new: bool,
}

/// Result of a batch of uploads or deletes.
#[derive(Debug, Default)]
pub struct Tally {
    pub done: usize,
    pub skipped: usize,
    pub failures: Vec<String>,
    /// The server became unavailable, so no further events were attempted.
    pub unavailable: bool,
    pub not_attempted: usize,
}

/// What is stored under the file name of a key.
enum Stored {
    /// The event we may change, with its ETag.
    Ours(String),
    Missing,
    Other,
    Unreadable(String),
}

pub struct Nextcloud<'a> {
    http: Http,
    account: &'a Account,
    feed_id: Option<&'a str>,
}

impl<'a> Nextcloud<'a> {
    pub fn new(http: Http, account: &'a Account, feed_id: Option<&'a str>) -> Self {
        Self {
            http,
            account,
            feed_id,
        }
    }

    pub async fn calendar_ids(&self) -> Result<Vec<String>> {
        let Account { url, username, .. } = self.account;
        let calendars_url = format!("{url}/remote.php/dav/calendars/{username}/");
        let request = self.propfind(&calendars_url, "1", CALENDARS_BODY)?;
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
            .filter(|response| response.is_calendar())
            .filter_map(|response| calendar_id(&response.href, username))
            .collect())
    }

    /// iCalendar data of all events in the calendar.
    pub async fn export(&self, calendar_url: &str) -> Result<Vec<u8>> {
        let request = self
            .request(Method::GET, &format!("{calendar_url}?export"))
            .timeout(DOWNLOAD_TIMEOUT);
        self.http
            .send(request)
            .await
            .and_then(Reply::into_body)
            .with_context(|| format!("Failed to download the calendar {calendar_url}"))
    }

    pub async fn upload_all<'e>(
        &self,
        calendar_url: &str,
        events: impl ExactSizeIterator<Item = Upload<'e>>,
        max_concurrent: usize,
    ) -> Tally {
        let tasks = events.map(|event| async move {
            let action = format!("Upload of {}", event.key);
            (action, self.upload(calendar_url, event).await)
        });
        self.run_all(calendar_url, tasks, max_concurrent).await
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
        self.run_all(calendar_url, tasks, max_concurrent).await
    }

    async fn run_all<F>(
        &self,
        calendar_url: &str,
        tasks: impl ExactSizeIterator<Item = F>,
        max_concurrent: usize,
    ) -> Tally
    where
        F: Future<Output = (String, Result<Outcome>)>,
    {
        let total = tasks.len();
        let outages = Cell::new(0);
        let unavailable = Cell::new(false);
        let (outages, unavailable) = (&outages, &unavailable);
        // Operations already running are always finished, since the server may have done them.
        let tasks = tasks
            .take_while(|_| !unavailable.get())
            .map(|task| async move {
                let (action, result) = task.await;
                outages.set(if result.is_err() {
                    outages.get() + 1
                } else {
                    0
                });
                if outages.get() == MAX_CONSECUTIVE_OUTAGES {
                    // Single events can cause these errors on every sync. They must not block the others.
                    if self.is_available(calendar_url).await {
                        outages.set(0);
                    } else {
                        unavailable.set(true);
                    }
                }
                (action, result)
            });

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
                Ok(Outcome::Failed(reason)) => {
                    tally.failures.push(format!("{action} failed: {reason}"));
                }
                Err(error) => tally.failures.push(format!("{action} failed: {error:#}")),
            }
        }
        tally.unavailable = unavailable.get();
        tally.not_attempted = total - tally.done - tally.skipped - tally.failures.len();
        tally
    }

    async fn is_available(&self, calendar_url: &str) -> bool {
        let Ok(request) = self.propfind(calendar_url, "0", CALENDARS_BODY) else {
            return false;
        };
        let reply = self.http.send(request).await;
        reply.is_ok_and(|reply| check_available(&reply).is_ok())
    }

    async fn upload(&self, calendar_url: &str, event: Upload<'_>) -> Result<Outcome> {
        let Some(url) = resource_url(calendar_url, event.key) else {
            return Ok(Outcome::Failed("invalid key".to_string()));
        };
        let mut request = self
            .change_request(Method::PUT, &url)
            .header("Content-Type", "text/calendar; charset=utf-8")
            .body(event.body);
        let mut checked_etag = None;
        if event.is_new {
            // The export does not show file names: an event with another UID may use ours.
            request = request.header("If-None-Match", "*");
        } else {
            match self.stored(&url, event.key, may_replace).await? {
                Stored::Ours(etag) => {
                    request = request.header("If-Match", &etag);
                    checked_etag = Some(etag);
                }
                Stored::Missing | Stored::Other => {
                    return Ok(Outcome::Skipped(
                        "the event is stored under another name or now belongs to another feed",
                    ));
                }
                Stored::Unreadable(reason) => return Ok(Outcome::Failed(reason)),
            }
        }
        let reply = self.http.send(request).await?;
        match reply.status {
            StatusCode::OK | StatusCode::CREATED | StatusCode::NO_CONTENT => Ok(Outcome::Done),
            StatusCode::PRECONDITION_FAILED => match checked_etag {
                Some(etag) => self.refused(&url, event.key, may_replace, &etag).await,
                None => Ok(Outcome::Skipped(
                    "already uploaded, or another event is stored under this name",
                )),
            },
            _ if is_uid_conflict(&reply) => Ok(Outcome::Skipped(
                "an event with this UID is stored under another name",
            )),
            _ => failed(&reply),
        }
    }

    async fn delete(&self, calendar_url: &str, key: &str) -> Result<Outcome> {
        let Some(url) = resource_url(calendar_url, key) else {
            return Ok(Outcome::Skipped("the UID was not written by this tool"));
        };
        let etag = match self.stored(&url, key, is_ours).await? {
            Stored::Ours(etag) => etag,
            Stored::Missing => return Ok(Outcome::Skipped(MISSING)),
            Stored::Other => {
                return Ok(Outcome::Skipped(
                    "another event is stored under this name, or it now belongs to another feed",
                ));
            }
            Stored::Unreadable(reason) => return Ok(Outcome::Failed(reason)),
        };
        let request = self
            .change_request(Method::DELETE, &url)
            .header("Schedule-Reply", "F")
            .header("If-Match", &etag);
        let reply = self.http.send(request).await?;
        match reply.status {
            StatusCode::OK | StatusCode::NO_CONTENT => Ok(Outcome::Done),
            StatusCode::NOT_FOUND => Ok(Outcome::Skipped(MISSING)),
            StatusCode::PRECONDITION_FAILED => self.refused(&url, key, is_ours, &etag).await,
            _ => failed(&reply),
        }
    }

    /// Explains a 412. If the event is still the one we checked, the next sync would fail as well, so
    /// this must not look like a harmless skip.
    async fn refused(
        &self,
        url: &str,
        key: &str,
        may_change: fn(&ServerGroup, Option<&str>) -> bool,
        checked_etag: &str,
    ) -> Result<Outcome> {
        Ok(match self.stored(url, key, may_change).await? {
            Stored::Ours(etag) if etag == checked_etag => Outcome::Failed(REFUSED.to_string()),
            Stored::Unreadable(reason) => Outcome::Failed(reason),
            Stored::Ours(_) | Stored::Missing | Stored::Other => Outcome::Skipped(CHANGED),
        })
    }

    /// Looks before replacing or deleting: the export does not show file names, so another event could
    /// use this one. Another feed may also have adopted the event since the export.
    ///
    /// Asks for the ETag as a property: proxies that compress responses change the ETag header, for
    /// example to `W/"...-gzip"`, and Nextcloud rejects such a value in `If-Match`.
    async fn stored(
        &self,
        url: &str,
        key: &str,
        may_change: fn(&ServerGroup, Option<&str>) -> bool,
    ) -> Result<Stored> {
        let request = self.propfind(url, "0", OBJECT_BODY)?;
        let reply = self.http.send(request).await?;
        if reply.status == StatusCode::NOT_FOUND {
            return Ok(Stored::Missing);
        }
        if !reply.status.is_success() {
            check_available(&reply)?;
            return Ok(Stored::Unreadable(describe(&reply)));
        }
        let object = serde_xml_rs::from_reader(reply.body.as_slice())
            .ok()
            .and_then(Multistatus::into_object);
        let Some((etag, data)) = object else {
            // Without an ETag, a change made in the meantime could be overwritten.
            let reason = "Nextcloud did not return the stored event and its ETag";
            return Ok(Stored::Unreadable(reason.to_string()));
        };
        let is_ours = ical::parse(&data).is_ok_and(|calendars| {
            let groups = server_groups(&calendars);
            groups
                .get(key)
                .is_some_and(|group| may_change(group, self.feed_id))
        });
        Ok(if is_ours {
            Stored::Ours(etag)
        } else {
            Stored::Other
        })
    }

    /// Without the header, Nextcloud mails a cancellation to all attendees when an event uploaded by
    /// version 1.0.1 is replaced or deleted.
    fn change_request(&self, method: Method, url: &str) -> RequestBuilder {
        self.request(method, url).header("x-nc-scheduling", "false")
    }

    fn propfind(&self, url: &str, depth: &str, body: &'static str) -> Result<RequestBuilder> {
        Ok(self
            .request(Method::from_bytes(b"PROPFIND")?, url)
            .header("Depth", depth)
            .header("Content-Type", "application/xml")
            .body(body))
    }

    fn request(&self, method: Method, url: &str) -> RequestBuilder {
        self.http
            .request(method, url)
            .basic_auth(&self.account.username, Some(&self.account.password))
    }
}

/// Keys are already percent-encoded. Anything else could address another resource: `#` as key would
/// delete the whole calendar.
fn resource_url(calendar_url: &str, key: &str) -> Option<String> {
    is_valid_key(key).then(|| format!("{calendar_url}{key}.ics"))
}

/// Current Nextcloud versions send 409 with a `no-uid-conflict` element, older ones 400 with only a message.
fn is_uid_conflict(reply: &Reply) -> bool {
    let body = String::from_utf8_lossy(&reply.body).to_lowercase();
    let has_message = matches!(reply.status, StatusCode::BAD_REQUEST | StatusCode::CONFLICT)
        && body.contains("uid already exists");
    has_message || (reply.status.is_client_error() && body.contains("no-uid-conflict"))
}

fn failed(reply: &Reply) -> Result<Outcome> {
    check_available(reply)?;
    Ok(Outcome::Failed(describe(reply)))
}

/// 500 does not count as unavailable: Nextcloud also answers it for single broken events.
fn check_available(reply: &Reply) -> Result<()> {
    match reply.status {
        StatusCode::BAD_GATEWAY
        | StatusCode::SERVICE_UNAVAILABLE
        | StatusCode::GATEWAY_TIMEOUT
        | StatusCode::TOO_MANY_REQUESTS => bail!(describe(reply)),
        _ => Ok(()),
    }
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

/// Answer to the PROPFIND for a single event.
#[cfg(test)]
pub(crate) fn object_response(etag: &str, event: &str) -> wiremock::ResponseTemplate {
    let escape = |text: &str| text.replace('&', "&amp;").replace('<', "&lt;");
    wiremock::ResponseTemplate::new(207).set_body_string(format!(
        "<?xml version=\"1.0\"?><d:multistatus xmlns:d=\"DAV:\" \
         xmlns:cal=\"urn:ietf:params:xml:ns:caldav\"><d:response><d:href>/cal/x.ics</d:href>\
         <d:propstat><d:prop><d:getetag>{}</d:getetag><cal:calendar-data>{}</cal:calendar-data>\
         </d:prop><d:status>HTTP/1.1 200 OK</d:status></d:propstat></d:response></d:multistatus>",
        escape(etag),
        escape(event)
    ))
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

    fn stored_event(uid: &str) -> ResponseTemplate {
        // Folding and characters with a meaning in XML must survive.
        let event = format!(
            "BEGIN:VCALENDAR\r\nBEGIN:VEVENT\r\nSUMMARY:a <b> & \r\n  c\r\nUID:{uid}\r\n\
             X-SYN\r\n CED:TRUE\r\nEND:VEVENT\r\nEND:VCALENDAR\r\n"
        );
        object_response("\"tag\"", &event)
    }

    /// Holds our event under every name and gives the same answer to all writes.
    async fn answering_writes(response: ResponseTemplate) -> MockServer {
        let server = MockServer::start().await;
        Mock::given(method("PROPFIND"))
            .respond_with(|request: &wiremock::Request| {
                let name = request.url.path().rsplit('/').next().unwrap();
                stored_event(name.trim_end_matches(".ics"))
            })
            .mount(&server)
            .await;
        Mock::given(any())
            .respond_with(response)
            .mount(&server)
            .await;
        server
    }

    async fn write(server: &MockServer, key: &str, body: &str, is_new: bool) -> Tally {
        let body = body.to_string();
        Nextcloud::new(test_http(), &account(server), None)
            .upload_all(
                &format!("{}/cal/", server.uri()),
                std::iter::once(Upload { key, body, is_new }),
                4,
            )
            .await
    }

    async fn upload(server: &MockServer, key: &str, body: &str) -> Tally {
        write(server, key, body, true).await
    }

    async fn delete(server: &MockServer, keys: &[&str], max_concurrent: usize) -> Tally {
        let keys: Vec<String> = keys.iter().map(|key| key.to_string()).collect();
        Nextcloud::new(test_http(), &account(server), None)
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
        let server = answering_writes(ResponseTemplate::new(503)).await;
        upload(&server, "a", "body").await;
        delete(&server, &["a"], 4).await;

        let mut requests = server.received_requests().await.unwrap();
        requests.retain(|request| request.method.as_str() != "PROPFIND");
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
            Mock::given(method("PROPFIND"))
                .and(path(format!("/cal/{name}.ics")))
                .respond_with(stored_event(name))
                .mount(&server)
                .await;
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
        let keys = ["", "#", "?x", "../other/a", "..%2fa", "a b", "%64entist"];
        let tally = delete(&server, &keys, 4).await;
        assert_eq!(tally.skipped, keys.len());
        assert!(server.received_requests().await.unwrap().is_empty());
    }

    #[tokio::test]
    async fn concurrency_is_limited() {
        let delay = Duration::from_millis(100);
        let server = answering_writes(ResponseTemplate::new(204).set_delay(delay)).await;
        let start = Instant::now();
        let tally = delete(&server, &["1", "2", "3", "4", "5", "6"], 2).await;
        assert_eq!(tally.done, 6);
        assert!(start.elapsed() >= delay * 3);
    }

    #[tokio::test]
    async fn changes_only_the_event_it_has_seen() {
        let server = answering_writes(ResponseTemplate::new(412)).await;
        // The event never changes here, so the refusal is a failure.
        for tally in [
            write(&server, "a", "body", false).await,
            delete(&server, &["a"], 1).await,
        ] {
            assert_eq!((tally.skipped, tally.failures.len()), (0, 1));
            assert!(tally.failures[0].contains("If-Match"));
        }
        for request in server.received_requests().await.unwrap() {
            if request.method.as_str() != "PROPFIND" {
                assert_eq!(request.headers["if-match"], "\"tag\"");
            }
        }
    }

    #[tokio::test]
    async fn never_changes_another_event_under_our_name() {
        let own = "BEGIN:VCALENDAR\nBEGIN:VEVENT\nUID:a\nEND:VEVENT\nEND:VCALENDAR";
        let ours = "BEGIN:VCALENDAR\nBEGIN:VEVENT\nUID:a\nX-SYNCED:TRUE\nEND:VEVENT\nEND:VCALENDAR";
        for (response, skipped) in [
            (stored_event("other"), 1),
            (object_response("\"tag\"", own), 1),
            (object_response("\"tag\"", "no calendar"), 1),
            // Not protected against changes in the meantime.
            (object_response("", ours), 0),
            (ResponseTemplate::new(200).set_body_string("<html>"), 0),
            (ResponseTemplate::new(404), 1),
            (ResponseTemplate::new(403), 0),
        ] {
            let server = answering(response).await;
            for tally in [
                write(&server, "a", "body", false).await,
                delete(&server, &["a"], 1).await,
            ] {
                assert_eq!((tally.done, tally.skipped), (0, skipped));
                assert_eq!(tally.failures.len(), 1 - skipped);
            }
            let requests = server.received_requests().await.unwrap();
            assert!(requests.iter().all(|r| r.method.as_str() == "PROPFIND"));
        }
    }

    #[tokio::test]
    async fn gives_up_when_the_server_is_unavailable() {
        let keys: Vec<String> = (0..50).map(|n| n.to_string()).collect();
        let keys: Vec<&str> = keys.iter().map(String::as_str).collect();
        for (status, unavailable) in [(503, true), (500, false), (403, false)] {
            let server = answering(ResponseTemplate::new(status)).await;
            let tally = delete(&server, &keys, 1).await;
            assert_eq!(tally.unavailable, unavailable, "{status}");
            let failed = if unavailable {
                MAX_CONSECUTIVE_OUTAGES
            } else {
                50
            };
            assert_eq!(tally.failures.len(), failed, "{status}");
            assert_eq!(tally.not_attempted, 50 - failed, "{status}");
        }
    }

    #[tokio::test]
    async fn events_that_always_fail_do_not_block_the_others() {
        let server = MockServer::start().await;
        Mock::given(method("PROPFIND"))
            .and(path("/cal/"))
            .respond_with(ResponseTemplate::new(207))
            .expect(2)
            .mount(&server)
            .await;
        Mock::given(path("/cal/good.ics"))
            .respond_with(ResponseTemplate::new(404))
            .expect(1)
            .mount(&server)
            .await;
        Mock::given(any())
            .respond_with(ResponseTemplate::new(502))
            .mount(&server)
            .await;
        let keys = ["0", "1", "2", "3", "4", "5", "6", "7", "8", "9", "good"];
        let tally = delete(&server, &keys, 1).await;
        assert!(!tally.unavailable);
        assert_eq!((tally.failures.len(), tally.skipped), (10, 1));
        assert_eq!(tally.not_attempted, 0);
    }

    #[tokio::test]
    async fn finishes_running_requests_before_giving_up() {
        let server = MockServer::start().await;
        Mock::given(method("PROPFIND"))
            .and(path("/cal/slow.ics"))
            .respond_with(stored_event("slow"))
            .mount(&server)
            .await;
        Mock::given(method("DELETE"))
            .and(path("/cal/slow.ics"))
            .respond_with(ResponseTemplate::new(204).set_delay(Duration::from_millis(700)))
            .expect(1)
            .mount(&server)
            .await;
        Mock::given(any())
            .respond_with(ResponseTemplate::new(503))
            .mount(&server)
            .await;
        let mut keys = vec!["slow"];
        keys.extend(["x"; 100]);
        let tally = delete(&server, &keys, 2).await;
        assert!(tally.unavailable);
        assert_eq!(tally.done, 1);
        assert!(tally.not_attempted > 0);
        assert_eq!(tally.failures.len() + tally.not_attempted, 100);
    }

    #[tokio::test]
    async fn checks_the_feed_again_before_changing_an_event() {
        // (feed of the stored event, our feed, may replace, may delete)
        for (stored, ours, replace, remove) in [
            (Some("home"), None, 0, 0),
            (Some("home"), Some("work"), 0, 0),
            (Some("work"), Some("work"), 1, 1),
            (None, Some("work"), 1, 0),
            (None, None, 1, 1),
        ] {
            let tag = stored.map_or(String::new(), |id| format!("X-NC-ICS-SYNC-FEED:{id}\n"));
            let event = format!(
                "BEGIN:VCALENDAR\nBEGIN:VEVENT\nUID:a\nX-SYNCED:TRUE\n{tag}END:VEVENT\nEND:VCALENDAR"
            );
            let server = MockServer::start().await;
            Mock::given(method("PROPFIND"))
                .respond_with(object_response("\"tag\"", &event))
                .mount(&server)
                .await;
            for (verb, expected) in [("PUT", replace), ("DELETE", remove)] {
                Mock::given(method(verb))
                    .respond_with(ResponseTemplate::new(204))
                    .expect(expected)
                    .mount(&server)
                    .await;
            }
            let account = account(&server);
            let nextcloud = Nextcloud::new(test_http(), &account, ours);
            let url = format!("{}/cal/", server.uri());
            let upload = Upload {
                key: "a",
                body: "body".to_string(),
                is_new: false,
            };
            let uploads = nextcloud.upload_all(&url, std::iter::once(upload), 1);
            assert_eq!(uploads.await.done as u64, replace, "{stored:?} {ours:?}");
            let deletes = nextcloud.delete_all(&url, &["a".to_string()], 1).await;
            assert_eq!(deletes.done as u64, remove, "{stored:?} {ours:?}");
        }
    }

    #[tokio::test]
    async fn export_url() {
        let server = answering(ResponseTemplate::new(200).set_body_string("text")).await;
        let body = Nextcloud::new(test_http(), &account(&server), None)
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
             xmlns:cal=\"urn:ietf:params:xml:ns:caldav\" \
             xmlns:x1=\"http://nextcloud.com/ns\">{}{}{}{}</d:multistatus>",
            response("", "<d:collection/>"),
            response("work/", "<d:collection/><cal:calendar/>"),
            response("inbox/", "<d:collection/><cal:schedule-inbox/>"),
            response("old/", "<d:collection/><x1:deleted-calendar/>"),
        );
        let server = answering(ResponseTemplate::new(207).set_body_string(xml)).await;
        let ids = Nextcloud::new(test_http(), &account(&server), None)
            .calendar_ids()
            .await;
        assert_eq!(ids.unwrap(), ["work"]);
    }

    #[tokio::test]
    async fn calendar_list_reports_unauthorized() {
        let server = answering(ResponseTemplate::new(401).set_body_string("<d:error/>")).await;
        let ids = Nextcloud::new(test_http(), &account(&server), None)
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
