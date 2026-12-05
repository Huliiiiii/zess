use std::{
    borrow::Borrow,
    cmp::Ordering,
    collections::{BTreeMap, BTreeSet},
};

use anyhow::{Result, bail};
use serde_json::{Value, json};
use zess_filter::{Filter, Query};
use zess_git::{
    CommitFile, CommitFileStatus, DiffSide, DiffTarget, FileStatus, GitEntry, GitPath, LineStats,
    StagingStatus, TrackedChange, WorktreeEntryStatus,
};
use zess_plugin::{ItemSelection, compare_file_paths};
use zess_ui::DisplayRow;

use super::{Event, Page, browser};

#[derive(Clone, Copy, Default, PartialEq)]
pub(super) enum ViewMode {
    #[default]
    Tree,
    Flat,
}

impl ViewMode {
    pub(super) fn toggled(self) -> Self {
        match self {
            Self::Tree => Self::Flat,
            Self::Flat => Self::Tree,
        }
    }

    pub(super) fn as_str(self) -> &'static str {
        match self {
            Self::Tree => "tree",
            Self::Flat => "flat",
        }
    }

    pub(super) fn parse(page: Page, options: &Value) -> Result<Self> {
        match options.get("git-view") {
            None if page == Page::Sidebar => Ok(Self::Flat),
            None => Ok(Self::Tree),
            Some(value) => match value.as_str() {
                Some("tree") => Ok(Self::Tree),
                Some("flat") => Ok(Self::Flat),
                _ => bail!("git-view must be \"tree\" or \"flat\""),
            },
        }
    }
}

pub(super) fn line_stats_cells(stats: LineStats) -> Vec<zess_ui::DisplayCell> {
    [
        (format!("+{}", stats.additions), "git.added"),
        (format!("-{}", stats.deletions), "git.deleted"),
    ]
    .into_iter()
    .map(|(text, style)| zess_ui::DisplayCell {
        spans: vec![zess_ui::Span {
            base_style: None,
            text,
            style: style.into(),
        }],
    })
    .collect()
}

#[derive(Clone, Copy)]
pub(super) enum LineCountState {
    Loading,
    Ready,
    Failed,
}

pub(super) enum TreeFile<'a> {
    Changed(&'a GitEntry),
    Committed(&'a CommitFile),
}

impl TreeFile<'_> {
    pub(super) fn line_stats(&self) -> Option<LineStats> {
        match self {
            Self::Changed(entry) => entry.line_stats,
            Self::Committed(file) => file.line_stats(),
        }
    }

    pub(super) fn path(&self) -> &str {
        match self {
            Self::Changed(entry) => &entry.path,
            Self::Committed(file) => &file.path,
        }
    }

    pub(super) fn original_path(&self) -> Option<&str> {
        match self {
            Self::Changed(entry) => entry.original_path.as_deref(),
            Self::Committed(file) => file.original_path.as_deref(),
        }
    }

    pub(super) fn status_prefix(&self, sidebar: bool) -> Vec<zess_ui::Span> {
        use TrackedChange::{Modified, Unmodified};

        let mut spans = match self {
            Self::Changed(entry) if entry.status == WorktreeEntryStatus::Untracked && !sidebar => {
                vec![zess_ui::Span {
                    base_style: None,
                    text: "  ".into(),
                    style: String::new(),
                }]
            }
            Self::Changed(entry) => {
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
                    (_, status) => status.porcelain_codes(),
                };
                [(index, "git.added"), (worktree, "git.deleted")]
                    .into_iter()
                    .map(|(text, style)| zess_ui::Span {
                        base_style: None,
                        text: text.into(),
                        style: if conflict { "error" } else { style }.into(),
                    })
                    .collect()
            }
            Self::Committed(file) => vec![zess_ui::Span {
                base_style: None,
                text: file.status.to_string(),
                style: self.style().into(),
            }],
        };
        spans.push(zess_ui::Span {
            base_style: None,
            text: " ".into(),
            style: String::new(),
        });
        spans
    }

    pub(super) fn style(&self) -> &str {
        match self {
            Self::Changed(entry) if entry.staging_status() == StagingStatus::Conflict => "error",
            Self::Changed(entry) => match entry.file_status() {
                FileStatus::Added => "git.added",
                FileStatus::Modified => "modified",
                FileStatus::Deleted => "git.deleted",
            },
            Self::Committed(file) => match file.status {
                CommitFileStatus::Added => "git.added",
                CommitFileStatus::Deleted => "git.deleted",
                _ => "modified",
            },
        }
    }
}

