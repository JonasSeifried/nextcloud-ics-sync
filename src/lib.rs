use std::collections::BTreeMap;
use std::fmt;

use anyhow::{Context, Result, bail};
use log::{info, warn};

pub mod config;
pub mod event_group;
pub mod feed;
pub mod http;
pub mod ical;
pub mod nextcloud;
pub mod plan;

use config::{Account, Config};
use event_group::{ServerGroup, SourceGroup};
use http::{Http, display_url};
use nextcloud::api::{Nextcloud, Tally, Upload};
use plan::Plan;

#[derive(Debug, Default)]
struct Summary {
    uploaded: usize,
    deleted: usize,
    unchanged: usize,
    skipped: usize,
    foreign: usize,
    failures: Vec<String>,
}

impl fmt::Display for Summary {
    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
        write!(
            f,
            "{} uploaded, {} deleted, {} unchanged, {} skipped, {} foreign, {} failed",
            self.uploaded,
            self.deleted,
            self.unchanged,
            self.skipped,
            self.foreign,
            self.failures.len()
        )
    }
}

pub async fn sync_calendar(config: &Config) -> Result<()> {
    let nextcloud = Nextcloud::new(
        Http::without_redirects()?,
        &config.nextcloud,
        config.feed_id.as_deref(),
    );
    let feed_id = config.feed_id.as_deref();

    info!("Downloading feed from {}...", display_url(&config.ics_url));
    let feed_data = feed::download(
        &Http::following_redirects()?,
        &config.ics_url,
        config.ics_username.as_deref(),
        config.ics_password.as_deref(),
    )
    .await?;
    let feed = ical::parse_bytes(&feed_data).context("Failed to parse the feed")?;
    let source = event_group::source_groups(&feed, feed_id);

    let server = download_server_groups(&nextcloud, config).await?;
    let plan = plan::plan_sync(&source, &server, feed_id, config.allow_empty_feed)?;
    execute(&nextcloud, config, &source, &server, &plan).await
}

pub async fn delete_synced_events(config: &Config) -> Result<()> {
    let nextcloud = Nextcloud::new(
        Http::without_redirects()?,
        &config.nextcloud,
        config.feed_id.as_deref(),
    );
    let server = download_server_groups(&nextcloud, config).await?;
    let plan = Plan {
        deletes: plan::owned_keys(&server, config.feed_id.as_deref()),
        ..Plan::default()
    };
    execute(&nextcloud, config, &BTreeMap::new(), &server, &plan).await
}

pub async fn fetch_calendar_ids(account: &Account) -> Result<Vec<String>> {
    Nextcloud::new(Http::without_redirects()?, account, None)
        .calendar_ids()
        .await
}

async fn download_server_groups(
    nextcloud: &Nextcloud<'_>,
    config: &Config,
) -> Result<BTreeMap<String, ServerGroup>> {
    info!("Downloading calendar {}...", config.calendar_url);
    let data = nextcloud.export(&config.calendar_url).await?;
    let calendars = ical::parse_bytes(&data).context("Failed to parse the Nextcloud calendar")?;
    Ok(event_group::server_groups(&calendars))
}

