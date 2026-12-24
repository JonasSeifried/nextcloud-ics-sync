//! Pure sync decisions. See docs/design.md, rules 8 to 10.

use std::collections::BTreeMap;

use anyhow::Result;

use crate::event_group::{ServerGroup, SourceGroup};

#[derive(Debug, Default, PartialEq, Eq)]
pub struct Plan {
    /// Keys to upload.
    pub uploads: Vec<String>,
    /// Keys to delete.
    pub deletes: Vec<String>,
    pub unchanged: usize,
    /// Keys left alone because they belong to the user or to another feed.
    pub foreign: Vec<String>,
}

/// Fails when an empty feed would delete events and `allow_empty_feed` is false.
pub fn plan_sync(
    _source: &BTreeMap<String, SourceGroup>,
    _server: &BTreeMap<String, ServerGroup>,
    _feed_id: Option<&str>,
    _allow_empty_feed: bool,
) -> Result<Plan> {
    todo!()
}

/// Keys of all events owned by this feed.
pub fn owned_keys(_server: &BTreeMap<String, ServerGroup>, _feed_id: Option<&str>) -> Vec<String> {
    todo!()
}