const FILE_ID_PREFIX: &str = "file:";
const DIRECTORY_ID_PREFIX: &str = "directory:";

fn compare_git_paths(left_path: GitPath<'_>, right_path: GitPath<'_>, mode: ViewMode) -> Ordering {
    if mode == ViewMode::Tree {
        let mut left = left_path.components().peekable();
        let mut right = right_path.components().peekable();
        let mut parent_len = 0;
        while let (Some(left_name), Some(right_name)) = (left.next(), right.next()) {
            let directory_order = right.peek().is_some().cmp(&left.peek().is_some());
            if directory_order != Ordering::Equal {
                return directory_order;
            }
            if left_name != right_name {
                // Compare the complete relative paths of the two siblings.
                return compare_file_paths(
                    &left_path.as_str()[..parent_len + left_name.len()],
                    &right_path.as_str()[..parent_len + right_name.len()],
                );
            }
            parent_len += left_name.len() + '/'.len_utf8();
        }
    }
    compare_file_paths(left_path.as_str(), right_path.as_str())
}

pub(super) enum ItemPath<'a> {
    File(&'a str),
    Directory(&'a str),
}

impl<'a> ItemPath<'a> {
    pub(super) fn path(&self) -> &'a str {
        match self {
            Self::File(path) | Self::Directory(path) => path,
        }
    }

    pub(super) fn parse(id: &'a str) -> Option<Self> {
        if let Some(path) = id.strip_prefix(FILE_ID_PREFIX) {
            Some(Self::File(path))
        } else {
            id.strip_prefix(DIRECTORY_ID_PREFIX).map(Self::Directory)
        }
    }
}

#[derive(Clone, PartialEq, Eq, PartialOrd, Ord)]
struct DirectoryId(String);

impl Borrow<str> for DirectoryId {
    fn borrow(&self) -> &str {
        &self.0
    }
}

enum NodeId {
    Directory(DirectoryId),
    File(String),
}

struct Directory {
    parent: Option<DirectoryId>,
    children: Vec<NodeId>,
    row: DisplayRow,
}

struct File {
    path: String,
    original_path: Option<String>,
    parent: Option<DirectoryId>,
    staged: bool,
    unstaged: bool,
    row: DisplayRow,
}

impl File {
    fn append_target(&self, side: Option<DiffSide>, targets: &mut Vec<DiffTarget>) {
        if match side {
            Some(DiffSide::Staged) => self.staged,
            Some(DiffSide::Unstaged) => self.unstaged,
            None => true,
        } {
            targets.push(DiffTarget {
                path: self.path.clone(),
                original_path: self.original_path.clone(),
            });
        }
    }
}

pub(super) enum TreeFiles<'a> {
    Changes(&'a [GitEntry]),
    Sidebar(&'a [GitEntry]),
    Commit(&'a [CommitFile]),
}

struct SidebarTargets<'a> {
    entries: &'a [GitEntry],
    order: &'a [usize],
}

impl SidebarTargets<'_> {
    fn status(&self) -> Value {
        let targets = |side: Option<DiffSide>| {
            self.order
                .iter()
                .map(|&index| &self.entries[index])
                .filter(|entry| side.is_none_or(|side| entry.has_changes(side)))
                .map(|entry| DiffTarget::borrowed(&entry.path, entry.original_path.as_deref()))
                .collect::<Vec<_>>()
        };
        json!({
            "targets": targets(None),
            (DiffSide::Staged.as_str()): targets(Some(DiffSide::Staged)),
            (DiffSide::Unstaged.as_str()): targets(Some(DiffSide::Unstaged)),
        })
    }
}

