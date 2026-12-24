//! Groups events by UID and prepares them for upload. See docs/design.md, rules 2 to 8.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;

use log::warn;
use sha2::{Digest, Sha256};

use crate::ical::{Component, Property};

pub const SYNCED_PROPERTY: &str = "X-SYNCED";
pub const FEED_PROPERTY: &str = "X-NC-ICS-SYNC-FEED";
pub const HASH_PROPERTY: &str = "X-NC-ICS-SYNC-HASH";
/// Repeats the key. A copy made in Nextcloud keeps it but gets a new UID, so it is not ours.
pub const KEY_PROPERTY: &str = "X-NC-ICS-SYNC-KEY";

/// Changing this makes every event upload again.
const HASH_FORMAT: &str = "nextcloud-ics-sync/1";
const PRODID: &str = "-//nextcloud-ics-sync//EN";

/// A group from the feed, ready to upload.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SourceGroup {
    pub(crate) events: Vec<Component>,
    pub(crate) timezones: Vec<Arc<Timezone>>,
    pub hash: String,
    /// Sorted LAST-MODIFIED values of the events that have one.
    pub last_modified: Vec<String>,
}

/// Shared by all groups that use it: definitions can be large.
#[derive(Debug, PartialEq, Eq)]
pub(crate) struct Timezone {
    component: Component,
    digest: Digest32,
}

type Digest32 = [u8; 32];

/// The first definition of each TZID in a calendar.
type Timezones = BTreeMap<String, Arc<Timezone>>;

/// What we need to know about a group already on the server.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ServerGroup {
    pub synced: bool,
    pub feed_id: Option<String>,
    pub hash: Option<String>,
    /// Sorted LAST-MODIFIED values of the events that have one.
    pub last_modified: Vec<String>,
}

/// Value and TZID of a RECURRENCE-ID.
type RecurrenceId = (String, Option<String>);

#[derive(Clone, Copy)]
struct FeedEvent<'a> {
    event: &'a Component,
    /// Definitions in the event's own calendar.
    timezones: &'a Timezones,
}

/// Events of one UID. The master has no RECURRENCE-ID, so it sorts first.
type FeedGroup<'a> = BTreeMap<Option<RecurrenceId>, FeedEvent<'a>>;

/// Feed groups by key.
pub fn source_groups(
    calendars: &[Component],
    feed_id: Option<&str>,
) -> BTreeMap<String, SourceGroup> {
    let mut by_uid: BTreeMap<String, FeedGroup> = BTreeMap::new();
    let mut without_uid = 0;
    let timezones: Vec<_> = calendars.iter().map(timezones_of).collect();
    let mut all_timezones = Timezones::new();
    for (tzid, timezone) in timezones.iter().flatten() {
        all_timezones
            .entry(tzid.clone())
            .or_insert_with(|| timezone.clone());
    }

    for (calendar, timezones) in calendars.iter().zip(&timezones) {
        for event in events(calendar) {
            match event.value("UID").filter(|uid| !uid.is_empty()) {
                Some(uid) => {
                    by_uid
                        .entry(unescape_uid(uid))
                        .or_default()
                        .insert(recurrence_id(event), FeedEvent { event, timezones });
                }
                None => without_uid += 1,
            }
        }
    }
    if without_uid > 0 {
        warn!("Skipped {without_uid} event(s) without a UID");
    }

    let mut groups = BTreeMap::new();
    for (uid, group) in by_uid {
        let key = key_from_uid(&uid);
        let group = source_group(&group, &key, feed_id, &all_timezones);
        if groups.insert(key.clone(), group).is_some() {
            warn!("Several UIDs in the feed map to the key {key}, only one of them is synced");
        }
    }
    groups
}

