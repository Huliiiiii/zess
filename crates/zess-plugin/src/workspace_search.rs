use std::fmt::Write;
use std::ops::Range;

use serde::{Deserialize, Serialize};
use zess_filter::Filter;
use zess_ui::DisplayRow;

pub const RESULT_PAGE_FILES: usize = 32;
/// A larger document may occupy a page on its own.
pub const RESULT_PAGE_BYTES: usize = 8 * 1024 * 1024;
pub const RESULT_PAGE_RANGES: usize = 1000;

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SearchCursor {
    pub path: String,
    pub line: usize,
    /// Zero-based character column when a page ended within a matching line.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub column: Option<usize>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct SearchMatch {
    pub path: String,
    pub line: usize,
    /// Half-open character ranges in the original line, before snippet truncation.
    pub ranges: Vec<Range<usize>>,
    pub text: String,
}

impl SearchMatch {
    pub fn id(&self) -> String {
        match self.ranges.first() {
            Some(range) if range.start != 0 => {
                format!("{}:{}@{}", self.path, self.line, range.start)
            }
            _ => format!("{}:{}", self.path, self.line),
        }
    }

    pub fn row(&self, filter: &Filter) -> Option<DisplayRow> {
        let text = format!(
            "{}:{}  {}",
            self.path.escape_debug(),
            self.line + 1,
            self.text
        );
        filter.is_match(&text).then(|| DisplayRow {
            id: self.id(),
            text,
            ..DisplayRow::default()
        })
    }
}

#[derive(Clone, Serialize, Deserialize)]
pub struct SearchPage {
    pub start: Option<SearchCursor>,
    pub matches: Vec<SearchMatch>,
    pub next: Option<SearchCursor>,
}

impl SearchPage {
    pub fn append_header(&self, header: &mut String, pattern: &str, page_index: usize) {
        let paginated = page_index > 0 || self.next.is_some();
        if paginated {
            write!(
                header,
                "Page {} · {} matches",
                page_index + 1,
                self.matches
                    .iter()
                    .map(|found| found.ranges.len())
                    .sum::<usize>()
            )
            .expect("search page and match counts should format into a String");
            if page_index > 0 {
                header.push_str(" · Previous page");
            }
            if self.next.is_some() {
                header.push_str(" · Next page");
            }
            header.push_str(" · ");
        }
        header.push_str("workspace search:");
        header.push_str(pattern);
        if !paginated && self.matches.is_empty() {
            header.push_str(" · No matches");
        }
    }
}

#[derive(Clone, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SearchPageUpdate {
    Loading,
    Ready(SearchPage),
    Failed(String),
}