#[derive(PartialEq)]
struct TreeSource {
    revision: u64,
    mode: ViewMode,
}

#[derive(Default)]
pub(super) struct GitTree {
    source: Option<TreeSource>,
    query: Query,
    sidebar_order: Vec<usize>,
    pub(super) projection: TreeRows,
}

impl GitTree {
    pub(super) fn cloned(&self) -> Self {
        Self {
            projection: TreeRows {
                collapsed: self.projection.collapsed.clone(),
                ..TreeRows::default()
            },
            ..Self::default()
        }
    }

    pub(super) fn rebuild(
        &mut self,
        files: TreeFiles<'_>,
        mode: ViewMode,
        revision: u64,
        filter: &Filter,
        counts: LineCountState,
    ) {
        let source = TreeSource { revision, mode };
        let source_changed = self.source.as_ref() != Some(&source);
        if !source_changed && &self.query == filter.query() {
            return;
        }
        self.source = Some(source);
        self.query.clone_from(filter.query());
        match files {
            TreeFiles::Sidebar(entries) => {
                if source_changed {
                    self.sidebar_order = (0..entries.len()).collect();
                    self.sidebar_order.sort_by(|&left, &right| {
                        compare_git_paths(
                            GitPath::new(&entries[left].path),
                            GitPath::new(&entries[right].path),
                            mode,
                        )
                    });
                }
                self.projection.rebuild(
                    self.sidebar_order
                        .iter()
                        .map(|&index| TreeFile::Changed(&entries[index])),
                    mode,
                    true,
                    filter,
                    counts,
                );
            }
            TreeFiles::Changes(entries) => {
                self.projection.rebuild(
                    entries.iter().map(TreeFile::Changed),
                    mode,
                    false,
                    filter,
                    counts,
                );
            }
            TreeFiles::Commit(files) => {
                self.projection.rebuild(
                    files.iter().map(TreeFile::Committed),
                    mode,
                    false,
                    filter,
                    counts,
                );
            }
        }
    }

    pub(super) fn sidebar_status(&self, entries: &[GitEntry]) -> Value {
        SidebarTargets {
            entries,
            order: &self.sidebar_order,
        }
        .status()
    }
}

#[derive(Default)]
pub(super) struct TreeRows {
    pub(super) revision: u64,
    filtered: bool,
    directories: BTreeMap<DirectoryId, Directory>,
    files: BTreeMap<String, File>,
    roots: Vec<NodeId>,
    collapsed: BTreeSet<DirectoryId>,
}

impl TreeRows {
    fn append(&mut self, parent: Option<&DirectoryId>, id: NodeId) {
        if let Some(parent) = parent {
            self.directories
                .get_mut(parent)
                .expect("a parent directory should be inserted before its child")
                .children
                .push(id);
        } else {
            self.roots.push(id);
        }
    }

    fn directory(&mut self, path: GitPath<'_>) -> DirectoryId {
        if let Some((id, _)) = self.directories.get_key_value(path.as_str()) {
            return id.clone();
        }
        let id = DirectoryId(path.as_str().into());
        let (parent, name) = path.parent_and_name();
        let parent = parent.map(|path| self.directory(path));
        self.append(parent.as_ref(), NodeId::Directory(id.clone()));
        self.directories.insert(
            id.clone(),
            Directory {
                parent,
                children: Vec::new(),
                row: DisplayRow {
                    id: format!("{DIRECTORY_ID_PREFIX}{path}"),
                    text: name.into(),
                    style: "directory".into(),
                    depth: path.depth(),
                    ..DisplayRow::default()
                },
            },
        );
        id
    }

