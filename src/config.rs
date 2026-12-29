//! Configuration from environment variables. See docs/design.md, rules 9 to 12.

use std::ffi::OsString;
use std::fmt;

use anyhow::{Context, Result, anyhow, bail};
use reqwest::Url;

use crate::http::display_url;

const DEFAULT_MAX_CONCURRENT_REQUESTS: usize = 4;

/// Reads one variable, normally `std::env::var_os`.
type Lookup<'a> = &'a dyn Fn(&str) -> Option<OsString>;

pub struct Account {
    /// Base URL without trailing slash and without credentials.
    pub url: String,
    pub username: String,
    pub password: String,
}

pub struct Config {
    /// Secret: use `display_url` in messages.
    pub ics_url: Url,
    pub ics_username: Option<String>,
    pub ics_password: Option<String>,
    pub nextcloud: Account,
    /// Calendar collection URL with trailing slash.
    pub calendar_url: String,
    pub feed_id: Option<String>,
    pub allow_empty_feed: bool,
    pub max_concurrent_requests: usize,
}

impl Account {
    pub fn from_env() -> Result<Self> {
        Self::load(&|name| std::env::var_os(name))
    }

    pub fn load(lookup: Lookup) -> Result<Self> {
        let username = required(lookup, "NEXTCLOUD_USERNAME")?;
        check_path_segment("NEXTCLOUD_USERNAME", &username)?;
        Ok(Self {
            url: parse_nextcloud_url(&required(lookup, "NEXTCLOUD_URL")?)?,
            username,
            password: required(lookup, "NEXTCLOUD_PASSWORD")?,
        })
    }
}

impl Config {
    pub fn from_env() -> Result<Self> {
        Self::load(&|name| std::env::var_os(name))
    }

    pub fn load(lookup: Lookup) -> Result<Self> {
        let nextcloud = Account::load(lookup)?;
        let calendar_id = required(lookup, "CALENDAR_ID")?;
        let calendar_id = calendar_id.trim_matches('/');
        check_path_segment("CALENDAR_ID", calendar_id)?;

        Ok(Self {
            ics_url: parse_http_url("ICS_URL", &required(lookup, "ICS_URL")?)?,
            ics_username: read(lookup, "ICS_USERNAME")?.filter(|name| !name.is_empty()),
            ics_password: read(lookup, "ICS_PASSWORD")?,
            calendar_url: format!(
                "{}/remote.php/dav/calendars/{}/{}/",
                nextcloud.url, nextcloud.username, calendar_id
            ),
            nextcloud,
            feed_id: optional(lookup, "FEED_ID", parse_feed_id)?,
            allow_empty_feed: optional(lookup, "ALLOW_EMPTY_FEED", parse_bool)?.unwrap_or(false),
            max_concurrent_requests: optional(lookup, "MAX_CONCURRENT_REQUESTS", parse_positive)?
                .unwrap_or(DEFAULT_MAX_CONCURRENT_REQUESTS),
        })
    }
}

impl fmt::Debug for Account {
    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
        f.debug_struct("Account")
            .field("url", &self.url)
            .field("username", &self.username)
            .field("password", &"***")
            .finish()
    }
}

impl fmt::Debug for Config {
    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
        f.debug_struct("Config")
            .field("ics_url", &display_url(&self.ics_url))
            .field("ics_username", &self.ics_username.as_ref().map(|_| "***"))
            .field("ics_password", &self.ics_password.as_ref().map(|_| "***"))
            .field("nextcloud", &self.nextcloud)
            .field("calendar_url", &self.calendar_url)
            .field("feed_id", &self.feed_id)
            .field("allow_empty_feed", &self.allow_empty_feed)
            .field("max_concurrent_requests", &self.max_concurrent_requests)
            .finish()
    }
}