/// Server groups by key (the UID as stored).
pub fn server_groups(calendars: &[Component]) -> BTreeMap<String, ServerGroup> {
    let mut by_key: BTreeMap<String, Vec<&Component>> = BTreeMap::new();
    for event in calendars.iter().flat_map(events) {
        if let Some(uid) = event.value("UID") {
            by_key.entry(uid.to_string()).or_default().push(event);
        }
    }
    by_key
        .into_iter()
        .map(|(key, events)| {
            let group = server_group(&key, &events);
            (key, group)
        })
        .collect()
}

fn source_group(
    group: &FeedGroup,
    key: &str,
    feed_id: Option<&str>,
    all_timezones: &Timezones,
) -> SourceGroup {
    let timezones = referenced_timezones(group, all_timezones);
    let mut events: Vec<_> = group
        .values()
        .map(|source| outgoing_event(source.event, key, feed_id))
        .collect();

    let digests = timezones.iter().map(|timezone| timezone.digest);
    let hash = hash(digests.chain(events.iter().map(component_digest)).collect());
    for event in &mut events {
        event.lines.push(format!("{HASH_PROPERTY}:{hash}"));
    }
    SourceGroup {
        events,
        timezones,
        hash,
        last_modified: last_modified(group.values().map(|source| source.event)),
    }
}

impl SourceGroup {
    /// Complete VCALENDAR text to PUT.
    pub fn body(&self) -> String {
        let timezones = self.timezones.iter().map(|timezone| &timezone.component);
        let children: String = timezones
            .chain(&self.events)
            .map(Component::serialize)
            .collect();
        format!("BEGIN:VCALENDAR\r\nVERSION:2.0\r\nPRODID:{PRODID}\r\n{children}END:VCALENDAR\r\n")
    }
}

fn server_group(key: &str, events: &[&Component]) -> ServerGroup {
    // An event without our hash was added on the server, so the group is not what we uploaded.
    let hashes: BTreeSet<_> = events
        .iter()
        .map(|event| event.value(HASH_PROPERTY))
        .collect();
    let hash = match hashes.first() {
        Some(Some(hash)) if hashes.len() == 1 => Some(hash.to_string()),
        _ => None,
    };
    ServerGroup {
        synced: is_valid_key(key)
            && events
                .iter()
                .any(|event| event.value(SYNCED_PROPERTY).is_some())
            && events
                .iter()
                .filter_map(|event| event.value(KEY_PROPERTY))
                .all(|original| original == key),
        feed_id: events
            .iter()
            .find_map(|event| event.value(FEED_PROPERTY))
            .map(unescape_text),
        hash,
        last_modified: last_modified(events.iter().copied()),
    }
}

fn events(calendar: &Component) -> impl Iterator<Item = &Component> {
    calendar
        .children
        .iter()
        .filter(|child| child.name == "VEVENT")
}

fn recurrence_id(event: &Component) -> Option<RecurrenceId> {
    let property = event.property("RECURRENCE-ID")?;
    let tzid = property.param("TZID").map(unescape_text);
    Some((property.value.to_string(), tzid))
}

fn last_modified<'a>(events: impl Iterator<Item = &'a Component>) -> Vec<String> {
    let mut values: Vec<_> = events
        .filter_map(|event| event.value("LAST-MODIFIED"))
        .map(str::to_string)
        .collect();
    values.sort();
    values
}

fn outgoing_event(event: &Component, key: &str, feed_id: Option<&str>) -> Component {
    let mut event = without_invitations(event);
    event.lines.retain(|line| {
        let property = Property::parse(line);
        ![
            SYNCED_PROPERTY,
            FEED_PROPERTY,
            HASH_PROPERTY,
            KEY_PROPERTY,
            "UID",
        ]
        .iter()
        .any(|name| property.is(name))
    });
    event.lines.insert(0, format!("UID:{key}"));
    event.lines.push(format!("{SYNCED_PROPERTY}:TRUE"));
    event.lines.push(format!("{KEY_PROPERTY}:{key}"));
    if let Some(feed_id) = feed_id {
        event
            .lines
            .push(format!("{FEED_PROPERTY}:{}", escape_text(feed_id)));
    }
    event
}