    fn rebuild<'a>(
        &mut self,
        files: impl Iterator<Item = TreeFile<'a>>,
        mode: ViewMode,
        sidebar: bool,
        filter: &Filter,
        counts: LineCountState,
    ) {
        self.revision += 1;
        self.filtered = !filter.query().text.is_empty();
        self.directories.clear();
        self.files.clear();
        self.roots.clear();

        let mut files = files.collect::<Vec<_>>();
        if !sidebar && mode == ViewMode::Tree {
            files.sort_by(|left, right| {
                compare_git_paths(GitPath::new(left.path()), GitPath::new(right.path()), mode)
            });
        }
        for file in files {
            let path = file.path();
            let (parent, name) = match mode {
                ViewMode::Tree => GitPath::new(path).parent_and_name(),
                ViewMode::Flat => (None, path),
            };
            let basename_start = path.len() - name.len();
            let original = file.original_path();
            let rename = original.map_or_else(String::new, |path| format!("{path} → "));
            let mut prefix;
            let matches = if filter.is_match(path) {
                prefix = file.status_prefix(sidebar);
                browser::project_match_ranges(
                    &filter.match_ranges(path),
                    basename_start..path.len(),
                    rename.len(),
                )
                .collect()
            } else {
                let status = match &file {
                    TreeFile::Changed(entry) => {
                        let (index, worktree) = entry.status.porcelain_codes();
                        format!("{index}{worktree} ")
                    }
                    TreeFile::Committed(file) => format!("{} ", file.status),
                };
                let candidate = format!("{status}{rename}{path}");
                if !filter.is_match(&candidate) {
                    continue;
                }
                prefix = file.status_prefix(sidebar);
                let matches = filter.match_ranges(&candidate);
                let mut start = 0;
                for span in &mut prefix {
                    let end = start + span.text.chars().count();
                    if !span.text.trim().is_empty()
                        && matches
                            .iter()
                            .any(|matched| matched.start < end && start < matched.end)
                    {
                        span.base_style = Some(std::mem::replace(
                            &mut span.style,
                            zess_ui::MATCH_STYLE.into(),
                        ));
                    }
                    start = end;
                }
                let current = status.len() + rename.len();
                browser::project_match_ranges(&matches, status.len()..current, 0)
                    .chain(browser::project_match_ranges(
                        &matches,
                        current + basename_start..candidate.len(),
                        rename.len(),
                    ))
                    .collect()
            };
            let parent = parent.map(|path| self.directory(path));
            let label = format!("{rename}{name}");
            let cells = if sidebar {
                Vec::new()
            } else {
                file.line_stats()
                    .map(line_stats_cells)
                    .unwrap_or_else(|| match counts {
                        LineCountState::Loading => vec![
                            zess_ui::DisplayCell {
                                spans: vec![zess_ui::Span {
                                    base_style: None,
                                    text: "  ".into(),
                                    style: "comment".into(),
                                }],
                            };
                            2
                        ],
                        LineCountState::Ready | LineCountState::Failed => {
                            vec![zess_ui::DisplayCell {
                                spans: vec![zess_ui::Span {
                                    base_style: None,
                                    text: match counts {
                                        LineCountState::Failed => "count failed",
                                        _ => "uncounted",
                                    }
                                    .into(),
                                    style: "comment".into(),
                                }],
                            }]
                        }
                    })
            };
            let row = DisplayRow {
                id: format!("{FILE_ID_PREFIX}{path}"),
                text: label,
                prefix,
                cells,
                style: file.style().into(),
                depth: if mode == ViewMode::Tree {
                    GitPath::new(path).depth()
                } else {
                    0
                },
                matches,
            };
            self.append(parent.as_ref(), NodeId::File(row.id.clone()));
            let (staged, unstaged) = match file {
                TreeFile::Changed(entry) => (
                    entry.has_changes(DiffSide::Staged),
                    entry.has_changes(DiffSide::Unstaged),
                ),
                TreeFile::Committed(_) => (true, true),
            };
            self.files.insert(
                row.id.clone(),
                File {
                    path: path.into(),
                    original_path: file.original_path().map(str::to_owned),
                    parent,
                    staged,
                    unstaged,
                    row,
                },
            );
        }
    }

    pub(super) fn item_path(&self, id: &str) -> Option<ItemPath<'_>> {
        match ItemPath::parse(id)? {
            ItemPath::File(_) => self.files.get(id).map(|file| ItemPath::File(&file.path)),
            ItemPath::Directory(path) => self
                .directories
                .get_key_value(path)
                .map(|(id, _)| ItemPath::Directory(&id.0)),
        }
    }

    pub(super) fn original_path(&self, id: &str) -> Option<&str> {
        self.files.get(id)?.original_path.as_deref()
    }

    fn collect_targets(
        &self,
        directory: &Directory,
        side: Option<DiffSide>,
        targets: &mut Vec<DiffTarget>,
    ) {
        for child in &directory.children {
            match child {
                NodeId::Directory(id) => self.collect_targets(&self.directories[id], side, targets),
                NodeId::File(id) => self.files[id].append_target(side, targets),
            }
        }
    }

    pub(super) fn file_targets(&self, id: &str, side: Option<DiffSide>) -> Vec<DiffTarget> {
        let mut targets = Vec::new();
        match ItemPath::parse(id) {
            Some(ItemPath::Directory(path)) => {
                self.collect_targets(&self.directories[path], side, &mut targets)
            }
            Some(ItemPath::File(_)) => self.files[id].append_target(side, &mut targets),
            None => {}
        }
        targets
    }

    fn append_rows(&self, ids: &[NodeId], rows: &mut Vec<DisplayRow>) {
        for id in ids {
            match id {
                NodeId::Directory(id) => {
                    let directory = &self.directories[id];
                    let expanded = self.filtered || !self.collapsed.contains(id);
                    let mut row = directory.row.clone();
                    row.text.insert_str(0, zess_ui::tree_disclosure(expanded));
                    rows.push(row);
                    if expanded {
                        self.append_rows(&directory.children, rows);
                    }
                }
                NodeId::File(id) => rows.push(self.files[id].row.clone()),
            }
        }
    }

    pub(super) fn rows(&self) -> Vec<DisplayRow> {
        let mut rows = Vec::new();
        self.append_rows(&self.roots, &mut rows);
        rows
    }

    pub(super) fn sidebar_file_near(&self, path: &str) -> Option<String> {
        let compare = |left: &&File, right: &&File| compare_file_paths(&left.path, &right.path);
        self.files
            .values()
            .filter(|candidate| compare_file_paths(&candidate.path, path).is_ge())
            .min_by(compare)
            .or_else(|| self.files.values().max_by(compare))
            .map(|file| file.row.id.clone())
    }

    pub(super) fn reveal(&mut self, id: &str) {
        if self.filtered {
            return;
        }
        let mut parent = match ItemPath::parse(id) {
            Some(ItemPath::Directory(path)) => self
                .directories
                .get(path)
                .and_then(|directory| directory.parent.as_ref()),
            Some(ItemPath::File(_)) => self.files.get(id).and_then(|file| file.parent.as_ref()),
            None => None,
        };
        while let Some(id) = parent {
            if self.collapsed.remove(id) {
                self.revision += 1;
            }
            parent = self.directories[id].parent.as_ref();
        }
    }

    pub(super) fn navigate(
        &mut self,
        event: Event,
        primary: Option<&str>,
    ) -> Option<ItemSelection> {
        let id = primary?;
        let target = match (ItemPath::parse(id)?, event) {
            (ItemPath::Directory(path), Event::Left) => {
                let (id, directory) = self.directories.get_key_value(path)?;
                if self.collapsed.insert(id.clone()) {
                    self.revision += 1;
                    return None;
                }
                &self.directories[directory.parent.as_ref()?].row.id
            }
            (ItemPath::File(_), Event::Left) => {
                let parent = self.files.get(id)?.parent.as_ref()?;
                &self.directories[parent].row.id
            }
            (ItemPath::Directory(path), Event::Right) => {
                let (id, directory) = self.directories.get_key_value(path)?;
                if self.collapsed.remove(id) {
                    self.revision += 1;
                    return None;
                }
                match directory.children.first()? {
                    NodeId::Directory(id) => &self.directories[id].row.id,
                    NodeId::File(id) => id,
                }
            }
            _ => return None,
        };
        Some(browser::single(Some(target.clone())))
    }
}