/// Runs the whole plan, then fails if any part of it failed.
async fn execute(
    nextcloud: &Nextcloud<'_>,
    config: &Config,
    source: &BTreeMap<String, SourceGroup>,
    server: &BTreeMap<String, ServerGroup>,
    plan: &Plan,
) -> Result<()> {
    for key in &plan.foreign {
        warn!("Leaving {key} alone: the event in Nextcloud belongs to the user or another feed");
    }

    // Lazy, so that only the bodies being uploaded are in memory.
    let events = plan.uploads.iter().map(|key| Upload {
        key,
        body: source[key].body(),
        is_new: !server.contains_key(key),
    });
    let limit = config.max_concurrent_requests;

    info!("Uploading {} events...", plan.uploads.len());
    let uploads = nextcloud
        .upload_all(&config.calendar_url, events, limit)
        .await;
    let deletes = if uploads.unavailable {
        Tally {
            not_attempted: plan.deletes.len(),
            ..Tally::default()
        }
    } else {
        info!("Deleting {} events...", plan.deletes.len());
        nextcloud
            .delete_all(&config.calendar_url, &plan.deletes, limit)
            .await
    };

    let summary = Summary {
        uploaded: uploads.done,
        deleted: deletes.done,
        unchanged: plan.unchanged,
        skipped: uploads.skipped + deletes.skipped,
        foreign: plan.foreign.len(),
        failures: [uploads.failures, deletes.failures].concat(),
    };
    info!("Finished: {summary}");
    if !summary.failures.is_empty() {
        let mut message = format!("{summary}\n{}", summary.failures.join("\n"));
        if uploads.not_attempted + deletes.not_attempted > 0 {
            message += &format!(
                "\nNextcloud is not available: {} uploads and {} deletions were not attempted",
                uploads.not_attempted, deletes.not_attempted
            );
        }
        bail!(message);
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::ffi::OsString;
    use wiremock::matchers::{body_string_contains, method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    fn config(server: &MockServer) -> Config {
        let url = server.uri();
        Config::load(&|name| {
            let value = match name {
                "NEXTCLOUD_URL" | "ICS_URL" => url.as_str(),
                "NEXTCLOUD_USERNAME" | "NEXTCLOUD_PASSWORD" => "alice",
                "CALENDAR_ID" => "work",
                _ => return None,
            };
            Some(OsString::from(value))
        })
        .unwrap()
    }

    #[tokio::test]
    async fn syncs_a_feed_folded_inside_a_character() {
        let server = MockServer::start().await;
        let feed = b"BEGIN:VCALENDAR\nBEGIN:VEVENT\nUID:a@b\nSUMMARY:M\xc3\n \xbcll\nEND:VEVENT\nEND:VCALENDAR";
        Mock::given(path("/"))
            .respond_with(ResponseTemplate::new(200).set_body_bytes(feed))
            .mount(&server)
            .await;
        let calendar = "/remote.php/dav/calendars/alice/work/";
        Mock::given(path(calendar))
            .respond_with(
                ResponseTemplate::new(200).set_body_string("BEGIN:VCALENDAR\nEND:VCALENDAR"),
            )
            .mount(&server)
            .await;
        Mock::given(method("PUT"))
            .and(path(format!("{calendar}a%40b.ics")))
            .and(body_string_contains("SUMMARY:Müll\r\n"))
            .respond_with(ResponseTemplate::new(201))
            .expect(1)
            .mount(&server)
            .await;
        sync_calendar(&config(&server)).await.unwrap();
    }

    #[tokio::test]
    async fn deletes_run_after_failed_uploads_and_all_failures_are_reported() {
        let server = MockServer::start().await;
        for (verb, name, status) in [
            ("PUT", "a", 400),
            ("PUT", "b", 201),
            ("DELETE", "c", 403),
            ("DELETE", "d", 204),
        ] {
            let resource = format!("/remote.php/dav/calendars/alice/work/{name}.ics");
            if verb == "DELETE" {
                let event = format!(
                    "BEGIN:VCALENDAR\nBEGIN:VEVENT\nUID:{name}\nX-SYNCED:TRUE\nEND:VEVENT\nEND:VCALENDAR"
                );
                Mock::given(method("PROPFIND"))
                    .and(path(resource.clone()))
                    .respond_with(nextcloud::api::object_response("\"tag\"", &event))
                    .mount(&server)
                    .await;
            }
            Mock::given(method(verb))
                .and(path(resource))
                .respond_with(ResponseTemplate::new(status))
                .expect(1)
                .mount(&server)
                .await;
        }
        let config = config(&server);
        let nextcloud = Nextcloud::new(http::test_http(), &config.nextcloud, None);
        let feed = "BEGIN:VCALENDAR\nBEGIN:VEVENT\nUID:a\nEND:VEVENT\n\
                    BEGIN:VEVENT\nUID:b\nEND:VEVENT\nEND:VCALENDAR";
        let source = event_group::source_groups(&ical::parse(feed).unwrap(), None);
        let plan = Plan {
            uploads: vec!["a".to_string(), "b".to_string()],
            deletes: vec!["c".to_string(), "d".to_string()],
            unchanged: 7,
            foreign: vec!["e".to_string()],
        };

        let error = execute(&nextcloud, &config, &source, &BTreeMap::new(), &plan).await;
        let error = error.unwrap_err().to_string();
        let summary = "1 uploaded, 1 deleted, 7 unchanged, 0 skipped, 1 foreign, 2 failed";
        assert!(error.starts_with(summary), "{error}");
        assert!(error.contains("Upload of a failed"), "{error}");
        assert!(error.contains("Deletion of c failed"), "{error}");
        assert!(!error.contains("not attempted"), "{error}");
    }

    #[tokio::test]
    async fn an_outage_during_uploads_also_stops_the_deletes() {
        let server = MockServer::start().await;
        let config = config(&server);
        let nextcloud = Nextcloud::new(http::test_http(), &config.nextcloud, None);
        Mock::given(wiremock::matchers::any())
            .respond_with(ResponseTemplate::new(503))
            .mount(&server)
            .await;
        let events: String = (0..5)
            .map(|n| format!("BEGIN:VEVENT\nUID:{n}\nEND:VEVENT\n"))
            .collect();
        let feed = format!("BEGIN:VCALENDAR\n{events}END:VCALENDAR");
        let source = event_group::source_groups(&ical::parse(&feed).unwrap(), None);
        let plan = Plan {
            uploads: source.keys().cloned().collect(),
            deletes: vec!["c".to_string(), "d".to_string()],
            ..Plan::default()
        };

        let error = execute(&nextcloud, &config, &source, &BTreeMap::new(), &plan).await;
        let error = error.unwrap_err().to_string();
        assert!(error.contains("5 failed"), "{error}");
        assert!(
            error.contains("0 uploads and 2 deletions were not attempted"),
            "{error}"
        );
        let requests = server.received_requests().await.unwrap();
        assert!(requests.iter().all(|r| r.method.as_str() != "DELETE"));
    }
}
