use zess_git::{
    CommitFileStatus, FileStatus, GitPath, LineStats, StagingStatus, TrackedChange,
    WorktreeEntryStatus,
};
use zess_ui::{DisplayCell, DisplayRow, MATCH_STYLE, Span, tree_disclosure};

use crate::project_match_ranges;

use super::{DirectoryId, FileMatches, ItemPath, LineCountState, NodeId, Tree, TreeFile, ViewMode};

pub fn line_stats_cells(stats: LineStats) -> Vec<DisplayCell> {
    [
        (format!("+{}", stats.additions), "git.added"),
        (format!("-{}", stats.deletions), "git.deleted"),
    ]
    .into_iter()
    .map(|(text, style)| DisplayCell {
        spans: vec![Span {
            base_style: None,
            text,
            style: style.into(),
        }],
    })
    .collect()
}

impl TreeFile<'_> {
    pub fn status_prefix(&self, sidebar: bool) -> Vec<Span> {
        use TrackedChange::{Modified, Unmodified};

        let mut spans = match self {
            Self::Changed(entry) if entry.status == WorktreeEntryStatus::Untracked && !sidebar => {
                vec![Span {
                    base_style: None,
                    text: "  ".into(),
                    style: String::new(),
                }]
            }
            Self::Changed(entry) | Self::Recreated { staged: entry, .. } => {
                let conflict = matches!(entry.status, WorktreeEntryStatus::Unmerged(_));
                let (index, worktree) = match (sidebar, entry.status) {
                    (true, WorktreeEntryStatus::Untracked) => (" ", "?"),
                    (
                        false,
                        WorktreeEntryStatus::Tracked {
                            index: Modified,
                            worktree: Unmodified,
                        },
                    ) => ("✓", " "),
                    (
                        false,
                        WorktreeEntryStatus::Tracked {
                            index: Unmodified,
                            worktree: Modified,
                        },
                    ) => (" ", " "),
                    _ => self
                        .status_codes()
                        .expect("a worktree file has Git status codes"),
                };
                [(index, "git.added"), (worktree, "git.deleted")]
                    .into_iter()
                    .map(|(text, style)| Span {
                        base_style: None,
                        text: text.into(),
                        style: if conflict { "error" } else { style }.into(),
                    })
                    .collect()
            }
            Self::Committed(file) => vec![Span {
                base_style: None,
                text: file.status.to_string(),
                style: self.style().into(),
            }],
        };
        spans.push(Span {
            base_style: None,
            text: " ".into(),
            style: String::new(),
        });
        spans
    }

    pub fn style(&self) -> &str {
        match self {
            Self::Changed(entry) if entry.staging_status() == StagingStatus::Conflict => "error",
            Self::Changed(entry) => match entry.file_status() {
                FileStatus::Added => "git.added",
                FileStatus::Modified => "modified",
                FileStatus::Deleted => "git.deleted",
            },
            Self::Recreated { .. } => "modified",
            Self::Committed(file) => match file.status {
                CommitFileStatus::Added => "git.added",
                CommitFileStatus::Deleted => "git.deleted",
                _ => "modified",
            },
        }
    }
}

pub(super) fn rows(
    tree: &Tree,
    files: &[DisplayRow],
    expanded: impl Fn(&DirectoryId) -> bool,
) -> Vec<DisplayRow> {
    let mut rows = Vec::new();
    append_rows(tree, &tree.roots, files, &expanded, &mut rows);
    rows
}

fn append_rows(
    tree: &Tree,
    nodes: &[NodeId],
    files: &[DisplayRow],
    expanded: &impl Fn(&DirectoryId) -> bool,
    rows: &mut Vec<DisplayRow>,
) {
    for node in nodes {
        match node {
            NodeId::Directory(id) => {
                let is_expanded = expanded(id);
                let path = GitPath::new(&id.0);
                let mut text = String::from(tree_disclosure(is_expanded));
                text.push_str(path.parent_and_name().1);
                rows.push(DisplayRow {
                    id: ItemPath::Directory(&id.0).id(),
                    text,
                    style: "directory".into(),
                    depth: path.depth(),
                    ..DisplayRow::default()
                });
                if is_expanded {
                    append_rows(tree, &tree.directories[id].children, files, expanded, rows);
                }
            }
            NodeId::File(path) => rows.push(files[tree.files[path].match_index].clone()),
        }
    }
}

pub(super) fn file_row(
    file: &TreeFile<'_>,
    matches: &FileMatches,
    mode: ViewMode,
    sidebar: bool,
    counts: LineCountState,
) -> DisplayRow {
    let path = file.path();
    let (name, depth) = match mode {
        ViewMode::Tree => {
            let path = GitPath::new(path);
            (path.parent_and_name().1, path.depth())
        }
        ViewMode::Flat => (path, 0),
    };
    let mut text = String::new();
    file.append_rename(&mut text);
    let rename_end = text.len();
    text.push_str(name);

    let mut prefix = file.status_prefix(sidebar);
    let mut start = 0;
    for span in &mut prefix {
        let end = start + span.text.chars().count();
        if !span.text.trim().is_empty()
            && matches
                .status
                .iter()
                .any(|matched| matched.start < end && start < matched.end)
        {
            span.base_style = Some(std::mem::replace(&mut span.style, MATCH_STYLE.into()));
        }
        start = end;
    }
    let cells = if sidebar {
        Vec::new()
    } else {
        line_count_cells(file, counts)
    };
    let basename_start = path.len() - name.len();
    let matches = matches
        .rename
        .iter()
        .cloned()
        .chain(project_match_ranges(
            &matches.path,
            basename_start..path.len(),
            rename_end,
        ))
        .collect();
    DisplayRow {
        id: ItemPath::File(path).id(),
        text,
        prefix,
        cells,
        style: file.style().into(),
        depth,
        matches,
    }
}

pub(super) fn line_count_cells(file: &TreeFile<'_>, counts: LineCountState) -> Vec<DisplayCell> {
    if let Some(stats) = file.line_stats() {
        return line_stats_cells(stats);
    }
    let (count, text) = match counts {
        LineCountState::Loading => (2, "  "),
        LineCountState::Ready => (1, "uncounted"),
        LineCountState::Failed => (1, "count failed"),
    };
    vec![
        DisplayCell {
            spans: vec![Span {
                base_style: None,
                text: text.into(),
                style: "comment".into(),
            }],
        };
        count
    ]
}
