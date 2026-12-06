use std::{
    collections::{BTreeMap, BTreeSet},
    ops::Range,
};

use super::PathFilter;
use serde::{Deserialize, Serialize};
use zess_git::{FileStatus, GitEntry, GitPath, GitStatusRevision, StagingStatus};
use zess_ui::{DisplayCell, DisplayRow, Span, tree_disclosure};

use super::{FileTreeListing, project_match_ranges};

#[cfg(test)]
mod tests;

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct WorkspaceFileEntry {
    pub path: String,
    pub name: String,
    pub directory: bool,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case", tag = "kind")]
pub enum FileEdit {
    Create { directory: bool },
    Rename { destination: String },
    Delete,
}

#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FileBadge {
    Added,
    Modified,
    Deleted,
    Untracked,
    Conflict,
}

impl FileBadge {
    pub fn decorate(self, row: &mut DisplayRow) {
        let (text, style) = match self {
            Self::Added => ("A", "git.added"),
            Self::Modified => ("M", "modified"),
            Self::Deleted => ("D", "git.deleted"),
            Self::Conflict => ("!", "error"),
            Self::Untracked => ("", "git.added"),
        };
        row.style = style.into();
        if !text.is_empty() {
            row.cells.push(DisplayCell {
                spans: vec![Span {
                    base_style: None,
                    text: text.into(),
                    style: style.into(),
                }],
            });
        }
    }
}

#[derive(Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct FileBadges {
    files: BTreeMap<String, FileBadge>,
    directories: BTreeMap<String, FileBadge>,
}

impl FileBadges {
    pub fn from_worktree(entries: &[GitEntry]) -> Self {
        let mut badges = Self::default();
        for entry in entries {
            badges.insert(
                &entry.path,
                entry.original_path.as_deref(),
                entry.file_status(),
                entry.staging_status(),
            );
        }
        badges
    }

    pub const fn is_empty(&self) -> bool {
        self.files.is_empty() && self.directories.is_empty()
    }

    pub fn insert(
        &mut self,
        path: &str,
        original_path: Option<&str>,
        status: FileStatus,
        staging: StagingStatus,
    ) {
        for path in [Some(path), original_path].into_iter().flatten() {
            let mut path = GitPath::new(path);
            while let (Some(parent), _) = path.parent_and_name() {
                let badge = self
                    .directories
                    .entry(parent.as_str().into())
                    .or_insert(FileBadge::Modified);
                if staging == StagingStatus::Conflict {
                    *badge = FileBadge::Conflict;
                }
                path = parent;
            }
        }
        let badge = match staging {
            StagingStatus::Conflict => FileBadge::Conflict,
            StagingStatus::Untracked => FileBadge::Untracked,
            StagingStatus::Unmodified | StagingStatus::Ignored => return,
            StagingStatus::Staged | StagingStatus::Unstaged | StagingStatus::Both => match status {
                FileStatus::Added => FileBadge::Added,
                FileStatus::Modified => FileBadge::Modified,
                FileStatus::Deleted => FileBadge::Deleted,
            },
        };
        self.files.insert(path.into(), badge);
    }

    pub fn get(&self, path: &str, directory: bool) -> Option<FileBadge> {
        let badges = if directory {
            &self.directories
        } else {
            &self.files
        };
        badges.get(path).copied()
    }
}

#[derive(Clone, Default, Serialize, Deserialize)]
pub struct WorkspaceFileTree {
    pub expanded: BTreeSet<String>,
    pub show_ignored: bool,
    pub directories: BTreeMap<String, FileTreeListing>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub entries: BTreeMap<String, Vec<WorkspaceFileEntry>>,
    pub pending: Vec<(String, FileEdit)>,
    pub badges: Option<FileBadges>,
    pub git_scan: Option<GitStatusRevision>,
}

/// Appends a file label and projects match ranges from the row ID into its text.
pub fn write_workspace_file_row(
    row: &mut DisplayRow,
    name: &str,
    directory: bool,
    expanded: bool,
    path_matches: &[Range<usize>],
    edit: Option<&FileEdit>,
) {
    let prefix = if directory {
        tree_disclosure(expanded)
    } else {
        "  "
    };
    let text = &mut row.text;
    let path = &row.id;
    text.push_str(prefix);
    let mut append_path = |text: &mut String, visible_path: &str| {
        let path_offset = text.len();
        text.push_str(visible_path);
        let source = path.len() - visible_path.len()..path.len();
        row.matches = project_match_ranges(path_matches, source, path_offset).collect();
    };
    let style = match edit {
        Some(FileEdit::Create { .. }) => {
            text.push_str("+ ");
            append_path(text, path);
            text.push_str(" [new, unsaved]");
            "warning"
        }
        Some(FileEdit::Rename { destination }) => {
            append_path(text, path);
            text.push_str(" → ");
            text.push_str(destination);
            "warning"
        }
        Some(FileEdit::Delete) => {
            text.push_str("− ");
            append_path(text, path);
            text.push_str(" [delete]");
            "error"
        }
        None => {
            append_path(text, name);
            if directory { "directory" } else { "" }
        }
    };
    row.style = style.into();
}

pub fn workspace_file_row(
    entry: &WorkspaceFileEntry,
    depth: usize,
    expanded: bool,
    filter: &PathFilter,
    edit: Option<&FileEdit>,
    badge: Option<FileBadge>,
) -> DisplayRow {
    let mut row = DisplayRow {
        id: entry.path.clone(),
        depth,
        ..DisplayRow::default()
    };
    write_workspace_file_row(
        &mut row,
        &entry.name,
        entry.directory,
        expanded,
        &filter.match_ranges(&entry.path),
        edit,
    );
    if edit.is_none()
        && let Some(badge) = badge
    {
        badge.decorate(&mut row);
    }
    row
}