/// Value of `name`, or the content of the file named by `{name}_FILE`.
/// Error messages must not contain values: a secret may have ended up in the wrong variable.
fn read(lookup: Lookup, name: &str) -> Result<Option<String>> {
    let file_variable = format!("{name}_FILE");
    let value = lookup(name);
    let Some(path) = lookup(&file_variable).filter(|path| !path.is_empty()) else {
        return value
            .map(OsString::into_string)
            .transpose()
            .map_err(|_| anyhow!("{name} is not valid UTF-8"));
    };
    if value.is_some_and(|value| !value.is_empty()) {
        bail!("{name} and {file_variable} are both set, use only one of them");
    }
    let content = std::fs::read_to_string(path)
        .with_context(|| format!("Failed to read the file given in {file_variable}"))?;
    Ok(Some(content.trim_end_matches(['\r', '\n']).to_string()))
}

fn required(lookup: Lookup, name: &str) -> Result<String> {
    read(lookup, name)?
        .filter(|value| !value.trim().is_empty())
        .with_context(|| format!("{name} is not set"))
}

/// Parses the trimmed value; empty means unset.
fn optional<T>(
    lookup: Lookup,
    name: &str,
    parse: fn(&str, &str) -> Result<T>,
) -> Result<Option<T>> {
    let value = read(lookup, name)?.unwrap_or_default();
    match value.trim() {
        "" => Ok(None),
        value => parse(name, value).map(Some),
    }
}

fn parse_http_url(name: &str, value: &str) -> Result<Url> {
    Url::parse(value)
        .ok()
        .filter(|url| matches!(url.scheme(), "http" | "https"))
        .with_context(|| format!("{name} is not a valid http:// or https:// URL"))
}

fn parse_nextcloud_url(value: &str) -> Result<String> {
    let mut url = parse_http_url("NEXTCLOUD_URL", value)?;
    if url.query().is_some() || url.fragment().is_some() {
        bail!("NEXTCLOUD_URL must not contain '?' or '#'");
    }
    // The credentials come from their own variables; these would only leak into messages.
    let _ = url.set_username("");
    let _ = url.set_password(None);
    Ok(url.as_str().trim_end_matches('/').to_string())
}

/// Rejects values that would make requests hit something other than the calendar.
fn check_path_segment(name: &str, value: &str) -> Result<()> {
    if matches!(value, "" | "." | "..") || value.contains(['/', '\\', '?', '#']) {
        bail!("{name} must be a single path segment without '/', '\\', '?' or '#'");
    }
    Ok(())
}

fn parse_feed_id(name: &str, value: &str) -> Result<String> {
    let allowed = |c: char| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-');
    if !value.chars().all(allowed) {
        bail!("{name} may only contain letters (a-z), digits, '.', '_' and '-'");
    }
    Ok(value.to_string())
}

fn parse_bool(name: &str, value: &str) -> Result<bool> {
    match value.to_ascii_lowercase().as_str() {
        "true" => Ok(true),
        "false" => Ok(false),
        _ => bail!("{name} must be true or false"),
    }
}

