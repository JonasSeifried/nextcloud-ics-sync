//! Minimal lossless iCalendar model. See docs/design.md, rule 1.

use anyhow::Result;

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
pub fn parse(_text: &str) -> Result<Vec<Component>> {
    todo!()
}

impl Component {
    /// Raw (still escaped) value of the first property with this name, ignoring case and parameters.
    pub fn value(&self, _name: &str) -> Option<&str> {
        todo!()
    }

    /// Folded CRLF text, BEGIN to END.
    pub fn serialize(&self) -> String {
        todo!()
    }
}
