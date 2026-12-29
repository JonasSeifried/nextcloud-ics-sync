//! Black-box tests: the real binary against an in-memory Nextcloud calendar. See docs/design.md.

use std::{
    collections::{BTreeMap, HashMap, VecDeque},
    hash::{DefaultHasher, Hash, Hasher},
    process::Stdio,
    sync::{Arc, Mutex, MutexGuard},
    time::{Duration, Instant},
};

use tempfile::TempDir;
use wiremock::{Mock, MockServer, Request, Respond, ResponseTemplate, matchers::any};

const CALENDAR_PATH: &str = "/remote.php/dav/calendars/alice/work/";
const HOME_PATH: &str = "/remote.php/dav/calendars/alice/";
const FEED_PATH: &str = "/feed/TOPSECRET-path/calendar.ics";
const FEED_QUERY: &str = "token=TOPSECRET-query";
/// alice:nc-secret
const NEXTCLOUD_AUTH: &str = "Basic YWxpY2U6bmMtc2VjcmV0";
/// feeduser:feed-secret
const FEED_AUTH: &str = "Basic ZmVlZHVzZXI6ZmVlZC1zZWNyZXQ=";
/// Must never show up in the output of any run.
const SECRETS: [&str; 3] = ["TOPSECRET", "nc-secret", "feed-secret"];

// ---------------------------------------------------------------- fake server

#[derive(Default)]
struct State {
    feed_status: u16,
    feed_body: Vec<u8>,
    feed_auth: bool,
    feed_redirect: Option<String>,
    /// Replaces the generated export.
    export_override: Option<String>,
    /// Resource name without `.ics`, exactly as in the request path, to its body.
    store: BTreeMap<String, String>,
    /// Answers used up before a PUT or DELETE of this key works: status and Retry-After.
    fail_next: HashMap<String, VecDeque<(u16, Option<u32>)>>,
    fail_always: HashMap<String, u16>,
    /// Bodies that replace the stored ones right after the tool has looked at them.
    change_after_check: HashMap<String, String>,
    /// A proxy changes the If-Match header, so that it never matches.
    breaks_if_match: bool,
    write_delay: Duration,
    writes: Vec<Write>,
}

#[derive(Clone)]
struct Write {
    method: String,
    key: String,
    at: Instant,
    content_type: String,
    scheduling: String,
    if_match: String,
}

struct FakeNextcloud(Arc<Mutex<State>>);

impl Respond for FakeNextcloud {
    fn respond(&self, request: &Request) -> ResponseTemplate {
        let mut state = self.0.lock().unwrap();
        let header = |name: &str| {
            let value = request.headers.get(name);
            value.map_or(String::new(), |v| v.to_str().unwrap().to_string())
        };
        let path = request.url.path();
        let method = request.method.as_str();

        if path == FEED_PATH {
            if state.feed_auth && header("authorization") != FEED_AUTH {
                return ResponseTemplate::new(401);
            }
            if let Some(location) = &state.feed_redirect {
                return ResponseTemplate::new(302).insert_header("location", location.as_str());
            }
            return ResponseTemplate::new(state.feed_status)
                .set_body_raw(state.feed_body.clone(), "text/calendar");
        }
        if let Some(rest) = path.strip_prefix("/redirect") {
            return ResponseTemplate::new(302).insert_header("location", rest);
        }
        if path == "/moved/TOPSECRET-moved.ics" {
            assert_eq!(
                header("referer"),
                "",
                "reveals the feed URL to another host"
            );
            return ResponseTemplate::new(200)
                .set_body_raw(state.feed_body.clone(), "text/calendar");
        }
        if header("authorization") != NEXTCLOUD_AUTH {
            return ResponseTemplate::new(401);
        }
        if method == "PROPFIND" && path == HOME_PATH {
            let body = calendar_list(std::str::from_utf8(&request.body).unwrap());
            return ResponseTemplate::new(207).set_body_raw(body, "application/xml");
        }
        let Some(name) = path.strip_prefix(CALENDAR_PATH) else {
            return ResponseTemplate::new(404);
        };
        if method == "GET" && name.is_empty() && request.url.query() == Some("export") {
            let body = state.export_override.clone();
            let body = body.unwrap_or_else(|| export(&state.store));
            return ResponseTemplate::new(200).set_body_raw(body, "text/calendar");
        }

        let Some(key) = name.strip_suffix(".ics").filter(|k| !k.contains('/')) else {
            return ResponseTemplate::new(404);
        };
        if method == "GET" || method == "PROPFIND" {
            let Some(body) = state.store.get(key).cloned() else {
                return ResponseTemplate::new(404).set_body_raw(NOT_FOUND, "application/xml");
            };
            if let Some(changed) = state.change_after_check.remove(key) {
                state.store.insert(key.to_string(), changed);
            }
            let etag = etag(&body);
            if method == "PROPFIND" {
                return ResponseTemplate::new(207)
                    .set_body_raw(object_properties(path, &etag, &body), "application/xml");
            }
            // What arrives after Caddy has compressed the response and Cloudflare unpacked it.
            let etag = format!("W/{}-gzip\"", etag.trim_end_matches('"'));
            return ResponseTemplate::new(200)
                .insert_header("etag", etag)
                .set_body_raw(body, "text/calendar");
        }
        state.writes.push(Write {
            method: method.to_string(),
            key: key.to_string(),
            at: Instant::now(),
            content_type: header("content-type"),
            scheduling: header("x-nc-scheduling"),
            if_match: header("if-match"),
        });
        let delay = state.write_delay;
        let planned = state.fail_next.get_mut(key).and_then(VecDeque::pop_front);
        let planned = planned.or(state.fail_always.get(key).map(|status| (*status, None)));
        if let Some((status, retry_after)) = planned {
            let mut response = ResponseTemplate::new(status).set_body_string("planned failure");
            if let Some(seconds) = retry_after {
                response = response.insert_header("retry-after", seconds.to_string());
            }
            return response;
        }
        let if_match = header("if-match");
        let current = state.store.get(key).map(|body| etag(body));
        let is_outdated =
            !if_match.is_empty() && (state.breaks_if_match || current != Some(if_match));
        let response = match method {
            _ if is_outdated => {
                ResponseTemplate::new(412).set_body_raw(PRECONDITION_FAILED, "application/xml")
            }
            "PUT" if header("if-none-match") == "*" && state.store.contains_key(key) => {
                ResponseTemplate::new(412).set_body_raw(PRECONDITION_FAILED, "application/xml")
            }
            "PUT" => {
                let body = String::from_utf8(request.body.clone()).expect("PUT body is UTF-8");
                state.put(key, body)
            }
            "DELETE" if state.store.remove(key).is_some() => ResponseTemplate::new(204),
            "DELETE" => ResponseTemplate::new(404).set_body_raw(NOT_FOUND, "application/xml"),
            _ => ResponseTemplate::new(405),
        };
        response.set_delay(delay)
    }
}

impl State {
    /// Enforces what Nextcloud enforces: one UID per resource, one resource per UID.
    fn put(&mut self, key: &str, body: String) -> ResponseTemplate {
        let uids: Vec<_> = events(&body).iter().map(|e| value(e, "UID")).collect();
        if uids.is_empty() || uids.iter().any(|uid| uid.is_none() || *uid != uids[0]) {
            return ResponseTemplate::new(415).set_body_string("not exactly one UID");
        }
        let conflict = self
            .store
            .iter()
            .any(|(other, stored)| other != key && value(&events(stored)[0], "UID") == uids[0]);
        if conflict {
            return ResponseTemplate::new(409).set_body_raw(UID_CONFLICT, "application/xml");
        }
        let created = self.store.insert(key.to_string(), body).is_none();
        ResponseTemplate::new(if created { 201 } else { 204 })
    }
}

fn etag(body: &str) -> String {
    let mut hasher = DefaultHasher::new();
    body.hash(&mut hasher);
    format!("\"{:x}\"", hasher.finish())
}

