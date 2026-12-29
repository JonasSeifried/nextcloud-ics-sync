//! Minimal lossless iCalendar model. See docs/design.md, rule 1.

use anyhow::{Context, Result, bail, ensure};

const MAX_LINE_OCTETS: usize = 75;
const MAX_DEPTH: usize = 32;
const BOM: char = '\u{feff}';

/// A component such as VCALENDAR, VEVENT, VTIMEZONE or VALARM.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Component {
    /// Upper-case name.
    pub name: String,
    /// Unfolded property lines, verbatim and in order.
    pub lines: Vec<String>,
    pub children: Vec<Component>,
}

/// Parses all `VCALENDAR` blocks of a document.
pub fn parse(text: &str) -> Result<Vec<Component>> {
    parse_bytes(text.as_bytes())
}

/// Like [`parse`], but also accepts lines that were folded inside a multi-byte UTF-8 character.
/// Such a document is not valid UTF-8 until it has been unfolded.
pub fn parse_bytes(bytes: &[u8]) -> Result<Vec<Component>> {
    let mut calendars = Vec::new();
    let mut open: Vec<Component> = Vec::new();

    for (number, bytes) in unfold(bytes) {
        let mut line = String::from_utf8(bytes)
            .ok()
            .with_context(|| format!("Invalid UTF-8 in iCalendar data at line {number}"))?;
        if open.is_empty() {
            line = line.trim_start_matches(BOM).to_string();
        }
        if line.trim().is_empty() {
            continue;
        }

        let property = Property::parse(&line);
        if property.name.eq_ignore_ascii_case("BEGIN") {
            let name = property.value.trim().to_ascii_uppercase();
            ensure!(
                !name.is_empty(),
                "BEGIN without a component name at line {number}"
            );
            ensure!(
                !open.is_empty() || name == "VCALENDAR",
                "Not a valid iCalendar document: component outside of VCALENDAR at line {number}"
            );
            ensure!(
                open.len() < MAX_DEPTH,
                "iCalendar components are nested too deeply at line {number}"
            );
            open.push(Component {
                name,
                lines: Vec::new(),
                children: Vec::new(),
            });
        } else if property.name.eq_ignore_ascii_case("END") {
            let name = property.value.trim().to_ascii_uppercase();
            let Some(component) = open.pop() else {
                bail!("END without BEGIN at line {number}");
            };
            ensure!(
                component.name == name,
                "END does not match BEGIN:{} at line {number}",
                printable_name(&component.name)
            );
            match open.last_mut() {
                Some(parent) => parent.children.push(component),
                None => calendars.push(component),
            }
        } else if let Some(component) = open.last_mut() {
            component.lines.push(line);
        } else {
            bail!("Not a valid iCalendar document: unexpected content at line {number}");
        }
    }

    if let Some(component) = open.last() {
        bail!(
            "iCalendar data is truncated: {} is not closed",
            printable_name(&component.name)
        );
    }
    ensure!(
        !calendars.is_empty(),
        "Not a valid iCalendar document: no VCALENDAR found"
    );
    Ok(calendars)
}

impl Component {
    /// Raw (still escaped) value of the first property with this name, ignoring case and parameters.
    pub fn value(&self, name: &str) -> Option<&str> {
        self.property(name).map(|property| property.value)
    }

    pub(crate) fn property(&self, name: &str) -> Option<Property<'_>> {
        self.properties().find(|property| property.is(name))
    }

    pub(crate) fn properties(&self) -> impl Iterator<Item = Property<'_>> {
        self.lines.iter().map(|line| Property::parse(line))
    }

    /// Folded CRLF text, BEGIN to END.
    pub fn serialize(&self) -> String {
        let mut out = String::new();
        self.write(&mut out);
        out
    }

    fn write(&self, out: &mut String) {
        write_folded(out, &format!("BEGIN:{}", self.name));
        for line in &self.lines {
            write_folded(out, line);
        }
        for child in &self.children {
            child.write(out);
        }
        write_folded(out, &format!("END:{}", self.name));
    }
}

