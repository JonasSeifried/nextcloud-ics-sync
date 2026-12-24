//! Pure sync decisions. See docs/design.md, rules 8 to 10.

use std::collections::BTreeMap;

use anyhow::{Result, ensure};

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
    source: &BTreeMap<String, SourceGroup>,
    server: &BTreeMap<String, ServerGroup>,
    feed_id: Option<&str>,
    allow_empty_feed: bool,
) -> Result<Plan> {
    let mut plan = Plan::default();

    for (key, group) in source {
        match server.get(key) {
            None => plan.uploads.push(key.clone()),
            Some(existing) if !may_replace(existing, feed_id) => plan.foreign.push(key.clone()),
            Some(existing) if is_ours(existing, feed_id) && is_unchanged(group, existing) => {
                plan.unchanged += 1;
            }
            Some(_) => plan.uploads.push(key.clone()),
        }
    }

    plan.deletes = owned_keys(server, feed_id);
    plan.deletes.retain(|key| !source.contains_key(key));

    ensure!(
        !source.is_empty() || plan.deletes.is_empty() || allow_empty_feed,
        "The feed contains no usable events, but {} synced event(s) would be deleted. \
         Nothing was changed. Set ALLOW_EMPTY_FEED=true if this is intended.",
        plan.deletes.len()
    );
    Ok(plan)
}

/// Keys of all events owned by this feed.
pub fn owned_keys(server: &BTreeMap<String, ServerGroup>, feed_id: Option<&str>) -> Vec<String> {
    server
        .iter()
        .filter(|(_, group)| is_ours(group, feed_id))
        .map(|(key, _)| key.clone())
        .collect()
}

/// Only these may be deleted.
pub fn is_ours(group: &ServerGroup, feed_id: Option<&str>) -> bool {
    group.synced && group.feed_id.as_deref() == feed_id
}

/// Ours, or uploaded before FEED_ID was set: uploading it again adopts it.
pub fn may_replace(group: &ServerGroup, feed_id: Option<&str>) -> bool {
    is_ours(group, feed_id) || (group.synced && group.feed_id.is_none())
}

fn is_unchanged(source: &SourceGroup, server: &ServerGroup) -> bool {
    server.hash.as_ref() == Some(&source.hash) && server.last_modified == source.last_modified
}

#[cfg(test)]
mod tests {
    use super::*;

    fn source(keys: &[&str]) -> BTreeMap<String, SourceGroup> {
        keys.iter()
            .map(|key| {
                let group = SourceGroup {
                    hash: "hash".to_string(),
                    last_modified: vec!["1".to_string()],
                    ..SourceGroup::default()
                };
                (key.to_string(), group)
            })
            .collect()
    }

    /// A group equal to what `source` creates.
    fn synced(feed_id: Option<&str>) -> ServerGroup {
        ServerGroup {
            synced: true,
            feed_id: feed_id.map(str::to_string),
            hash: Some("hash".to_string()),
            last_modified: vec!["1".to_string()],
        }
    }

    fn server(groups: Vec<(&str, ServerGroup)>) -> BTreeMap<String, ServerGroup> {
        groups
            .into_iter()
            .map(|(key, group)| (key.to_string(), group))
            .collect()
    }

    #[test]
    fn uploads_new_and_deletes_stale() {
        let server = server(vec![("same", synced(None)), ("stale", synced(None))]);
        let plan = plan_sync(&source(&["new", "same"]), &server, None, false).unwrap();
        assert_eq!(
            plan,
            Plan {
                uploads: vec!["new".to_string()],
                deletes: vec!["stale".to_string()],
                unchanged: 1,
                foreign: vec![],
            }
        );
    }

    #[test]
    fn uploads_when_hash_or_last_modified_differ() {
        let changes = [
            ServerGroup {
                hash: Some("other".to_string()),
                ..synced(None)
            },
            ServerGroup {
                hash: None,
                ..synced(None)
            },
            ServerGroup {
                last_modified: vec!["2".to_string()],
                ..synced(None)
            },
            ServerGroup {
                last_modified: vec![],
                ..synced(None)
            },
        ];
        for existing in changes {
            let server = server(vec![("a", existing)]);
            let plan = plan_sync(&source(&["a"]), &server, None, false).unwrap();
            assert_eq!(plan.uploads, ["a"]);
            assert_eq!(plan.unchanged, 0);
        }
    }

    #[test]
    fn never_touches_the_users_events() {
        let tagged_but_not_synced = ServerGroup {
            synced: false,
            ..synced(Some("work"))
        };
        for feed_id in [None, Some("work")] {
            let server = server(vec![
                ("in-feed", ServerGroup::default()),
                ("not-in-feed", ServerGroup::default()),
                ("tagged", tagged_but_not_synced.clone()),
            ]);
            let plan = plan_sync(&source(&["in-feed", "tagged"]), &server, feed_id, true).unwrap();
            assert_eq!(
                plan,
                Plan {
                    foreign: vec!["in-feed".to_string(), "tagged".to_string()],
                    ..Plan::default()
                }
            );
        }
    }

    #[test]
    fn never_touches_other_feeds() {
        for feed_id in [None, Some("work")] {
            let server = server(vec![
                ("in-feed", synced(Some("home"))),
                ("not-in-feed", synced(Some("home"))),
            ]);
            let plan = plan_sync(&source(&["in-feed"]), &server, feed_id, true).unwrap();
            assert_eq!(
                plan,
                Plan {
                    foreign: vec!["in-feed".to_string()],
                    ..Plan::default()
                }
            );
        }
    }

    #[test]
    fn adopts_untagged_events_but_does_not_delete_them() {
        let server = server(vec![("a", synced(None)), ("stale", synced(None))]);
        let plan = plan_sync(&source(&["a"]), &server, Some("work"), false).unwrap();
        assert_eq!(
            plan,
            Plan {
                uploads: vec!["a".to_string()],
                ..Plan::default()
            }
        );
    }

    #[test]
    fn empty_feed_needs_permission_to_delete() {
        let ours = server(vec![("a", synced(None))]);
        let error = plan_sync(&source(&[]), &ours, None, false).unwrap_err();
        assert!(error.to_string().contains("ALLOW_EMPTY_FEED"));
        let plan = plan_sync(&source(&[]), &ours, None, true).unwrap();
        assert_eq!(plan.deletes, ["a"]);
    }

    #[test]
    fn empty_feed_without_deletes_is_fine() {
        for server in [
            server(vec![]),
            server(vec![("a", ServerGroup::default())]),
            server(vec![("a", synced(Some("home")))]),
        ] {
            let plan = plan_sync(&source(&[]), &server, None, false).unwrap();
            assert_eq!(plan, Plan::default());
        }
    }

    #[test]
    fn owned_keys_match_the_feed_id_exactly() {
        let server = server(vec![
            ("home", synced(Some("home"))),
            ("untagged", synced(None)),
            ("user", ServerGroup::default()),
            ("work", synced(Some("work"))),
        ]);
        assert_eq!(owned_keys(&server, None), ["untagged"]);
        assert_eq!(owned_keys(&server, Some("work")), ["work"]);
        assert!(owned_keys(&server, Some("WORK")).is_empty());
    }
}