fn parse_positive(name: &str, value: &str) -> Result<usize> {
    value
        .parse()
        .ok()
        .filter(|number| *number >= 1)
        .with_context(|| format!("{name} must be a whole number of at least 1"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashMap;

    fn load(overrides: &[(&str, &str)]) -> Result<Config> {
        let mut variables = HashMap::from([
            ("NEXTCLOUD_URL", "https://cloud.example.com"),
            ("NEXTCLOUD_USERNAME", "alice"),
            ("NEXTCLOUD_PASSWORD", "nc-secret"),
            ("CALENDAR_ID", "work"),
            (
                "ICS_URL",
                "https://u:pw@feed.example.com/token-path?key=abc",
            ),
        ]);
        variables.extend(overrides.iter().copied());
        Config::load(&|name| variables.get(name).map(OsString::from))
    }

    fn load_error(overrides: &[(&str, &str)]) -> String {
        format!("{:?}", load(overrides).unwrap_err())
    }

    #[test]
    fn defaults() {
        let config = load(&[]).unwrap();
        assert_eq!(
            config.calendar_url,
            "https://cloud.example.com/remote.php/dav/calendars/alice/work/"
        );
        assert_eq!(config.ics_username, None);
        assert_eq!(config.feed_id, None);
        assert!(!config.allow_empty_feed);
        assert_eq!(config.max_concurrent_requests, 4);
    }

    #[test]
    fn missing_or_empty_required_variable_is_named() {
        assert!(load_error(&[("NEXTCLOUD_PASSWORD", "")]).contains("NEXTCLOUD_PASSWORD"));
        assert!(load_error(&[("CALENDAR_ID", " ")]).contains("CALENDAR_ID"));
    }

    #[test]
    fn nextcloud_url_is_normalised() {
        let config = load(&[("NEXTCLOUD_URL", "https://a:b@example.com/cloud//")]).unwrap();
        assert_eq!(config.nextcloud.url, "https://example.com/cloud");
    }

    #[test]
    fn calendar_id_cannot_point_elsewhere() {
        for id in ["..", "a/b", "a?b", "#"] {
            assert!(load(&[("CALENDAR_ID", id)]).is_err(), "{id}");
        }
    }

    #[test]
    fn feed_id() {
        let feed_id = |value| load(&[("FEED_ID", value)]).map(|config| config.feed_id);
        assert_eq!(feed_id(" uni-1._A ").unwrap().as_deref(), Some("uni-1._A"));
        assert_eq!(feed_id("  ").unwrap(), None);
        for bad in ["a b", "a:b", "ü", "a\nb"] {
            assert!(feed_id(bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn allow_empty_feed() {
        let allow = |value| load(&[("ALLOW_EMPTY_FEED", value)]).map(|c| c.allow_empty_feed);
        assert!(allow("true").unwrap());
        assert!(allow("TRUE").unwrap());
        assert!(!allow("false").unwrap());
        assert!(!allow("").unwrap());
        assert!(allow("yes").is_err());
    }

    #[test]
    fn max_concurrent_requests() {
        let load_max = |value| load(&[("MAX_CONCURRENT_REQUESTS", value)]);
        assert_eq!(load_max("1").unwrap().max_concurrent_requests, 1);
        assert_eq!(load_max("").unwrap().max_concurrent_requests, 4);
        for bad in ["0", "-1", "many", "1.5"] {
            let error = load_error(&[("MAX_CONCURRENT_REQUESTS", bad)]);
            assert!(error.contains("MAX_CONCURRENT_REQUESTS"), "{bad}");
        }
    }

    #[test]
    fn values_from_files() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("password");
        std::fs::write(&path, " from file \r\n").unwrap();
        let path = path.to_str().unwrap();

        let config = load(&[
            ("NEXTCLOUD_PASSWORD", ""),
            ("NEXTCLOUD_PASSWORD_FILE", path),
        ]);
        assert_eq!(config.unwrap().nextcloud.password, " from file ");
        let config = load(&[("ICS_PASSWORD_FILE", path)]).unwrap();
        assert_eq!(config.ics_password.as_deref(), Some(" from file "));

        assert!(load_error(&[("NEXTCLOUD_PASSWORD_FILE", path)]).contains("both set"));
        let missing = load_error(&[("FEED_ID_FILE", "/does/not/exist")]);
        assert!(missing.contains("FEED_ID_FILE") && !missing.contains("/does/not"));
    }

    #[test]
    fn secrets_are_not_shown() {
        let config = load(&[("ICS_USERNAME", "bob"), ("ICS_PASSWORD", "ics-secret")]).unwrap();
        let debug = format!("{config:?} {config:#?}");
        for secret in ["nc-secret", "ics-secret", "token-path", "abc", "pw"] {
            assert!(!debug.contains(secret), "{secret} in {debug}");
        }
        assert!(debug.contains("https://feed.example.com"));

        for url in ["https://exa mple.com/token", "webcal://x/token", "token"] {
            assert!(!load_error(&[("ICS_URL", url)]).contains("token"));
        }
    }
}