/// Copy in which the server is told not to contact any organizer or attendee.
fn without_invitations(component: &Component) -> Component {
    let lines = component
        .lines
        .iter()
        .map(|line| {
            let property = Property::parse(line);
            if !property.is("ORGANIZER") && !property.is("ATTENDEE") {
                return line.clone();
            }
            let mut result = format!("{};SCHEDULE-AGENT=CLIENT", property.name);
            for param in property.params {
                let key = param.split('=').next().unwrap_or_default();
                if !key.trim().eq_ignore_ascii_case("SCHEDULE-AGENT") {
                    result.push(';');
                    result.push_str(param);
                }
            }
            result.push(':');
            result.push_str(property.value);
            result
        })
        .collect();
    Component {
        name: component.name.clone(),
        lines,
        children: component.children.iter().map(without_invitations).collect(),
    }
}

/// The timezones a group references, sorted by TZID. The same TZID can mean different things in
/// different calendars, so the definition next to the event is preferred.
fn referenced_timezones(group: &FeedGroup, all_timezones: &Timezones) -> Vec<Arc<Timezone>> {
    let mut zones = Timezones::new();
    for source in group.values() {
        let mut tzids = BTreeSet::new();
        collect_tzids(source.event, &mut tzids);
        for tzid in tzids {
            if zones.contains_key(&tzid) {
                continue;
            }
            let zone = source.timezones.get(&tzid);
            let zone = zone.or_else(|| all_timezones.get(&tzid));
            if let Some(zone) = zone {
                zones.insert(tzid, zone.clone());
            }
        }
    }
    zones.into_values().collect()
}

fn collect_tzids(component: &Component, tzids: &mut BTreeSet<String>) {
    tzids.extend(
        component
            .properties()
            .filter_map(|property| property.param("TZID").map(unescape_text)),
    );
    for child in &component.children {
        collect_tzids(child, tzids);
    }
}

fn timezones_of(calendar: &Component) -> Timezones {
    let mut timezones = Timezones::new();
    for component in calendar.children.iter().filter(|c| c.name == "VTIMEZONE") {
        if let Some(tzid) = component.value("TZID") {
            let tzid = unescape_text(tzid.trim().trim_matches('"'));
            timezones.entry(tzid).or_insert_with(|| {
                Arc::new(Timezone {
                    component: component.clone(),
                    digest: component_digest(component),
                })
            });
        }
    }
    timezones
}

fn hash(digests: Vec<Digest32>) -> String {
    let mut hasher = Sha256::new();
    hash_text(&mut hasher, HASH_FORMAT);
    hash_digests(&mut hasher, digests);
    hasher
        .finalize()
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect()
}

/// Lists and texts are prefixed with their length, so that different content cannot look the same.
fn hash_digests(hasher: &mut Sha256, mut digests: Vec<Digest32>) {
    digests.sort();
    hash_length(hasher, digests.len());
    for digest in digests {
        hasher.update(digest);
    }
}

fn component_digest(component: &Component) -> Digest32 {
    let mut lines: Vec<_> = component
        .lines
        .iter()
        .filter(|line| !Property::parse(line).is("DTSTAMP"))
        .collect();
    lines.sort();

    let mut hasher = Sha256::new();
    hash_text(&mut hasher, &component.name);
    hash_length(&mut hasher, lines.len());
    for line in lines {
        hash_text(&mut hasher, line);
    }
    let children = component.children.iter().map(component_digest);
    hash_digests(&mut hasher, children.collect());
    hasher.finalize().into()
}

fn hash_text(hasher: &mut Sha256, text: &str) {
    hash_length(hasher, text.len());
    hasher.update(text);
}

fn hash_length(hasher: &mut Sha256, length: usize) {
    hasher.update((length as u64).to_be_bytes());
}

fn key_from_uid(uid: &str) -> String {
    urlencoding::encode(uid).replace("%2F", "-")
}