/// A content line split into its parts, all verbatim.
#[derive(Debug, PartialEq, Eq)]
pub(crate) struct Property<'a> {
    pub name: &'a str,
    /// `KEY=value` parts, quotes included.
    pub params: Vec<&'a str>,
    pub value: &'a str,
}

impl<'a> Property<'a> {
    pub fn parse(line: &'a str) -> Self {
        // An unbalanced quote would hide every colon, so fall back to the first one.
        let colon = find_unquoted(line, ':').or_else(|| line.find(':'));
        let (mut head, value) = match colon {
            Some(index) => (&line[..index], &line[index + 1..]),
            None => (line, ""),
        };

        let mut parts = Vec::new();
        while let Some(index) = find_unquoted(head, ';') {
            parts.push(&head[..index]);
            head = &head[index + 1..];
        }
        parts.push(head);
        let name = parts.remove(0);
        Self {
            name,
            params: parts,
            value,
        }
    }

    /// Compares the name without a group prefix, as in `ITEM1.ATTENDEE`: Nextcloud ignores it too.
    pub fn is(&self, name: &str) -> bool {
        let own = self.name.rsplit('.').next().unwrap_or_default();
        own.eq_ignore_ascii_case(name)
    }

    /// Unquoted value of a parameter.
    pub fn param(&self, key: &str) -> Option<&'a str> {
        self.params
            .iter()
            .filter_map(|param| param.split_once('='))
            .find(|(k, _)| k.trim().eq_ignore_ascii_case(key))
            .map(|(_, value)| value.trim().trim_matches('"'))
    }
}

fn find_unquoted(text: &str, wanted: char) -> Option<usize> {
    let mut quoted = false;
    for (index, c) in text.char_indices() {
        if c == '"' {
            quoted = !quoted;
        } else if c == wanted && !quoted {
            return Some(index);
        }
    }
    None
}

/// Joins folded lines and drops empty ones. Each line comes with the number of its first physical line.
fn unfold(bytes: &[u8]) -> Vec<(usize, Vec<u8>)> {
    let mut lines: Vec<(usize, Vec<u8>)> = Vec::new();
    for (index, mut line) in bytes.split(|&b| b == b'\n').enumerate() {
        while let Some(stripped) = line.strip_suffix(b"\r") {
            line = stripped;
        }
        match (line, lines.last_mut()) {
            ([], _) => {}
            ([b' ' | b'\t', rest @ ..], Some((_, previous))) => previous.extend_from_slice(rest),
            _ => lines.push((index + 1, line.to_vec())),
        }
    }
    lines
}

fn write_folded(out: &mut String, line: &str) {
    let mut rest = line;
    let mut limit = MAX_LINE_OCTETS;
    while rest.len() > limit {
        let mut end = limit;
        while !rest.is_char_boundary(end) {
            end -= 1;
        }
        out.push_str(&rest[..end]);
        out.push_str("\r\n ");
        rest = &rest[end..];
        // The leading space counts as well.
        limit = MAX_LINE_OCTETS - 1;
    }
    out.push_str(rest);
    out.push_str("\r\n");
}

