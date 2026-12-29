use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};

use crate::resource::ReferenceLocation;

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ReferencePages {
    pub locations: Vec<ReferenceLocation>,
    /// Document versions used by the original coordinates, independent of tracked excerpts.
    #[serde(deserialize_with = "super::deserialize_id_map")]
    pub versions: BTreeMap<u64, u64>,
    /// Offsets into the original server response. Page sizes depend on document sizes.
    pub previous: Vec<usize>,
    pub start: usize,
    pub next: Option<usize>,
}

impl ReferencePages {
    pub fn title(&self) -> String {
        if self.previous.is_empty() && self.next.is_none() {
            return "References".into();
        }
        let mut title = format!("References · Page {}", self.previous.len() + 1);
        if !self.previous.is_empty() {
            title.push_str(" · Previous page");
        }
        if self.next.is_some() {
            title.push_str(" · Next page");
        }
        title
    }
}