/// Whether we could have written this key. Keys end up in URLs, so anything else is never touched.
/// Accepting `%64entist` would be dangerous, since the server treats it like `dentist`.
pub fn is_valid_key(key: &str) -> bool {
    !key.is_empty() && urlencoding::decode(key).is_ok_and(|uid| key_from_uid(&uid) == key)
}

/// Unescapes exactly like versions <= 1.0.1 did, quirks included: the keys must not change.
fn unescape_uid(uid: &str) -> String {
    uid.replace(r"\\", r"\")
        .replace(r"\,", ",")
        .replace(r"\;", ";")
        .replace(r"\:", ":")
        .replace(r"\N", "\n")
        .replace(r"\n", "\n")
}

fn escape_text(text: &str) -> String {
    text.replace('\\', r"\\")
        .replace(';', r"\;")
        .replace(',', r"\,")
        .replace('\n', r"\n")
}

fn unescape_text(text: &str) -> String {
    let mut result = String::with_capacity(text.len());
    let mut chars = text.chars();
    while let Some(c) = chars.next() {
        if c != '\\' {
            result.push(c);
            continue;
        }
        match chars.next() {
            Some('n' | 'N') => result.push('\n'),
            Some(c @ ('\\' | ';' | ',' | ':')) => result.push(c),
            Some(c) => result.extend(['\\', c]),
            None => result.push('\\'),
        }
    }
    result
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ical::parse;

    fn calendar(content: &str) -> String {
        format!("BEGIN:VCALENDAR\nMETHOD:PUBLISH\nX-WR-CALNAME:x\n{content}END:VCALENDAR\n")
    }

    fn event(lines: &str) -> String {
        format!("BEGIN:VEVENT\n{lines}\nEND:VEVENT\n")
    }

    fn zone(tzid: &str, offset: &str) -> String {
        format!(
            "BEGIN:VTIMEZONE\nTZID:{tzid}\nBEGIN:STANDARD\nTZOFFSETTO:{offset}\nEND:STANDARD\nEND:VTIMEZONE\n"
        )
    }

    fn groups(text: &str) -> BTreeMap<String, SourceGroup> {
        source_groups(&parse(text).unwrap(), None)
    }

    /// The only group of a feed with this content.
    fn group(content: &str) -> SourceGroup {
        let mut groups = groups(&calendar(content));
        assert_eq!(groups.len(), 1);
        groups.pop_first().unwrap().1
    }

    fn body(group: &SourceGroup) -> Component {
        parse(&group.body()).unwrap().remove(0)
    }

    fn body_events(group: &SourceGroup) -> Vec<Component> {
        events(&body(group)).cloned().collect()
    }

    fn tzids(group: &SourceGroup) -> Vec<String> {
        body(group)
            .children
            .iter()
            .filter(|child| child.name == "VTIMEZONE")
            .map(|zone| zone.value("TZID").unwrap().to_string())
            .collect()
    }

    fn summaries(group: &SourceGroup) -> Vec<String> {
        body_events(group)
            .iter()
            .map(|event| event.value("SUMMARY").unwrap().to_string())
            .collect()
    }

    #[test]
    fn keys_match_version_1_0_1() {
        for (uid, key) in [
            ("abc-1_2.3~4", "abc-1_2.3~4"),
            ("a@example.com", "a%40example.com"),
            ("a/b c", "a-b%20c"),
            ("a%2Fb", "a%252Fb"),
            (r"a\,b\;c\:d", "a%2Cb%3Bc%3Ad"),
            (r"a\\b", "a%5Cb"),
            (r"a\nb\Nc", "a%0Ab%0Ac"),
            // Quirks of the sequential replacement in the old library.
            (r"a\\nb", "a%0Ab"),
            (r"a\\\\,b", "a%5C%2Cb"),
            ("ü", "%C3%BC"),
            ("a ", "a%20"),
        ] {
            let groups = groups(&calendar(&event(&format!("UID:{uid}"))));
            assert_eq!(groups.keys().collect::<Vec<_>>(), [key], "{uid}");
            assert_eq!(body_events(&groups[key])[0].value("UID"), Some(key));
        }
    }

    #[test]
    fn server_uids_are_used_as_stored() {
        let text = calendar(&event("UID:a%40b\nX-SYNCED:TRUE"));
        let groups = server_groups(&parse(&text).unwrap());
        assert_eq!(groups.keys().collect::<Vec<_>>(), ["a%40b"]);
    }

    #[test]
    fn body_has_required_properties_and_tags() {
        let group = group(&event("UID:1\nSUMMARY:x"));
        assert_eq!(group.hash.len(), 64);
        let hash_line = format!("X-NC-ICS-SYNC-HASH:{}", group.hash);
        let (hash_start, hash_end) = hash_line.split_at(75);
        assert_eq!(
            group.body(),
            [
                "BEGIN:VCALENDAR",
                "VERSION:2.0",
                "PRODID:-//nextcloud-ics-sync//EN",
                "BEGIN:VEVENT",
                "UID:1",
                "SUMMARY:x",
                "X-SYNCED:TRUE",
                "X-NC-ICS-SYNC-KEY:1",
                hash_start,
                &format!(" {hash_end}"),
                "END:VEVENT",
                "END:VCALENDAR",
                "",
            ]
            .join("\r\n")
        );
    }

    #[test]
    fn replaces_only_our_own_properties() {
        let group = group(&event(
            "UID:1\nx-synced;A=\"b:c\":FALSE\nX-SYNCED:2\nX-NC-ICS-SYNC-FEED:evil\n\
             X-NC-ICS-SYNC-HASH:evil\nX-NC-ICS-SYNC-KEY:evil\nX-SYNCED-BY:keep\nCOMMENT:one\nCOMMENT:two\nCOMMENT:one\n\
             BEGIN:VALARM\nUID:alarm\nX-SYNCED:nested\nBEGIN:X-SUB\nX-A:1\nEND:X-SUB\nEND:VALARM\n\
             BEGIN:VALARM\nACTION:AUDIO\nEND:VALARM",
        ));
        let event = &body_events(&group)[0];
        assert_eq!(
            event.lines,
            [
                "UID:1",
                "X-SYNCED-BY:keep",
                "COMMENT:one",
                "COMMENT:two",
                "COMMENT:one",
                "X-SYNCED:TRUE",
                "X-NC-ICS-SYNC-KEY:1",
                &format!("X-NC-ICS-SYNC-HASH:{}", group.hash),
            ]
        );
        assert_eq!(event.children.len(), 2);
        assert_eq!(event.children[0].lines, ["UID:alarm", "X-SYNCED:nested"]);
        assert_eq!(event.children[0].children[0].lines, ["X-A:1"]);
    }

    #[test]
    fn master_first_then_sorted_overrides_across_calendars() {
        let moved = |id: &str| event(&format!("UID:1\nRECURRENCE-ID:{id}\nSUMMARY:{id}"));
        let text = calendar(&(moved("20240103") + &event("UID:1\nSUMMARY:master")))
            + &calendar(&(moved("20240102") + &event("UID:2\nSUMMARY:other")));
        let groups = groups(&text);
        assert_eq!(groups.len(), 2);
        assert_eq!(summaries(&groups["1"]), ["master", "20240102", "20240103"]);
        for event in body_events(&groups["1"]) {
            assert_eq!(event.value(SYNCED_PROPERTY), Some("TRUE"));
            assert_eq!(event.value(HASH_PROPERTY), Some(&*groups["1"].hash));
        }
    }

    #[test]
    fn last_duplicate_wins() {
        let group = group(
            &[
                "UID:1\nSUMMARY:old master",
                "UID:1\nRECURRENCE-ID;TZID=A:20240101T100000\nSUMMARY:old override",
                "UID:1\nSUMMARY:new master",
                "UID:1\nRECURRENCE-ID;TZID=\"A\":20240101T100000\nSUMMARY:new override",
                "UID:1\nRECURRENCE-ID;TZID=B:20240101T100000\nSUMMARY:other zone",
            ]
            .map(event)
            .concat(),
        );
        assert_eq!(
            summaries(&group),
            ["new master", "new override", "other zone"]
        );
    }

    #[test]
    fn keeps_override_without_master() {
        let group = group(&event("UID:1\nRECURRENCE-ID:20240101\nSUMMARY:x"));
        assert_eq!(summaries(&group), ["x"]);
    }

    #[test]
    fn skips_events_without_uid() {
        let text = calendar(
            &(event("SUMMARY:x")
                + &event("UID:")
                + &event("BEGIN:VALARM\nUID:a\nEND:VALARM")
                + "BEGIN:VTODO\nUID:todo\nEND:VTODO\n"),
        );
        assert!(groups(&text).is_empty());
    }

    #[test]
    fn colliding_keys_are_not_mixed() {
        let dash = event("UID:a-b\nSUMMARY:dash");
        let slash = event("UID:a/b\nRECURRENCE-ID:20240101\nSUMMARY:slash");
        let first = groups(&calendar(&format!("{dash}{slash}")));
        let second = groups(&calendar(&format!("{slash}{dash}")));
        assert_eq!(first, second);
        assert_eq!(first.len(), 1);
        assert_eq!(summaries(&first["a-b"]).len(), 1);
    }

    #[test]
    fn tells_the_server_not_to_send_invitations() {
        let group = group(&event(
            "UID:1\nORGANIZER:mailto:o@example.com\n\
             attendee;CN=\"Doe; J: Dr.\";schedule-agent=SERVER;X=1:mailto:a@example.com\n\
             ATTENDEE;SCHEDULE-AGENT=\"NONE\":mailto:b@example.com\n\
             ATTENDEE;CN=\"broken:mailto:c@example.com\n\
             X-ATTENDEE:same\n\
             BEGIN:VALARM\nATTENDEE:mailto:d@example.com\nEND:VALARM",
        ));
        let event = &body_events(&group)[0];
        assert_eq!(
            event.lines[1..6],
            [
                "ORGANIZER;SCHEDULE-AGENT=CLIENT:mailto:o@example.com",
                "attendee;SCHEDULE-AGENT=CLIENT;CN=\"Doe; J: Dr.\";X=1:mailto:a@example.com",
                "ATTENDEE;SCHEDULE-AGENT=CLIENT:mailto:b@example.com",
                "ATTENDEE;SCHEDULE-AGENT=CLIENT;CN=\"broken:mailto:c@example.com",
                "X-ATTENDEE:same",
            ]
        );
        assert_eq!(
            event.children[0].lines,
            ["ATTENDEE;SCHEDULE-AGENT=CLIENT:mailto:d@example.com"]
        );
    }

    #[test]
    fn includes_exactly_the_referenced_timezones() {
        let zones = ["Unused", "Start", "Ex", "R", "Rec", "Alarm", "Start"]
            .map(|tzid| zone(tzid, "+0100"))
            .concat();
        let events = event(
            "UID:1\nDTSTART;TZID=Start:1\nDTEND;TZID=Start:2\nEXDATE;VALUE=DATE-TIME;TZID=\"Ex\":1\n\
             RDATE;tzid=R:1\nX-A;TZID=Undefined:1\nDESCRIPTION:;TZID=Unused:\n\
             BEGIN:VALARM\nTRIGGER;TZID=Alarm:1\nEND:VALARM",
        ) + &event("UID:1\nRECURRENCE-ID;TZID=Rec:1");
        for text in [
            calendar(&format!("{zones}{events}")),
            calendar(&format!("{events}{zones}")),
            calendar(&events) + &calendar(&zones),
        ] {
            assert_eq!(
                tzids(&groups(&text)["1"]),
                ["Alarm", "Ex", "R", "Rec", "Start"]
            );
        }
    }

    #[test]
    fn matches_quoted_and_escaped_tzids() {
        let zone = zone("(UTC+01:00) Amsterdam\\, Berlin", "+0100");
        for tzid in [
            "\"(UTC+01:00) Amsterdam, Berlin\"",
            "\"(UTC+01:00) Amsterdam\\, Berlin\"",
        ] {
            let group = group(&(zone.clone() + &event(&format!("UID:1\nDTSTART;TZID={tzid}:1"))));
            assert_eq!(tzids(&group), ["(UTC+01:00) Amsterdam\\, Berlin"]);
        }
    }

    #[test]
    fn prefers_the_timezone_of_the_events_own_calendar() {
        let event = |uid| event(&format!("UID:{uid}\nDTSTART;TZID=Custom:1"));
        let text = calendar(&(zone("Custom", "+0100") + &event("1")))
            + &calendar(&(zone("Custom", "+0200") + &event("2")));
        let groups = groups(&text);
        for (key, offset) in [("1", "+0100"), ("2", "+0200")] {
            let zone = &body(&groups[key]).children[0];
            assert_eq!(zone.children[0].value("TZOFFSETTO"), Some(offset));
            assert_eq!(tzids(&groups[key]), ["Custom"]);
        }
    }

    #[test]
    fn grouped_attendees_are_not_invited_either() {
        let group = group(&event("UID:1\nITEM1.ATTENDEE;CN=A:mailto:a@example.com"));
        assert!(
            group
                .body()
                .contains("ITEM1.ATTENDEE;SCHEDULE-AGENT=CLIENT;CN=A:mailto:")
        );
    }

    const MASTER: &str = "UID:1\nDTSTAMP:20240101T000000Z\nDTSTART;TZID=A:1\nCOMMENT:a\nCOMMENT:b\n\
                          BEGIN:VALARM\nACTION:DISPLAY\nTRIGGER:-PT5M\nEND:VALARM";
    const OVERRIDE: &str = "UID:1\nRECURRENCE-ID:20240102\nSUMMARY:moved";

    #[test]
    fn hash_ignores_irrelevant_differences() {
        let zone = zone("A", "+0100");
        let expected = group(&(zone.clone() + &event(MASTER) + &event(OVERRIDE))).hash;
        let reordered = "BEGIN:VALARM\nTRIGGER:-PT5M\nACTION:DISPLAY\nEND:VALARM\nCOMMENT:b\n\
                         DTSTART;TZI\n D=A:1\nDTSTAMP:20250101T000000Z\nCOMMENT:a\nUID:1\nX-SYNCED:x";
        let text = calendar(&(event(OVERRIDE) + &event("UID:2") + &event(reordered) + &zone));
        assert_eq!(groups(&text)["1"].hash, expected);
        assert_eq!(groups(&text.replace('\n', "\r\n"))["1"].hash, expected);
    }

    /// If this fails, every event of every user is uploaded again after the update.
    #[test]
    fn hash_is_stable_between_releases() {
        assert_eq!(
            group(&event("UID:1\nSUMMARY:x")).hash,
            "5c3c371ab459412e1b6536bfdad2b136d1789603cb2e07e2e173cd2eea3e3eb2"
        );
    }

    #[test]
    fn hash_detects_every_other_change() {
        let zone_a = zone("A", "+0100");
        let content = |master: &str| zone_a.clone() + &event(master) + &event(OVERRIDE);
        let base = content(MASTER);
        let variants = [
            base.clone(),
            content(&MASTER.replace("COMMENT:a", "COMMENT:A")),
            content(&MASTER.replace("COMMENT:a\n", "")),
            content(&MASTER.replace("COMMENT:a\nCOMMENT:b", "COMMENT:aCOMMENT:b")),
            content(&MASTER.replace("COMMENT:a", "COMMENT:a\nCOMMENT:a")),
            content(&MASTER.replace("-PT5M", "-PT6M")),
            content(&format!("{MASTER}\nBEGIN:VALARM\nEND:VALARM")),
            content(&format!("{MASTER}\nLAST-MODIFIED:1")),
            base.replace("+0100", "+0200"),
            base.replace("moved", "moved again"),
            zone_a.clone() + &event(MASTER),
            event(MASTER) + &event(OVERRIDE),
            base.clone() + &event("UID:1\nRECURRENCE-ID:20240103"),
        ];
        let mut hashes: BTreeSet<_> = variants.iter().map(|text| group(text).hash).collect();
        for feed_id in ["work", "home"] {
            let calendars = parse(&calendar(&base)).unwrap();
            hashes.insert(source_groups(&calendars, Some(feed_id))["1"].hash.clone());
        }
        assert_eq!(hashes.len(), variants.len() + 2);
    }

    #[test]
    fn last_modified_is_sorted() {
        let content = event("UID:1\nLAST-MODIFIED:20240103T000000Z")
            + &event("UID:1\nRECURRENCE-ID:1\nLAST-MODIFIED:20240102T000000Z")
            + &event("UID:1\nRECURRENCE-ID:2");
        assert_eq!(
            group(&content).last_modified,
            ["20240102T000000Z", "20240103T000000Z"]
        );
    }

    #[test]
    fn uploaded_groups_are_recognized_on_the_server() {
        let content = event("UID:a/b\nLAST-MODIFIED:2")
            + &event("UID:a/b\nRECURRENCE-ID:1\nLAST-MODIFIED:1")
            + &event("UID:c@d");
        let calendars = parse(&calendar(&content)).unwrap();
        for feed_id in [None, Some("work"), Some("a\\nb, c; d: \"e\" ü")] {
            let source = source_groups(&calendars, feed_id);
            let export: String = source.values().map(SourceGroup::body).collect();
            let server = server_groups(&parse(&export).unwrap());
            assert!(server.keys().eq(source.keys()));
            for (key, group) in source {
                assert_eq!(
                    server[&key],
                    ServerGroup {
                        synced: true,
                        feed_id: feed_id.map(str::to_string),
                        hash: Some(group.hash),
                        last_modified: group.last_modified,
                    }
                );
            }
        }
    }

    #[test]
    fn server_group_of_the_user_is_not_synced() {
        let text = calendar(&event("UID:1\nSUMMARY:mine"));
        assert_eq!(
            server_groups(&parse(&text).unwrap())["1"],
            ServerGroup::default()
        );
    }

    #[test]
    fn server_hash_requires_all_events_to_agree() {
        let hashed = |id: &str, hash: &str| {
            event(&format!(
                "UID:1\nRECURRENCE-ID:{id}\nX-SYNCED:TRUE\nX-NC-ICS-SYNC-HASH:{hash}"
            ))
        };
        for second in [hashed("2", "b"), event("UID:1\nRECURRENCE-ID:2")] {
            let text = calendar(&(hashed("1", "a") + &second));
            let group = &server_groups(&parse(&text).unwrap())["1"];
            assert!(group.synced);
            assert_eq!(group.hash, None);
        }
    }

    #[test]
    fn copies_and_impossible_keys_are_not_synced() {
        let synced = |uid: &str, extra: &str| {
            let text = format!(
                "BEGIN:VCALENDAR\nBEGIN:VEVENT\nUID:{uid}\nX-SYNCED:TRUE\n{extra}END:VEVENT\nEND:VCALENDAR\n"
            );
            server_groups(&crate::ical::parse(&text).unwrap())[uid].synced
        };
        assert!(synced("a%40b", ""));
        assert!(synced("a%40b", "X-NC-ICS-SYNC-KEY:a%40b\n"));
        assert!(!synced("copy", "X-NC-ICS-SYNC-KEY:a%40b\n"));
        assert!(!synced("../other/event", ""));
        assert!(!synced("..%2fother", ""));
        assert!(!synced("a?b", ""));
        assert!(!synced("%64entist", ""));
        assert!(!synced("a%2cb", ""));
        assert!(!synced("a%zz", ""));
    }
}