/// Shaped like the answer of Nextcloud 33.0.12.
fn object_properties(path: &str, etag: &str, body: &str) -> String {
    let escape = |text: &str| {
        let text = text.replace('&', "&amp;").replace('"', "&quot;");
        text.replace('<', "&lt;").replace('>', "&gt;")
    };
    format!(
        "<?xml version=\"1.0\"?>\n<d:multistatus xmlns:d=\"DAV:\" \
         xmlns:cal=\"urn:ietf:params:xml:ns:caldav\"><d:response><d:href>{path}</d:href>\
         <d:propstat><d:prop><d:getetag>{}</d:getetag><cal:calendar-data>{}</cal:calendar-data>\
         </d:prop><d:status>HTTP/1.1 200 OK</d:status></d:propstat></d:response></d:multistatus>",
        escape(etag),
        escape(body)
    )
}

/// Like Nextcloud: one VCALENDAR with the components of all objects, each timezone once.
fn export(store: &BTreeMap<String, String>) -> String {
    let mut timezones: Vec<Vec<String>> = Vec::new();
    let mut others = Vec::new();
    for component in store.values().flat_map(|body| components(body)) {
        if component[0] != "BEGIN:VTIMEZONE" {
            others.push(component);
        } else if !timezones.contains(&component) {
            timezones.push(component);
        }
    }
    let mut out = String::from("BEGIN:VCALENDAR\r\nVERSION:2.0\r\nX-WR-CALNAME:work\r\n");
    for line in timezones.iter().chain(&others).flatten() {
        out += line;
        out += "\r\n";
    }
    out + "END:VCALENDAR\r\n"
}

/// Recorded from Nextcloud 33.0.12.
const UID_CONFLICT: &str = r#"<?xml version="1.0" encoding="utf-8"?>
<d:error xmlns:d="DAV:" xmlns:s="http://sabredav.org/ns">
  <s:exception>OCA\DAV\Exception\UidConflict</s:exception>
  <s:message>Calendar object with uid already exists in this calendar collection.</s:message>
  <cal:no-uid-conflict xmlns:cal="urn:ietf:params:xml:ns:caldav">
    <d:href xmlns:d="DAV:">/remote.php/dav/calendars/alice/work/other.ics</d:href>
  </cal:no-uid-conflict>
</d:error>
"#;

/// Recorded from Nextcloud 33.0.12.
const NOT_FOUND: &str = r#"<?xml version="1.0" encoding="utf-8"?>
<d:error xmlns:d="DAV:" xmlns:s="http://sabredav.org/ns">
  <s:exception>Sabre\DAV\Exception\NotFound</s:exception>
  <s:message>Calendar object not found</s:message>
</d:error>
"#;

/// Recorded from Nextcloud 33.0.12.
const PRECONDITION_FAILED: &str = r#"<?xml version="1.0" encoding="utf-8"?>
<d:error xmlns:d="DAV:" xmlns:s="http://sabredav.org/ns">
  <s:exception>Sabre\DAV\Exception\PreconditionFailed</s:exception>
  <s:message>An If-None-Match header was specified, but the ETag matched (or * was specified).</s:message>
  <s:header>If-None-Match</s:header>
</d:error>
"#;

/// Shaped like the answers of Nextcloud 33.0.12 for the calendars of a user. Only a property that no
/// plugin knows makes it reveal which calendars are in the trash bin.
fn calendar_list(request: &str) -> String {
    let optional = ["d:displayname", "cs:getctag", "nc:deleted-at"];
    let mut asked = optional.into_iter().filter(|name| request.contains(name));
    let asked = asked.next();
    let revealing = asked.is_some();
    let entries = [
        ("", "", false),
        ("personal/", "<cal:calendar/>", true),
        ("work/", "<cal:calendar/>", true),
        (
            "trashed-one/",
            if revealing {
                "<x1:deleted-calendar xmlns:x1=\"http://nextcloud.com/ns\"/>"
            } else {
                "<cal:calendar/>"
            },
            true,
        ),
        ("inbox/", "<cal:schedule-inbox/>", false),
        ("outbox/", "<cal:schedule-outbox/>", false),
        ("trashbin/", "", false),
        ("subscription/", "<cs:subscribed/>", true),
    ];
    let mut out = String::from(
        "<?xml version=\"1.0\"?>\n<d:multistatus xmlns:d=\"DAV:\" \
         xmlns:cal=\"urn:ietf:params:xml:ns:caldav\" xmlns:cs=\"http://calendarserver.org/ns/\" \
         xmlns:nc=\"http://nextcloud.com/ns\">",
    );
    for (name, kind, has_details) in entries {
        // Only deleted calendars have a deletion date.
        let found = match asked {
            Some("nc:deleted-at") => name == "trashed-one/",
            _ => has_details,
        };
        let (value, missing) = match asked {
            Some(property) if found => (format!("<{property}>x</{property}>"), String::new()),
            Some(property) => {
                let status = "<d:status>HTTP/1.1 404 Not Found</d:status>";
                let missing = format!("<d:prop><{property}/></d:prop>{status}");
                let missing = format!("<d:propstat>{missing}</d:propstat>");
                (String::new(), missing)
            }
            None => (String::new(), String::new()),
        };
        out += &format!(
            "<d:response><d:href>{HOME_PATH}{name}</d:href><d:propstat><d:prop>\
             <d:resourcetype><d:collection/>{kind}</d:resourcetype>{value}</d:prop>\
             <d:status>HTTP/1.1 200 OK</d:status></d:propstat>{missing}</d:response>"
        );
    }
    out + "</d:multistatus>"
}

// ------------------------------------------------------------------- harness

struct Sim {
    server: MockServer,
    state: Arc<Mutex<State>>,
    dir: TempDir,
}

struct Output {
    success: bool,
    text: String,
}

impl Output {
    #[track_caller]
    fn ok(self) -> Self {
        assert!(self.success, "expected success, got:\n{}", self.text);
        self
    }

    #[track_caller]
    fn failed(self) -> Self {
        assert!(!self.success, "expected failure, got:\n{}", self.text);
        assert!(!self.text.contains("panicked"), "panic:\n{}", self.text);
        self
    }

    #[track_caller]
    fn mentions(self, text: &str) -> Self {
        assert!(self.text.contains(text), "no {text:?} in:\n{}", self.text);
        self
    }
}

impl Sim {
    async fn new(feed: &str) -> Self {
        let state = Arc::new(Mutex::new(State {
            feed_status: 200,
            feed_body: feed.as_bytes().to_vec(),
            ..State::default()
        }));
        let server = MockServer::start().await;
        Mock::given(any())
            .respond_with(FakeNextcloud(state.clone()))
            .mount(&server)
            .await;
        Self {
            server,
            state,
            dir: tempfile::tempdir().unwrap(),
        }
    }

    fn state(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap()
    }

    fn set_feed(&self, feed: &str) {
        self.state().feed_body = feed.as_bytes().to_vec();
    }

    fn feed_url(&self) -> String {
        format!("{}{FEED_PATH}?{FEED_QUERY}", self.server.uri())
    }

    async fn sync(&self) -> Output {
        self.run(&[], &[]).await
    }

    async fn sync_with(&self, env: &[(&str, &str)]) -> Output {
        self.run(&[], env).await
    }

