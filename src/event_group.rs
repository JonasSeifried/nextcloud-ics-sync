//! Groups events by UID and prepares them for upload. See docs/design.md, rules 2 to 8.

use std::collections::BTreeMap;

use crate::ical::Component;

pub const SYNCED_PROPERTY: &str = "X-SYNCED";
pub const FEED_PROPERTY: &str = "X-NC-ICS-SYNC-FEED";
pub const HASH_PROPERTY: &str = "X-NC-ICS-SYNC-HASH";

/// A group from the feed, ready to upload.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SourceGroup {
    /// Complete VCALENDAR text to PUT.
    pub body: String,
    pub hash: String,
    /// Sorted LAST-MODIFIED values of the events that have one.
    pub last_modified: Vec<String>,
}

/// What we need to know about a group already on the server.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ServerGroup {
    pub synced: bool,
    pub feed_id: Option<String>,
    pub hash: Option<String>,
    /// Sorted LAST-MODIFIED values of the events that have one.
    pub last_modified: Vec<String>,
}

/// Feed groups by key.
pub fn source_groups(
    _calendars: &[Component],
    _feed_id: Option<&str>,
) -> BTreeMap<String, SourceGroup> {
    todo!()
}

/// Server groups by key (the UID as stored).
pub fn server_groups(_calendars: &[Component]) -> BTreeMap<String, ServerGroup> {
    todo!()
}