/// Keeps feed content out of error messages.
fn printable_name(name: &str) -> &str {
    let is_plain = name.len() <= 20 && name.chars().all(|c| c.is_ascii_alphanumeric() || c == '-');
    if is_plain {
        name
    } else {
        "(unknown component)"
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn component(name: &str, lines: &[&str], children: Vec<Component>) -> Component {
        Component {
            name: name.to_string(),
            lines: lines.iter().map(|line| line.to_string()).collect(),
            children,
        }
    }

    fn error(text: &str) -> String {
        format!("{:#}", parse(text).unwrap_err())
    }

    /// Lines of the only calendar in `text`.
    fn lines(text: &str) -> Vec<String> {
        let mut calendars = parse(text).unwrap();
        assert_eq!(calendars.len(), 1);
        calendars.remove(0).lines
    }

    #[test]
    fn parses_nested_components_verbatim() {
        let text = "BEGIN:VCALENDAR\r\nVERSION:2.0\r\nBEGIN:VEVENT\r\nUID:1\r\nCOMMENT:a\\, b\r\n\
                    comment;X=\"y\":\r\nBEGIN:VALARM\r\nACTION:DISPLAY\r\nEND:VALARM\r\n\
                    SUMMARY: trailing \r\nEND:VEVENT\r\nEND:VCALENDAR\r\n";
        let alarm = component("VALARM", &["ACTION:DISPLAY"], vec![]);
        let event = component(
            "VEVENT",
            &[
                "UID:1",
                "COMMENT:a\\, b",
                "comment;X=\"y\":",
                "SUMMARY: trailing ",
            ],
            vec![alarm],
        );
        assert_eq!(
            parse(text).unwrap(),
            [component("VCALENDAR", &["VERSION:2.0"], vec![event])]
        );
    }

    #[test]
    fn accepts_lf_missing_final_newline_and_mixed_case() {
        let calendars =
            parse("begin:vcalendar\nBegin:vEvent\nuid:1\nend:VEVENT\nEND:VCalendar").unwrap();
        assert_eq!(
            calendars,
            [component(
                "VCALENDAR",
                &[],
                vec![component("VEVENT", &["uid:1"], vec![])]
            )]
        );
    }

    #[test]
    fn unfolds_spaces_and_tabs() {
        assert_eq!(
            lines(
                "BEGIN:VCALENDAR\r\nX-A:one\r\n  two\r\n\tthree\n four\r\nEND:VCALEN\r\n DAR\r\n"
            ),
            ["X-A:one twothreefour"]
        );
    }

    #[test]
    fn keeps_whitespace_of_blank_continuation_lines() {
        assert_eq!(
            lines("BEGIN:VCALENDAR\nX-A:one\n  \n two\nEND:VCALENDAR\n"),
            ["X-A:one two"]
        );
    }

    #[test]
    fn unfolds_inside_a_multi_byte_character() {
        let mut bytes = b"BEGIN:VCALENDAR\r\nX-A:".to_vec();
        for byte in "ü🎄".bytes() {
            bytes.push(byte);
            bytes.extend_from_slice(b"\r\n ");
        }
        bytes.extend_from_slice(b"!\r\nEND:VCALENDAR\r\n");
        assert!(std::str::from_utf8(&bytes).is_err());
        assert_eq!(parse_bytes(&bytes).unwrap()[0].lines, ["X-A:ü🎄!"]);
    }

    #[test]
    fn rejects_invalid_utf8() {
        let error = parse_bytes(b"BEGIN:VCALENDAR\nX-A:secret\xff\nEND:VCALENDAR").unwrap_err();
        let error = format!("{error:?}");
        assert!(error.contains("line 2"), "{error}");
        assert!(!error.contains("secret"), "{error}");
    }

    #[test]
    fn ignores_bom_and_blank_lines() {
        let text = "\u{feff}BEGIN:VCALENDAR\n\nX-A:1\n\r\nEND:VCALENDAR\n   \n\n\
                    \u{feff}\n\u{feff}BEGIN:VCALENDAR\nX-A:\u{feff}2\nEND:VCALENDAR\n\n \n";
        assert_eq!(
            parse(text).unwrap(),
            [
                component("VCALENDAR", &["X-A:1"], vec![]),
                component("VCALENDAR", &["X-A:\u{feff}2"], vec![])
            ]
        );
    }

    #[test]
    fn every_truncation_is_an_error() {
        let text = "BEGIN:VCALENDAR\r\nBEGIN:VEVENT\r\nUID:1\r\nEND:VEVENT\r\nEND:VCALENDAR";
        assert!(parse(text).is_ok());
        for end in 0..text.len() {
            assert!(parse(&text[..end]).is_err(), "cut at {end}");
        }
    }

    #[test]
    fn rejects_truncated_first_calendar() {
        assert!(parse("BEGIN:VCALENDAR\nBEGIN:VCALENDAR\nEND:VCALENDAR").is_err());
    }

    #[test]
    fn rejects_unbalanced_components() {
        let message = error("BEGIN:VCALENDAR\nBEGIN:VEVENT\nEND:VCALENDAR\n");
        assert!(message.contains("VEVENT") && message.contains("line 3"));
        assert!(error("BEGIN:VCALENDAR\nEND:VCALENDAR\nEND:VCALENDAR").contains("line 3"));
        assert!(parse("BEGIN:VCALENDAR\nBEGIN:\nEND:\nEND:VCALENDAR").is_err());
        assert!(parse("BEGIN\nEND").is_err());
    }

    #[test]
    fn rejects_other_documents_without_echoing_them() {
        for text in [
            "",
            "\r\n",
            "<!DOCTYPE html>\n<p>secret</p>",
            "{\"error\":\"secret\"}",
            "BEGIN:VEVENT\nSUMMARY:secret\nEND:VEVENT",
            "BEGIN:VCALENDAR\nEND:VCALENDAR\nsecret",
            "BEGIN:VCALENDAR\nBEGIN:<b>secret</b>\nEND:VCALENDAR",
            "BEGIN:VCALENDAR\nEND:secret",
        ] {
            assert!(!error(text).to_lowercase().contains("secret"), "{text}");
        }
    }

    #[test]
    fn rejects_excessive_nesting() {
        let text = format!("BEGIN:VCALENDAR\n{}", "BEGIN:X\n".repeat(100_000));
        assert!(error(&text).contains("too deeply"));
    }

    #[test]
    fn value_ignores_case_and_parameters() {
        let event = component(
            "VEVENT",
            &[
                "UID-X:no",
                "attendee;CN=\"Doe; Jane: Dr.\";X=1:mailto:a@example.com",
                "ATTENDEE:mailto:second@example.com",
                "SUMMARY:a\\;b \"c",
                "X-EMPTY:",
                "X-BROKEN;CN=\"x:value",
            ],
            vec![component("VALARM", &["UID:alarm"], vec![])],
        );
        assert_eq!(event.value("ATTENDEE"), Some("mailto:a@example.com"));
        assert_eq!(event.value("summary"), Some("a\\;b \"c"));
        assert_eq!(event.value("X-EMPTY"), Some(""));
        assert_eq!(event.value("X-BROKEN"), Some("value"));
        assert_eq!(event.value("UID"), None);
    }

    #[test]
    fn property_splits_parameters_outside_quotes() {
        let property = Property::parse("DTSTART;x=\"a;b:c\";tzid=\"Zone; 1:2\";EMPTY:2024;1:2");
        assert_eq!(
            property,
            Property {
                name: "DTSTART",
                params: vec!["x=\"a;b:c\"", "tzid=\"Zone; 1:2\"", "EMPTY"],
                value: "2024;1:2",
            }
        );
        assert_eq!(property.param("TZID"), Some("Zone; 1:2"));
        assert_eq!(property.param("EMPTY"), None);
    }

    #[test]
    fn serializes_with_crlf() {
        let text = "BEGIN:VCALENDAR\r\nVERSION:2.0\r\nBEGIN:VEVENT\r\nUID:1\r\nEND:VEVENT\r\nEND:VCALENDAR\r\n";
        assert_eq!(parse(text).unwrap()[0].serialize(), text);
    }

    #[test]
    fn folds_at_75_octets() {
        let fits = "X".repeat(75);
        let long = "X".repeat(75 + 74 + 1);
        let text = component("VCALENDAR", &[&fits, &long], vec![]).serialize();
        let lengths: Vec<_> = text.split("\r\n").map(str::len).collect();
        assert_eq!(lengths, [15, 75, 75, 75, 2, 13, 0]);
    }

    #[test]
    fn folding_round_trips() {
        for padding in 0..5 {
            let calendar = component(
                "VCALENDAR",
                &[
                    &format!("X-A:{}{}", "x".repeat(padding), "ü🎄 €".repeat(60)),
                    &format!("X-B:{}{}", "x".repeat(padding), " ".repeat(300)),
                ],
                vec![],
            );
            let text = calendar.serialize();
            assert!(text.split("\r\n").all(|line| line.len() <= 75));
            assert_eq!(parse(&text).unwrap(), [calendar]);
        }
    }
}