    /// Runs the binary with only the given environment. An empty value removes a default variable.
    async fn run(&self, args: &[&str], env: &[(&str, &str)]) -> Output {
        let feed_url = self.feed_url();
        let server_url = self.server.uri();
        let mut vars = BTreeMap::from([
            ("NEXTCLOUD_URL", server_url.as_str()),
            ("NEXTCLOUD_USERNAME", "alice"),
            ("NEXTCLOUD_PASSWORD", "nc-secret"),
            ("CALENDAR_ID", "work"),
            ("ICS_URL", feed_url.as_str()),
            ("RUST_LOG", "debug"),
            ("NO_PROXY", "127.0.0.1"),
        ]);
        vars.extend(env.iter().copied());
        vars.retain(|_, value| !value.is_empty());

        let mut command = tokio::process::Command::new(env!("CARGO_BIN_EXE_nextcloud-ics-sync"));
        command
            .args(args)
            .current_dir(self.dir.path())
            .env_clear()
            .envs(vars)
            .stdin(Stdio::null())
            .kill_on_drop(true);
        // Windows sockets do not work without it.
        if let Some(root) = std::env::var_os("SYSTEMROOT") {
            command.env("SYSTEMROOT", root);
        }
        let output = tokio::time::timeout(Duration::from_secs(60), command.output())
            .await
            .expect("binary did not finish in time")
            .unwrap();
        let text = format!(
            "{}\n{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
        for secret in SECRETS {
            assert!(!text.contains(secret), "{secret} leaked:\n{text}");
        }
        Output {
            success: output.status.success(),
            text,
        }
    }

    /// Stores an event as if someone else had written it.
    fn store(&self, name: &str, event: &str) {
        self.state().store.insert(name.to_string(), calendar(event));
    }

    /// Rewrites a stored object as an edit on the server would.
    #[track_caller]
    fn edit(&self, key: &str, from: &str, to: &str) {
        let body = self.stored(key);
        assert!(body.contains(from), "{from:?} not in {body}");
        let body = body.replace(from, to);
        self.state().store.insert(key.to_string(), body);
    }

    #[track_caller]
    fn stored(&self, key: &str) -> String {
        let state = self.state();
        match state.store.get(key) {
            Some(body) => body.clone(),
            None => panic!("{key} not stored, only {:?}", state.store.keys()),
        }
    }

    fn keys(&self) -> Vec<String> {
        self.state().store.keys().cloned().collect()
    }

    /// Writes since the last call as sorted "PUT key" / "DELETE key".
    fn take_writes(&self) -> Vec<String> {
        let mut writes: Vec<_> = std::mem::take(&mut self.state().writes)
            .iter()
            .map(|w| format!("{} {}", w.method, w.key))
            .collect();
        writes.sort();
        writes
    }
}

// ------------------------------------------------------------- iCalendar text

fn calendar(components: &str) -> String {
    format!("BEGIN:VCALENDAR\r\nVERSION:2.0\r\nPRODID:-//test//EN\r\n{components}END:VCALENDAR\r\n")
}

/// An event with the given extra lines (LF separated).
fn event(uid: &str, extra: &str) -> String {
    let mut out = format!(
        "BEGIN:VEVENT\r\nUID:{uid}\r\nDTSTAMP:20350101T000000Z\r\n\
         DTSTART:20350102T100000Z\r\nDTEND:20350102T110000Z\r\n"
    );
    for line in extra.lines() {
        out += line;
        out += "\r\n";
    }
    out + "END:VEVENT\r\n"
}

fn timezone(tzid: &str, offset: &str) -> String {
    format!(
        "BEGIN:VTIMEZONE\r\nTZID:{tzid}\r\nBEGIN:STANDARD\r\nDTSTART:19700101T000000\r\n\
         TZOFFSETFROM:{offset}\r\nTZOFFSETTO:{offset}\r\nEND:STANDARD\r\nEND:VTIMEZONE\r\n"
    )
}

fn unfold(body: &str) -> Vec<String> {
    let body = body.replace("\r\n", "\n");
    let body = body.replace("\n ", "").replace("\n\t", "");
    body.lines().map(str::to_string).collect()
}

/// Unfolded lines of every component directly inside a VCALENDAR.
fn components(body: &str) -> Vec<Vec<String>> {
    let mut found: Vec<Vec<String>> = Vec::new();
    let mut depth = 0;
    for line in unfold(body) {
        if line.starts_with("BEGIN:") {
            depth += 1;
            if depth == 2 {
                found.push(Vec::new());
            }
        }
        if depth >= 2 {
            found.last_mut().unwrap().push(line.clone());
        }
        if line.starts_with("END:") {
            depth -= 1;
        }
    }
    found
}

fn events(body: &str) -> Vec<Vec<String>> {
    let mut found = components(body);
    found.retain(|c| c[0] == "BEGIN:VEVENT");
    found
}

fn timezone_ids(body: &str) -> Vec<String> {
    let mut ids: Vec<_> = components(body)
        .iter()
        .filter(|c| c[0] == "BEGIN:VTIMEZONE")
        .map(|c| value(c, "TZID").unwrap())
        .collect();
    ids.sort();
    ids
}

/// Values of all properties with this name.
fn values(component: &[String], name: &str) -> Vec<String> {
    let matching = component.iter().filter_map(|line| {
        let rest = line.strip_prefix(name)?;
        let is_match = rest.starts_with(':') || rest.starts_with(';');
        is_match.then(|| rest[rest.find(':').unwrap() + 1..].to_string())
    });
    matching.collect()
}

fn value(component: &[String], name: &str) -> Option<String> {
    values(component, name).into_iter().next()
}

#[track_caller]
fn assert_has_line(component: &[String], line: &str) {
    assert!(
        component.iter().any(|l| l == line),
        "no line {line:?} in {component:#?}"
    );
}

const NO_WRITES: [&str; 0] = [];

// -------------------------------------------------------------- create, update

#[tokio::test(flavor = "multi_thread")]
async fn uploads_new_events_losslessly_and_tagged() {
    let long = "Grüße ".repeat(40);
    let lines = [
        r"SUMMARY;LANGUAGE=de:Vorlesung\, Teil 1\nRaum\; 5".to_string(),
        r#"X-CUSTOM;X-PARAM="a:b;c,d":some:value;x"#.to_string(),
        format!("DESCRIPTION:{}", long.trim_end()),
        "CATEGORIES:ONE,TWO".to_string(),
        "CATEGORIES:THREE".to_string(),
    ];
    let alarm = "BEGIN:VALARM\nACTION:DISPLAY\nTRIGGER:-PT15M\nDESCRIPTION:Hi\nEND:VALARM";
    let feed = event("one", &format!("{}\n{alarm}", lines.join("\n"))) + &event("two", "");
    let sim = Sim::new(&calendar(&feed)).await;

    sim.sync().await.ok();

    for write in &sim.state().writes {
        assert!(write.content_type.starts_with("text/calendar"));
    }
    assert_eq!(sim.take_writes(), ["PUT one", "PUT two"]);
    let body = sim.stored("one");
    let without_crlf = body.replace("\r\n", "");
    assert!(!without_crlf.contains(['\r', '\n']), "not only CRLF");
    for line in body.split("\r\n") {
        assert!(line.len() <= 75, "line of {} octets: {line}", line.len());
    }
    let calendar_lines = unfold(&body);
    assert_eq!(calendar_lines.first().unwrap(), "BEGIN:VCALENDAR");
    assert_eq!(calendar_lines.last().unwrap(), "END:VCALENDAR");
    assert_has_line(&calendar_lines, "VERSION:2.0");
    assert!(value(&calendar_lines, "PRODID").is_some());

    let uploaded = &events(&body)[0];
    for line in lines.iter().map(String::as_str).chain(alarm.lines()) {
        assert_has_line(uploaded, line);
    }
    assert_eq!(values(uploaded, "X-SYNCED"), ["TRUE"]);
    assert!(value(uploaded, "X-NC-ICS-SYNC-FEED").is_none());
    let hashes = values(uploaded, "X-NC-ICS-SYNC-HASH");
    assert_eq!(hashes.len(), 1);
    assert!(!hashes[0].is_empty() && hashes[0].bytes().all(|b| b.is_ascii_hexdigit()));
}

#[tokio::test(flavor = "multi_thread")]
async fn invents_no_properties_and_skips_events_without_uid() {
    let feed = "BEGIN:VEVENT\r\nUID:bare\r\nDTSTART:20350102T100000Z\r\nEND:VEVENT\r\n\
                BEGIN:VEVENT\r\nSUMMARY:no uid\r\nDTSTART:20350102T100000Z\r\nEND:VEVENT\r\n";
    let sim = Sim::new(&calendar(feed)).await;

    sim.sync().await.ok().mentions("WARN");

    assert_eq!(sim.keys(), ["bare"]);
    assert!(value(&events(&sim.stored("bare"))[0], "DTSTAMP").is_none());
}

#[tokio::test(flavor = "multi_thread")]
async fn second_sync_without_changes_writes_nothing() {
    let summary = format!("SUMMARY:{}", "long text ".repeat(20).trim_end());
    let feed = event("dated", "LAST-MODIFIED:20340101T000000Z\nSUMMARY:x")
        + &event("undated", &format!("{summary}\nLOCATION:Here"));
    let sim = Sim::new(&calendar(&feed)).await;
    sim.sync().await.ok();
    assert_eq!(sim.take_writes(), ["PUT dated", "PUT undated"]);

    sim.sync().await.ok();
    assert_eq!(sim.take_writes(), NO_WRITES);

    // Same content: new DTSTAMP, other property order, other folding, LF only.
    let undated = event("undated", &format!("LOCATION:He\n re\n{summary}"));
    let feed = event("dated", "SUMMARY:x\nLAST-MODIFIED:20340101T000000Z") + &undated;
    let feed = feed.replace("DTSTAMP:20350101T000000Z", "DTSTAMP:20350909T090909Z");
    sim.set_feed(&calendar(&feed).replace("\r\n", "\n"));
    sim.sync().await.ok();
    assert_eq!(sim.take_writes(), NO_WRITES);
}

#[tokio::test(flavor = "multi_thread")]
async fn uploads_only_changed_events() {
    let modified = "LAST-MODIFIED:20340101T000000Z";
    let same = event("same", modified);
    let feed = |text: &str, date: &str| {
        let text = event("text", &format!("{modified}\nSUMMARY:{text}"));
        let date = event("date", &format!("LAST-MODIFIED:{date}"));
        calendar(&(text + &date + &same))
    };
    let sim = Sim::new(&feed("old", "20340101T000000Z")).await;
    sim.sync().await.ok();
    sim.take_writes();

    sim.set_feed(&feed("new", "20340202T000000Z"));
    sim.sync().await.ok();

    assert_eq!(sim.take_writes(), ["PUT date", "PUT text"]);
    assert_has_line(&events(&sim.stored("text"))[0], "SUMMARY:new");
}

#[tokio::test(flavor = "multi_thread")]
async fn restores_events_edited_in_nextcloud() {
    let feed = event("dated", "LAST-MODIFIED:20340101T000000Z\nSUMMARY:original")
        + &event("undated", "SUMMARY:original");
    let sim = Sim::new(&calendar(&feed)).await;
    sim.sync().await.ok();
    sim.take_writes();

    sim.edit("dated", "20340101T000000Z", "20340303T000000Z");
    sim.edit("dated", "original", "edited");
    let edited = "SUMMARY:edited\r\nLAST-MODIFIED:20340303T000000Z";
    sim.edit("undated", "SUMMARY:original", edited);
    sim.sync().await.ok();

    assert_eq!(sim.take_writes(), ["PUT dated", "PUT undated"]);
    for key in ["dated", "undated"] {
        assert_has_line(&events(&sim.stored(key))[0], "SUMMARY:original");
    }
    sim.sync().await.ok();
    assert_eq!(sim.take_writes(), NO_WRITES);
}

#[tokio::test(flavor = "multi_thread")]
async fn replaces_our_own_properties_coming_from_the_feed() {
    let extra = "X-SYNCED:NO\nX-NC-ICS-SYNC-FEED:evil\nX-NC-ICS-SYNC-HASH:123";
    let sim = Sim::new(&calendar(&event("one", extra))).await;

    sim.sync_with(&[("FEED_ID", "mine")]).await.ok();

    let uploaded = &events(&sim.stored("one"))[0];
    assert_eq!(values(uploaded, "X-SYNCED"), ["TRUE"]);
    assert_eq!(values(uploaded, "X-NC-ICS-SYNC-FEED"), ["mine"]);
    let hashes = values(uploaded, "X-NC-ICS-SYNC-HASH");
    assert!(hashes.len() == 1 && hashes[0] != "123", "{hashes:?}");
}

// --------------------------------------------------------------------- parsing

#[tokio::test(flavor = "multi_thread")]
async fn merges_several_calendars_and_ignores_a_bom() {
    let first = calendar(&(timezone("Test/A", "+0100") + &event("one", "")));
    // Uses a timezone that another VCALENDAR defines.
    let second = calendar(&event("two", "RDATE;TZID=Test/A:20350103T100000"));
    let sim = Sim::new(&format!("\u{feff}{first}{second}")).await;

    sim.sync().await.ok();
    assert_eq!(sim.take_writes(), ["PUT one", "PUT two"]);
    assert_eq!(timezone_ids(&sim.stored("two")), ["Test/A"]);

    sim.sync().await.ok();
    assert_eq!(sim.take_writes(), NO_WRITES);
}

#[tokio::test(flavor = "multi_thread")]
async fn uploads_a_recurring_event_with_its_overrides_as_one_object() {
    let change = |day: u8, summary: &str| {
        let extra = format!("RECURRENCE-ID:2035010{day}T100000Z\nSUMMARY:{summary}");
        event("series", &extra)
    };
    let master = event("series", "RRULE:FREQ=DAILY;COUNT=5\nSUMMARY:master");
    let orphan = event("orphan", "RECURRENCE-ID:20350105T100000Z");
    let feed = change(4, "fourth") + &change(3, "outdated") + &master + &orphan;
    let sim = Sim::new(&calendar(&(feed + &change(3, "third")))).await;

    sim.sync().await.ok();

    assert_eq!(sim.take_writes(), ["PUT orphan", "PUT series"]);
    let uploaded = events(&sim.stored("series"));
    let summaries: Vec<_> = uploaded.iter().flat_map(|e| value(e, "SUMMARY")).collect();
    assert_eq!(summaries, ["master", "third", "fourth"]);
    for event in &uploaded {
        assert_eq!(values(event, "X-SYNCED"), ["TRUE"]);
        assert_eq!(values(event, "X-NC-ICS-SYNC-HASH").len(), 1);
    }

    // Order in the feed does not matter.
    let reordered = master.clone() + &change(3, "third") + &change(4, "fourth");
    sim.set_feed(&calendar(&(reordered + &orphan)));
    sim.sync().await.ok();
    assert_eq!(sim.take_writes(), NO_WRITES);

    // Dropping an override updates the object.
    sim.set_feed(&calendar(&(master + &change(3, "third") + &orphan)));
    sim.sync().await.ok();
    assert_eq!(sim.take_writes(), ["PUT series"]);
    assert_eq!(events(&sim.stored("series")).len(), 2);
}

#[tokio::test(flavor = "multi_thread")]
async fn includes_exactly_the_referenced_timezones() {
    let alarm = "BEGIN:VALARM\nACTION:DISPLAY\nTRIGGER:-PT5M\n\
                 X-WHEN;TZID=\"Test/B\":20350101T100000\nEND:VALARM";
    let zoned = event(
        "zoned",
        &format!("RDATE;TZID=Test/A:20350103T100000\n{alarm}"),
    );
    let unknown = event("unknown", "RDATE;TZID=Not/Defined:20350103T100000");
    let feed = |offset: &str| {
        let zones = timezone("Test/A", offset)
            + &timezone("Test/A", offset)
            + &timezone("Test/B", "+0200")
            + &timezone("Test/Unused", "+0300");
        calendar(&(zones + &zoned + &unknown + &event("utc", "")))
    };
    let sim = Sim::new(&feed("+0100")).await;

    sim.sync().await.ok();
    assert_eq!(timezone_ids(&sim.stored("zoned")), ["Test/A", "Test/B"]);
    assert!(timezone_ids(&sim.stored("unknown")).is_empty());
    assert!(timezone_ids(&sim.stored("utc")).is_empty());
    sim.take_writes();

    // A new timezone definition changes the event.
    sim.set_feed(&feed("+0500"));
    sim.sync().await.ok();
    assert_eq!(sim.take_writes(), ["PUT zoned"]);
}

#[tokio::test(flavor = "multi_thread")]
async fn keys_match_version_1_0_1() {
    let keys = [
        ("a/b", "a-b"),
        ("me@example.com", "me%40example.com"),
        ("with space", "with%20space"),
        ("50%", "50%25"),
        ("Grün", "Gr%C3%BCn"),
        // Escaped in the feed, but the key is made from the unescaped UID.
        (r"x\,y\;z", "x%2Cy%3Bz"),
    ];
    let feed: String = keys.iter().map(|(uid, _)| event(uid, "")).collect();
    let sim = Sim::new(&calendar(&feed)).await;

    sim.sync().await.ok();
    let mut expected: Vec<_> = keys.iter().map(|(_, key)| *key).collect();
    expected.sort();
    assert_eq!(sim.keys(), expected);
    for key in &expected {
        assert_eq!(value(&events(&sim.stored(key))[0], "UID").unwrap(), *key);
    }
    sim.take_writes();

    sim.sync().await.ok();
    assert_eq!(sim.take_writes(), NO_WRITES);

    sim.set_feed(&calendar(&event("other", "")));
    sim.sync().await.ok();
    assert_eq!(sim.keys(), ["other"]);
}

// ----------------------------------------------------------------- invitations

#[tokio::test(flavor = "multi_thread")]
async fn organizer_and_attendees_never_trigger_invitations() {
    let people = [
        "ORGANIZER;CN=\"Alice: a;b\":mailto:alice@example.test",
        "ATTENDEE;SCHEDULE-AGENT=SERVER;RSVP=TRUE:mailto:bob@example.test",
        "ATTENDEE;CN=\"SCHEDULE-AGENT=NONE\":mailto:carol@example.test",
        "ATTENDEE:mailto:dave@example.test",
    ];
    let people = people.join("\n");
    let change = format!("RECURRENCE-ID:20350103T100000Z\n{people}");
    let master = event("meeting", &format!("RRULE:FREQ=DAILY;COUNT=3\n{people}"));
    let sim = Sim::new(&calendar(&(master + &event("meeting", &change)))).await;

    sim.sync().await.ok();

    let uploaded = events(&sim.stored("meeting"));
    assert_eq!(uploaded.len(), 2);
    for event in uploaded {
        let people: Vec<_> = event
            .iter()
            .filter(|l| l.starts_with("ORGANIZER") || l.starts_with("ATTENDEE"))
            .collect();
        assert_eq!(people.len(), 4);
        for (line, name) in people.iter().zip(["alice", "bob", "carol", "dave"]) {
            let params = line.strip_suffix(&format!(":mailto:{name}@example.test"));
            let params = params.unwrap_or_else(|| panic!("address changed: {line}"));
            assert!(params.contains(";SCHEDULE-AGENT=CLIENT"), "{line}");
            assert_eq!(params.matches(";SCHEDULE-AGENT=").count(), 1, "{line}");
        }
        assert!(people[0].contains("CN=\"Alice: a;b\""));
        assert!(people[1].contains("RSVP=TRUE"));
        assert!(people[2].contains("CN=\"SCHEDULE-AGENT=NONE\""));
    }
    sim.take_writes();
    sim.sync().await.ok();
    assert_eq!(sim.take_writes(), NO_WRITES);
}

/// Events of 1.0.1 have no SCHEDULE-AGENT. Nextcloud mails a cancellation to all attendees when
/// they are replaced or deleted, unless the request has this header.
#[tokio::test(flavor = "multi_thread")]
async fn every_write_disables_scheduling() {
    let sim = Sim::new(&calendar(&event("kept", ""))).await;
    sim.store("kept", &event("kept", "X-SYNCED:TRUE"));
    sim.store("stale", &event("stale", "X-SYNCED:TRUE"));

    sim.sync().await.ok();
    sim.run(&["delete-synced-events"], &[]).await.ok();

    let state = sim.state();
    assert_eq!(state.writes.len(), 3);
    for write in &state.writes {
        assert_eq!(write.scheduling, "false", "{} {}", write.method, write.key);
    }
}

// ------------------------------------------------------------------- ownership

#[tokio::test(flavor = "multi_thread")]
async fn deletes_stale_events_after_uploads_and_keeps_user_events() {
    let sim = Sim::new(&calendar(&(event("a", "") + &event("b", "")))).await;
    sim.store("private", &event("private", "SUMMARY:mine"));
    let private = sim.stored("private");
    sim.sync().await.ok();
    sim.take_writes();

    sim.set_feed(&calendar(&(event("b", "") + &event("c", ""))));
    sim.sync().await.ok();

    let state = sim.state();
    let order: Vec<_> = state.writes.iter().map(|w| w.method.clone()).collect();
    drop(state);
    assert_eq!(order, ["PUT", "DELETE"]);
    assert_eq!(sim.keys(), ["b", "c", "private"]);
    assert_eq!(sim.stored("private"), private);
}

#[tokio::test(flavor = "multi_thread")]
async fn never_overwrites_a_user_event_with_the_same_uid() {
    let feed = event("shared", "SUMMARY:feed") + &event("x", "");
    let sim = Sim::new(&calendar(&feed)).await;
    sim.store("shared", &event("shared", "SUMMARY:mine"));

    let output = sim.sync().await.ok();
    output
        .mentions("Leaving shared alone")
        .mentions("1 foreign");
    assert_eq!(sim.take_writes(), ["PUT x"]);

    sim.set_feed(&calendar(&event("x", "")));
    sim.sync().await.ok();
    sim.run(&["delete-synced-events"], &[]).await.ok();
    assert_eq!(sim.take_writes(), ["DELETE x"]);
    assert_has_line(&events(&sim.stored("shared"))[0], "SUMMARY:mine");
}

/// The export does not show file names, so only the server can prevent this.
#[tokio::test(flavor = "multi_thread")]
async fn never_overwrites_a_user_event_stored_under_our_name() {
    let sim = Sim::new(&calendar(&(event("taken", "") + &event("x", "")))).await;
    sim.store("taken", &event("own-uid", "SUMMARY:mine"));
    let own = sim.stored("taken");

    sim.sync().await;

    assert_eq!(sim.stored("taken"), own);
    assert_eq!(sim.keys(), ["taken", "x"]);
}

#[tokio::test(flavor = "multi_thread")]
async fn copies_made_in_nextcloud_belong_to_the_user() {
    let sim = Sim::new(&calendar(&event("one", ""))).await;
    sim.sync().await.ok();
    let tag = value(&events(&sim.stored("one"))[0], "X-NC-ICS-SYNC-KEY");
    assert_eq!(tag.as_deref(), Some("one"));
    // A copy keeps all properties except the UID.
    let copy = sim.stored("one").replace("UID:one", "UID:COPY-1");
    sim.state().store.insert("COPY-1".to_string(), copy.clone());
    sim.take_writes();

    sim.sync().await.ok();
    assert_eq!(sim.take_writes(), NO_WRITES);
    sim.set_feed(&calendar(&event("two", "")));
    sim.sync().await.ok();
    sim.run(&["delete-synced-events"], &[]).await.ok();

    assert_eq!(sim.keys(), ["COPY-1"]);
    assert_eq!(sim.stored("COPY-1"), copy);
}

#[tokio::test(flavor = "multi_thread")]
async fn two_feeds_share_a_calendar() {
    let feed_a = calendar(&(event("a1", "") + &event("a2", "") + &event("both", "SUMMARY:a")));
    let feed_b = calendar(&(event("b1", "") + &event("both", "SUMMARY:b")));
    let sim = Sim::new(&feed_a).await;
    let (a, b) = ([("FEED_ID", "feed-a")], [("FEED_ID", "feed-b")]);

    sim.sync_with(&a).await.ok();
    assert_eq!(sim.take_writes(), ["PUT a1", "PUT a2", "PUT both"]);
    let uploaded = &events(&sim.stored("a1"))[0];
    assert_eq!(values(uploaded, "X-NC-ICS-SYNC-FEED"), ["feed-a"]);

    // B neither deletes the events of A nor takes over the shared one.
    sim.set_feed(&feed_b);
    sim.sync_with(&b).await.ok();
    assert_eq!(sim.take_writes(), ["PUT b1"]);

    sim.set_feed(&feed_a);
    sim.sync_with(&a).await.ok();
    assert_eq!(sim.take_writes(), NO_WRITES);

    // Neither does a run without FEED_ID.
    sim.set_feed(&calendar(&(event("a1", "SUMMARY:none") + &event("n1", ""))));
    sim.sync().await.ok();
    assert_eq!(sim.take_writes(), ["PUT n1"]);

    sim.set_feed(&calendar(&event("a1", "")));
    sim.sync_with(&a).await.ok();
    assert_eq!(sim.take_writes(), ["DELETE a2", "DELETE both"]);

    sim.run(&["delete-synced-events"], &a).await.ok();
    assert_eq!(sim.keys(), ["b1", "n1"]);
}

#[tokio::test(flavor = "multi_thread")]
async fn upgrades_events_of_1_0_1_without_feed_id() {
    let modified = "LAST-MODIFIED:20340101T000000Z";
    let old = format!("{modified}\nX-SYNCED:TRUE");
    let sim = Sim::new(&calendar(&event("me@x", modified))).await;
    sim.store("me%40x", &event("me%40x", &old));
    sim.store("stale", &event("stale", &old));

    sim.sync().await.ok();
    assert_eq!(sim.take_writes(), ["DELETE stale", "PUT me%40x"]);

    sim.sync().await.ok();
    assert_eq!(sim.take_writes(), NO_WRITES);
}

#[tokio::test(flavor = "multi_thread")]
async fn setting_a_feed_id_adopts_events_still_in_the_feed() {
    let sim = Sim::new(&calendar(&event("kept", ""))).await;
    sim.store("kept", &event("kept", "X-SYNCED:TRUE"));
    sim.store("stale", &event("stale", "X-SYNCED:TRUE"));
    let env = [("FEED_ID", "uni")];

    sim.sync_with(&env).await.ok();
    assert_eq!(sim.take_writes(), ["PUT kept"]);
    sim.sync_with(&env).await.ok();
    assert_eq!(sim.take_writes(), NO_WRITES);

    // The documented way to get rid of the rest.
    sim.run(&["delete-synced-events"], &[]).await.ok();
    assert_eq!(sim.keys(), ["kept"]);
}

// --------------------------------------------------------------- empty, broken

#[tokio::test(flavor = "multi_thread")]
async fn an_empty_feed_deletes_only_when_allowed() {
    let sim = Sim::new(&calendar(&event("one", ""))).await;
    sim.store("private", &event("private", ""));
    sim.sync().await.ok();
    sim.take_writes();

    let no_uid = "BEGIN:VEVENT\r\nSUMMARY:x\r\nEND:VEVENT\r\n";
    for empty in ["", no_uid] {
        sim.set_feed(&calendar(empty));
        sim.sync().await.failed().mentions("ALLOW_EMPTY_FEED");
        let deny = [("ALLOW_EMPTY_FEED", "false")];
        sim.sync_with(&deny).await.failed();
        assert_eq!(sim.take_writes(), NO_WRITES);
    }

    let allow = [("ALLOW_EMPTY_FEED", "true")];
    sim.sync_with(&allow).await.ok();
    assert_eq!(sim.take_writes(), ["DELETE one"]);

    // Nothing left to protect.
    sim.sync().await.ok();
    assert_eq!(sim.keys(), ["private"]);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_broken_feed_changes_nothing() {
    let sim = Sim::new(&calendar(&(event("one", "") + &event("two", "")))).await;
    sim.sync().await.ok();
    sim.take_writes();

    let good = calendar(&event("new", ""));
    let broken = [
        good.replace("END:VCALENDAR\r\n", ""),
        good.replace("END:VEVENT\r\nEND:VCALENDAR\r\n", ""),
        good.replace("END:VEVENT\r\n", ""),
        good.replace("BEGIN:VEVENT\r\n", ""),
        // Cut off in the second calendar.
        good.clone() + "BEGIN:VCALENDAR\r\nVERSION:2.0\r\n",
        good[..good.len() - 4].to_string(),
        "<html><body>Please log in</body></html>".to_string(),
        String::new(),
    ];
    for feed in broken {
        sim.set_feed(&feed);
        let output = sim.sync_with(&[("ALLOW_EMPTY_FEED", "true")]).await;
        assert!(!output.success, "accepted {feed:?}:\n{}", output.text);
        assert_eq!(sim.take_writes(), NO_WRITES, "{feed:?}");
    }

    sim.set_feed(&good);
    for status in [404, 500] {
        sim.state().feed_status = status;
        sim.sync().await.failed();
        assert_eq!(sim.take_writes(), NO_WRITES);
    }

    // The same goes for what Nextcloud returns.
    sim.state().feed_status = 200;
    sim.state().export_override = Some("BEGIN:VCALENDAR\r\nVERSION:2.0\r\n".to_string());
    sim.sync().await.failed();
    assert_eq!(sim.take_writes(), NO_WRITES);
}

// ---------------------------------------------------- ETags changed by a proxy

/// The fake server alters the ETag header like a compressing proxy, and accepts only the real one.
#[track_caller]
fn assert_all_writes_are_conditional(sim: &Sim) {
    for write in &sim.state().writes {
        let if_match = &write.if_match;
        assert!(!if_match.is_empty(), "{} {}", write.method, write.key);
        assert!(!if_match.contains("gzip"), "{if_match}");
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn updates_events_behind_a_compressing_proxy() {
    let feed = |text: &str| calendar(&event("one", &format!("SUMMARY:{text}")));
    let sim = Sim::new(&feed("old")).await;
    sim.sync().await.ok();
    sim.take_writes();

    sim.set_feed(&feed("new"));
    let output = sim.sync().await.ok();
    output.mentions("1 uploaded, 0 deleted, 0 unchanged, 0 skipped");
    assert_has_line(&events(&sim.stored("one"))[0], "SUMMARY:new");
    assert_all_writes_are_conditional(&sim);

    // An event whose hash was removed in Nextcloud is uploaded again.
    let hash = value(&events(&sim.stored("one"))[0], "X-NC-ICS-SYNC-HASH").unwrap();
    sim.edit("one", &hash[hash.len() - 8..], "");
    sim.sync().await.ok().mentions("1 uploaded");
    sim.sync()
        .await
        .ok()
        .mentions("0 uploaded, 0 deleted, 1 unchanged, 0 skipped");
}

#[tokio::test(flavor = "multi_thread")]
async fn takes_over_events_of_1_0_1_behind_a_compressing_proxy() {
    let sim = Sim::new(&calendar(&(event("a", "") + &event("b", "")))).await;
    for uid in ["a", "b"] {
        sim.store(uid, &event(uid, "X-SYNCED:TRUE"));
    }
    let env = [("FEED_ID", "uni")];

    let output = sim.sync_with(&env).await.ok();
    output.mentions("2 uploaded, 0 deleted, 0 unchanged, 0 skipped");
    assert_all_writes_are_conditional(&sim);
    for uid in ["a", "b"] {
        assert_has_line(&events(&sim.stored(uid))[0], "X-NC-ICS-SYNC-FEED:uni");
    }
    let output = sim.sync_with(&env).await.ok();
    output.mentions("0 uploaded, 0 deleted, 2 unchanged, 0 skipped");
}

#[tokio::test(flavor = "multi_thread")]
async fn deletes_events_behind_a_compressing_proxy() {
    let sim = Sim::new(&calendar(&(event("a", "") + &event("b", "")))).await;
    sim.store("private", &event("private", ""));
    sim.sync().await.ok();
    sim.take_writes();

    sim.set_feed(&calendar(&event("b", "")));
    let output = sim.sync().await.ok();
    output.mentions("0 uploaded, 1 deleted, 1 unchanged, 0 skipped");
    let output = sim.run(&["delete-synced-events"], &[]).await.ok();
    output.mentions("1 deleted, 0 unchanged, 0 skipped");

    assert_all_writes_are_conditional(&sim);
    assert_eq!(sim.keys(), ["private"]);
}

/// Changed between the check and the write: neither an update, a takeover nor a delete may touch it.
#[tokio::test(flavor = "multi_thread")]
async fn never_overwrites_an_event_that_changes_during_the_sync() {
    let sim = Sim::new(&calendar(&event("kept", "SUMMARY:feed"))).await;
    for (command, feed_id) in [
        (None, ""),
        (None, "uni"),
        (Some("delete-synced-events"), ""),
    ] {
        sim.store("kept", &event("kept", "X-SYNCED:TRUE"));
        let changed = calendar(&event("kept", "X-SYNCED:TRUE\nSUMMARY:just changed"));
        let hook = ("kept".to_string(), changed.clone());
        sim.state().change_after_check = HashMap::from([hook]);

        let args: Vec<&str> = command.into_iter().collect();
        let output = sim.run(&args, &[("FEED_ID", feed_id)]).await.ok();

        let output = output.mentions("0 uploaded, 0 deleted, 0 unchanged, 1 skipped");
        output.mentions("the next sync tries again");
        assert_eq!(sim.take_writes().len(), 1, "the write was not attempted");
        assert_eq!(sim.stored("kept"), changed);
    }

    // It is true that the next sync tries again.
    sim.sync().await.ok().mentions("1 uploaded");
    assert_has_line(&events(&sim.stored("kept"))[0], "SUMMARY:feed");
}

/// Would otherwise be skipped on every sync without anyone noticing.
#[tokio::test(flavor = "multi_thread")]
async fn refused_changes_of_an_unchanged_event_are_failures() {
    let sim = Sim::new(&calendar(&(event("kept", "") + &event("new", "")))).await;
    sim.store("kept", &event("kept", "X-SYNCED:TRUE"));
    sim.store("stale", &event("stale", "X-SYNCED:TRUE"));
    sim.state().breaks_if_match = true;

    // Without RUST_LOG, as most users run it.
    let output = sim.sync_with(&[("RUST_LOG", "")]).await.failed();

    let output = output.mentions("1 uploaded, 0 deleted, 0 unchanged, 0 skipped, 0 foreign");
    let output = output.mentions("Upload of kept failed: Nextcloud refused");
    output.mentions("Deletion of stale failed: Nextcloud refused");
    assert_eq!(sim.keys(), ["kept", "new", "stale"]);
}

// ------------------------------------------------------------------- execution

#[tokio::test(flavor = "multi_thread")]
async fn delete_of_a_missing_resource_is_skipped() {
    let sim = Sim::new(&calendar(&event("one", ""))).await;
    // Stored under another name, so stale.ics does not exist.
    sim.store("elsewhere", &event("stale", "X-SYNCED:TRUE"));

    let output = sim.sync().await.ok().mentions("WARN").mentions("stale");
    output.mentions("1 uploaded, 0 deleted, 0 unchanged, 1 skipped");

    assert_eq!(sim.take_writes(), ["PUT one"]);
}

/// Two events of the user are at risk: one stored under the name of our event, and one whose name is
/// what the server decodes a crafted UID to.
#[tokio::test(flavor = "multi_thread")]
async fn never_changes_a_user_event_stored_under_the_name_of_a_synced_one() {
    let sim = Sim::new(&calendar(&event("changed", "SUMMARY:new"))).await;
    for uid in ["stale", "changed", "%64entist"] {
        sim.store(&format!("random-{uid}"), &event(uid, "X-SYNCED:TRUE"));
    }
    for name in ["stale", "changed", "dentist", "%64entist"] {
        sim.store(name, &event(&format!("own-{name}"), "SUMMARY:mine"));
    }

    sim.sync().await.ok();
    sim.run(&["delete-synced-events"], &[]).await.ok();

    assert_eq!(sim.take_writes(), NO_WRITES);
}

#[tokio::test(flavor = "multi_thread")]
async fn upload_with_a_uid_conflict_is_skipped() {
    let sim = Sim::new(&calendar(&(event("moved", "") + &event("one", "")))).await;
    sim.store("elsewhere", &event("moved", "X-SYNCED:TRUE"));
    sim.store("stale", &event("stale", "X-SYNCED:TRUE"));

    sim.sync().await.ok().mentions("WARN").mentions("moved");

    assert_eq!(sim.take_writes(), ["DELETE stale", "PUT one"]);
    assert_eq!(sim.keys(), ["elsewhere", "one"]);
}

#[tokio::test(flavor = "multi_thread")]
async fn failures_are_reported_and_do_not_stop_the_rest() {
    let uids = ["broken", "denied", "ok1", "ok2", "ok3"];
    let feed: String = uids.iter().map(|uid| event(uid, "")).collect();
    let sim = Sim::new(&calendar(&feed)).await;
    for stale in ["stale1", "stale2", "undeletable"] {
        sim.store(stale, &event(stale, "X-SYNCED:TRUE"));
    }
    sim.state().fail_always = HashMap::from([
        ("broken".to_string(), 500),
        ("denied".to_string(), 403),
        ("undeletable".to_string(), 403),
    ]);

    let output = sim.sync_with(&[("RUST_LOG", "")]).await.failed();
    let output = output.mentions("broken").mentions("denied");
    output.mentions("undeletable");

    assert_eq!(sim.keys(), ["ok1", "ok2", "ok3", "undeletable"]);
    let writes = sim.take_writes();
    let count = |write: &str| writes.iter().filter(|w| *w == write).count();
    assert_eq!(count("PUT broken"), 3, "three attempts on 5xx");
    assert_eq!(count("PUT denied"), 1, "no retry on 403");
    assert_eq!(count("DELETE undeletable"), 1);
}

#[tokio::test(flavor = "multi_thread")]
async fn temporary_errors_are_retried() {
    let uids = ["s423", "s429", "s503"];
    let feed: String = uids.iter().map(|uid| event(uid, "")).collect();
    let sim = Sim::new(&calendar(&feed)).await;
    sim.store("stale", &event("stale", "X-SYNCED:TRUE"));
    sim.state().fail_next = HashMap::from([
        ("s423".to_string(), VecDeque::from([(423, None)])),
        ("s429".to_string(), VecDeque::from([(429, Some(2))])),
        (
            "s503".to_string(),
            VecDeque::from([(503, None), (502, None)]),
        ),
        ("stale".to_string(), VecDeque::from([(503, None)])),
    ]);

    sim.sync().await.ok();

    assert_eq!(sim.keys(), uids);
    let state = sim.state();
    let times = |key: &str| -> Vec<Instant> {
        let writes = state.writes.iter().filter(|w| w.key == key);
        writes.map(|w| w.at).collect()
    };
    assert_eq!(times("s503").len(), 3);
    assert_eq!(times("stale").len(), 2);
    let limited = times("s429");
    assert_eq!(limited.len(), 2);
    let waited = limited[1] - limited[0];
    assert!(waited >= Duration::from_millis(1900), "waited {waited:?}");
}

#[tokio::test(flavor = "multi_thread")]
async fn concurrency_is_limited() {
    let delay = Duration::from_millis(300);
    let feed: String = (0..10).map(|i| event(&format!("e{i}"), "")).collect();
    for (value, limit) in [("", 4), ("2", 2), ("1", 1)] {
        let sim = Sim::new(&calendar(&feed)).await;
        for i in 0..6 {
            let uid = format!("stale{i}");
            sim.store(&uid, &event(&uid, "X-SYNCED:TRUE"));
        }
        sim.state().write_delay = delay;

        let env = [("MAX_CONCURRENT_REQUESTS", value)];
        sim.sync_with(&env).await.ok();

        // Every answer takes `delay`, so requests arriving within one delay overlap.
        let starts: Vec<_> = sim.state().writes.iter().map(|w| w.at).collect();
        assert_eq!(starts.len(), 16);
        let overlapping = |from: &Instant| {
            let in_window = |at: &&Instant| *at >= from && **at < *from + delay;
            starts.iter().filter(in_window).count()
        };
        let most = starts.iter().map(overlapping).max().unwrap();
        assert!(most <= limit, "{most} requests at once, limit {limit}");
        assert!(limit == 1 || most > 1, "requests are not parallel");
    }
}

// --------------------------------------------------------------- configuration

#[tokio::test(flavor = "multi_thread")]
async fn the_feed_url_never_reaches_the_output() {
    // `run` checks every output for the secrets, with RUST_LOG=debug unless changed.
    let sim = Sim::new(&calendar(&event("one", ""))).await;
    sim.sync().await.ok();
    let output = sim.sync_with(&[("RUST_LOG", "trace")]).await.ok();
    for library in ["reqwest", "hyper"] {
        assert!(!output.text.contains(library), "{}", output.text);
    }

    let moved = "/moved/TOPSECRET-moved.ics?token=TOPSECRET";
    sim.state().feed_redirect = Some(moved.to_string());
    sim.sync().await.ok();
    sim.state().feed_redirect = Some("http://127.0.0.1:1/TOPSECRET".to_string());
    sim.sync().await.failed();
    sim.state().feed_redirect = None;

    for body in ["", "BEGIN:VCALENDAR\r\n"] {
        sim.set_feed(body);
        sim.sync().await.failed();
    }
    sim.state().feed_status = 404;
    sim.sync().await.failed().mentions("404");

    for url in [
        "http://127.0.0.1:1/TOPSECRET.ics?token=TOPSECRET",
        "http://TOPSECRET:TOPSECRET@127.0.0.1:1/x.ics",
        "not a url TOPSECRET",
        "http://[TOPSECRET/x.ics",
    ] {
        for level in ["trace", ""] {
            let env = [("ICS_URL", url), ("RUST_LOG", level)];
            sim.sync_with(&env).await.failed();
        }
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn feed_credentials_are_used() {
    let sim = Sim::new(&calendar(&event("one", ""))).await;
    sim.state().feed_auth = true;
    sim.sync().await.failed().mentions("401");

    let user = ("ICS_USERNAME", "feeduser");
    let env = [user, ("ICS_PASSWORD", "feed-secret")];
    sim.sync_with(&env).await.ok();
    assert_eq!(sim.keys(), ["one"]);

    // Credentials in the URL work too, but the variables win.
    let host = sim.feed_url().replace("http://", "");
    let in_url = format!("http://feeduser:feed-secret@{host}");
    for username in ["", "feeduser"] {
        let env = [("ICS_URL", in_url.as_str()), ("ICS_USERNAME", username)];
        let env = [env[0], env[1], ("ICS_PASSWORD", "feed-secret")];
        sim.sync_with(&env).await.ok();
    }
    let wrong = format!("http://wrong:wrong@{host}");
    let env = [
        ("ICS_URL", wrong.as_str()),
        user,
        ("ICS_PASSWORD", "feed-secret"),
    ];
    sim.sync_with(&env).await.ok();
}

#[tokio::test(flavor = "multi_thread")]
async fn variables_can_come_from_files() {
    let sim = Sim::new(&calendar(&event("one", ""))).await;
    let file = |name: &str, content: &str| {
        let path = sim.dir.path().join(name);
        std::fs::write(&path, content).unwrap();
        path.to_str().unwrap().to_string()
    };
    let url = file("url", &format!("{}\n", sim.feed_url()));
    let password = file("password", "nc-secret\n");
    let feed_id = file("feed-id", "from-file");

    let files = [
        ("ICS_URL", ""),
        ("ICS_URL_FILE", url.as_str()),
        ("NEXTCLOUD_PASSWORD", ""),
        ("NEXTCLOUD_PASSWORD_FILE", password.as_str()),
        ("FEED_ID_FILE", feed_id.as_str()),
    ];
    sim.sync_with(&files).await.ok();
    let uploaded = &events(&sim.stored("one"))[0];
    assert_has_line(uploaded, "X-NC-ICS-SYNC-FEED:from-file");
    let output = sim.run(&["fetch-calendars"], &files).await;
    output.ok().mentions("work");
    sim.take_writes();

    let both = [("ICS_URL_FILE", url.as_str())];
    sim.sync_with(&both).await.failed().mentions("ICS_URL");
    let both = [("FEED_ID", "x"), ("FEED_ID_FILE", feed_id.as_str())];
    sim.sync_with(&both).await.failed().mentions("FEED_ID");
    let missing = [("ICS_URL", ""), ("ICS_URL_FILE", "does-not-exist")];
    sim.sync_with(&missing).await.failed().mentions("ICS_URL");
    // A broken optional variable must not be ignored silently either.
    let missing = [("FEED_ID_FILE", "does-not-exist")];
    sim.sync_with(&missing).await.failed().mentions("FEED_ID");
    assert_eq!(sim.take_writes(), NO_WRITES);
}

#[tokio::test(flavor = "multi_thread")]
async fn missing_configuration_is_an_error() {
    let sim = Sim::new(&calendar(&event("one", ""))).await;
    let required = [
        "ICS_URL",
        "NEXTCLOUD_URL",
        "NEXTCLOUD_USERNAME",
        "NEXTCLOUD_PASSWORD",
        "CALENDAR_ID",
    ];
    for name in required {
        sim.sync_with(&[(name, "")]).await.failed().mentions(name);
    }
    assert_eq!(sim.take_writes(), NO_WRITES);
}

#[tokio::test(flavor = "multi_thread")]
async fn invalid_configuration_is_an_error() {
    let sim = Sim::new(&calendar(&event("one", ""))).await;
    let invalid = [
        ("ICS_URL", "file:///TOPSECRET.ics"),
        ("ICS_URL", "webcal://127.0.0.1/TOPSECRET.ics"),
        ("CALENDAR_ID", "a/b"),
        ("CALENDAR_ID", "work?x"),
        ("CALENDAR_ID", "#"),
        ("NEXTCLOUD_USERNAME", "alice/work"),
        ("NEXTCLOUD_USERNAME", "a\\b"),
        ("MAX_CONCURRENT_REQUESTS", "0"),
        ("MAX_CONCURRENT_REQUESTS", "many"),
        ("ALLOW_EMPTY_FEED", "maybe"),
    ];
    for (name, value) in invalid {
        sim.sync_with(&[(name, value)])
            .await
            .failed()
            .mentions(name);
    }
    assert_eq!(sim.take_writes(), NO_WRITES);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_dotenv_file_is_read_and_must_be_valid() {
    let sim = Sim::new(&calendar(&event("one", ""))).await;
    let dotenv = sim.dir.path().join(".env");
    std::fs::write(&dotenv, "FEED_ID=dotenv\n").unwrap();
    sim.sync().await.ok();
    let uploaded = &events(&sim.stored("one"))[0];
    assert_has_line(uploaded, "X-NC-ICS-SYNC-FEED:dotenv");
    sim.take_writes();

    std::fs::write(&dotenv, "NAME=TOPSECRET with spaces\nFEED_ID=dotenv\n").unwrap();
    sim.sync().await.failed().mentions(".env");
    assert_eq!(sim.take_writes(), NO_WRITES);
}

#[tokio::test(flavor = "multi_thread")]
async fn nextcloud_redirects_are_not_followed() {
    let sim = Sim::new(&calendar(&event("one", ""))).await;
    let url = format!("{}/redirect", sim.server.uri());
    let env = [("NEXTCLOUD_URL", url.as_str())];
    sim.sync_with(&env).await.failed().mentions("302");
    assert_eq!(sim.take_writes(), NO_WRITES);
}

// -------------------------------------------------------------- other commands

#[tokio::test(flavor = "multi_thread")]
async fn deletes_all_synced_events_on_request() {
    for command in ["delete-synced-events", "delete"] {
        let sim = Sim::new(&calendar(&(event("a@b", "") + &event("c", "")))).await;
        sim.sync().await.ok();
        sim.store("old", &event("old", "X-SYNCED:TRUE"));
        sim.store("private", &event("private", ""));
        let other = event("other", "X-SYNCED:TRUE\nX-NC-ICS-SYNC-FEED:x");
        sim.store("other", &other);

        sim.run(&[command], &[]).await.ok();
        assert_eq!(sim.keys(), ["other", "private"]);
        sim.run(&[command], &[]).await.ok();
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn lists_only_calendars_that_can_be_synced_to() {
    let sim = Sim::new("").await;
    let only_nextcloud = [("ICS_URL", ""), ("CALENDAR_ID", ""), ("RUST_LOG", "")];
    for command in ["fetch-calendars", "fetch"] {
        let output = sim.run(&[command], &only_nextcloud).await.ok();
        output.mentions("Available Calendars: [personal, work]");
    }
}
