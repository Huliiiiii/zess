use serde::{Deserialize, Serialize};

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PositionEncoding {
    Utf8,
    Utf16,
    Utf32,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReferenceLocation {
    pub path: std::path::PathBuf,
    pub start: (u32, u32),
    pub end: (u32, u32),
    pub encoding: PositionEncoding,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ResultLocations {
    Search {
        pattern: String,
        start: Option<crate::SearchCursor>,
    },
    References(Vec<ReferenceLocation>),
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ResultCursor {
    Search {
        next: Option<crate::SearchCursor>,
        matches: Vec<crate::SearchMatch>,
    },
    References(usize),
}
