use std::{
    borrow::Borrow,
    cmp::Ordering,
    collections::{BTreeMap, BTreeSet},
};

use serde::{Deserialize, Serialize};
use zess_filter::Query;

use crate::PathFilter;
use zess_git::{
    CommitFile, DiffSide, DiffTarget, GitEntry, GitPath, LineStats, WorktreeEntryStatus,
};
use zess_ui::DisplayRow;

use crate::compare_file_paths;

mod filter;
mod presentation;
#[cfg(test)]
mod tests;

use self::filter::FileMatches;
pub use self::presentation::line_stats_cells;

#[derive(Clone, Copy, Default, PartialEq)]
pub enum ViewMode {
    #[default]
    Tree,
    Flat,
}

impl ViewMode {
    #[must_use]
    pub const fn toggled(self) -> Self {
        match self {
            Self::Tree => Self::Flat,
            Self::Flat => Self::Tree,
        }
    }

    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Tree => "tree",
            Self::Flat => "flat",
        }
    }
}

#[derive(Clone, Copy, Default, PartialEq)]
pub enum LineCountState {
    #[default]
    Loading,
    Ready,
    Failed,
}

pub enum TreeFile<'a> {
    Changed(&'a GitEntry),
    Recreated {
        staged: &'a GitEntry,
        untracked: &'a GitEntry,
    },
    Committed(&'a CommitFile),
}

impl TreeFile<'_> {
    const fn status_codes(&self) -> Option<(&'static str, &'static str)> {
        match self {
            Self::Changed(entry) => Some(entry.status.porcelain_codes()),
            Self::Recreated { staged, untracked } => Some((
                staged.status.porcelain_codes().0,
                untracked.status.porcelain_codes().1,
            )),
            Self::Committed(_) => None,
        }
    }

    pub fn line_stats(&self) -> Option<LineStats> {
        match self {
            Self::Changed(entry) => entry.line_stats,
            Self::Recreated { staged, untracked } => staged.line_stats.or(untracked.line_stats),
            Self::Committed(file) => file.line_stats(),
        }
    }

    pub fn path(&self) -> &str {
        match self {
            Self::Changed(entry) | Self::Recreated { staged: entry, .. } => &entry.path,
            Self::Committed(file) => &file.path,
        }
    }

    pub fn original_path(&self) -> Option<&str> {
        match self {
            Self::Changed(entry) | Self::Recreated { staged: entry, .. } => {
                entry.original_path.as_deref()
            }
            Self::Committed(file) => file.original_path.as_deref(),
        }
    }

    fn append_rename(&self, text: &mut String) {
        if let Some(original) = self.original_path() {
            text.push_str(original);
            text.push_str(" → ");
        }
    }
}

const FILE_ID_PREFIX: &str = "file:";
const DIRECTORY_ID_PREFIX: &str = "directory:";

fn compare_git_paths(left_path: GitPath<'_>, right_path: GitPath<'_>) -> Ordering {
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
    compare_file_paths(left_path.as_str(), right_path.as_str())
}

pub enum ItemPath<'a> {
    File(&'a str),
    Directory(&'a str),
}

impl<'a> ItemPath<'a> {
    pub const fn path(&self) -> &'a str {
        match self {
            Self::File(path) | Self::Directory(path) => path,
        }
    }

    pub fn parse(id: &'a str) -> Option<Self> {
        id.strip_prefix(FILE_ID_PREFIX).map_or_else(
            || id.strip_prefix(DIRECTORY_ID_PREFIX).map(Self::Directory),
            |path| Some(Self::File(path)),
        )
    }

    fn id(&self) -> String {
        match self {
            Self::File(path) => format!("{FILE_ID_PREFIX}{path}"),
            Self::Directory(path) => format!("{DIRECTORY_ID_PREFIX}{path}"),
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
}

struct File {
    original_path: Option<String>,
    parent: Option<DirectoryId>,
    staged: bool,
    unstaged: bool,
    match_index: usize,
}

impl File {
    fn append_target(&self, path: &str, side: Option<DiffSide>, targets: &mut Vec<DiffTarget>) {
        if match side {
            Some(DiffSide::Staged) => self.staged,
            Some(DiffSide::Unstaged) => self.unstaged,
            None => true,
        } {
            targets.push(DiffTarget {
                path: path.to_owned(),
                original_path: self.original_path.clone(),
            });
        }
    }
}

#[derive(Clone, Copy)]
pub enum TreeFiles<'a> {
    Changes(&'a [GitEntry]),
    Sidebar(&'a [GitEntry]),
    Commit(&'a [CommitFile]),
}

#[derive(Clone, Copy, PartialEq)]
enum TreeKind {
    Changes,
    Sidebar,
    Commit,
}

#[derive(Clone, Copy)]
struct FileIndex {
    primary: usize,
    untracked: Option<usize>,
}

impl<'a> TreeFiles<'a> {
    const fn kind(&self) -> TreeKind {
        match self {
            Self::Changes(_) => TreeKind::Changes,
            Self::Sidebar(_) => TreeKind::Sidebar,
            Self::Commit(_) => TreeKind::Commit,
        }
    }

    const fn file(&self, index: FileIndex) -> TreeFile<'a> {
        match self {
            Self::Changes(entries) | Self::Sidebar(entries) => match index.untracked {
                Some(other) => TreeFile::Recreated {
                    staged: &entries[index.primary],
                    untracked: &entries[other],
                },
                None => TreeFile::Changed(&entries[index.primary]),
            },
            Self::Commit(files) => TreeFile::Committed(&files[index.primary]),
        }
    }

    fn sorted_indices(&self) -> Vec<FileIndex> {
        let len = match self {
            Self::Changes(entries) | Self::Sidebar(entries) => entries.len(),
            Self::Commit(files) => files.len(),
        };
        let mut order = (0..len)
            .map(|primary| FileIndex {
                primary,
                untracked: None,
            })
            .collect::<Vec<_>>();
        order.sort_by(|&left, &right| {
            compare_git_paths(
                GitPath::new(self.file(left).path()),
                GitPath::new(self.file(right).path()),
            )
        });
        if let Self::Changes(entries) | Self::Sidebar(entries) = self {
            // Git reports a staged deletion and an untracked replacement separately.
            // Both records belong to one selectable path.
            order.dedup_by(|next, first| {
                if entries[first.primary].path != entries[next.primary].path {
                    return false;
                }
                if entries[first.primary].status == WorktreeEntryStatus::Untracked {
                    std::mem::swap(first, next);
                }
                if entries[next.primary].status == WorktreeEntryStatus::Untracked
                    && entries[first.primary].has_changes(DiffSide::Staged)
                {
                    first.untracked = Some(next.primary);
                }
                true
            });
        }
        order
    }
}

#[derive(Deserialize, Serialize)]
pub struct SidebarItems {
    pub targets: Vec<DiffTarget>,
    pub staged: Vec<DiffTarget>,
    pub unstaged: Vec<DiffTarget>,
}

impl SidebarItems {
    pub fn from_entries(entries: &[GitEntry]) -> Self {
        let order = TreeFiles::Sidebar(entries).sorted_indices();
        let targets = |side: Option<DiffSide>| {
            order
                .iter()
                .map(|index| {
                    let source = match side {
                        Some(DiffSide::Unstaged) => index.untracked.unwrap_or(index.primary),
                        _ => index.primary,
                    };
                    &entries[source]
                })
                .filter(|entry| side.is_none_or(|side| entry.has_changes(side)))
                .map(|entry| DiffTarget {
                    path: entry.path.clone(),
                    original_path: entry.original_path.clone(),
                })
                .collect()
        };
        Self {
            targets: targets(None),
            staged: targets(Some(DiffSide::Staged)),
            unstaged: targets(Some(DiffSide::Unstaged)),
        }
    }
}

struct TreeSource {
    revision: u64,
    kind: TreeKind,
    order: Vec<FileIndex>,
}

#[derive(Default)]
pub struct GitTree {
    source: Option<TreeSource>,
    query: Query,
    matches: Vec<(FileIndex, FileMatches)>,
    mode: ViewMode,
    counts: LineCountState,
    tree: Tree,
    file_rows: Vec<DisplayRow>,
    collapsed: BTreeSet<DirectoryId>,
    rows_revision: u64,
}

impl GitTree {
    #[must_use]
    pub fn cloned(&self) -> Self {
        Self {
            collapsed: self.collapsed.clone(),
            ..Self::default()
        }
    }

    pub fn update(
        &mut self,
        files: TreeFiles<'_>,
        mode: ViewMode,
        revision: u64,
        filter: &PathFilter,
        counts: LineCountState,
    ) {
        let kind = files.kind();
        let source_changed = self
            .source
            .as_ref()
            .is_none_or(|source| source.revision != revision || source.kind != kind);
        if source_changed {
            self.source = Some(TreeSource {
                revision,
                kind,
                order: files.sorted_indices(),
            });
        }
        let matches_changed = source_changed || &self.query != filter.query();
        if matches_changed {
            let source = self
                .source
                .as_ref()
                .expect("the current file source should be set before filtering");
            self.matches = source
                .order
                .iter()
                .filter_map(|&index| {
                    FileMatches::find(&files.file(index), filter).map(|matches| (index, matches))
                })
                .collect();
            self.query.clone_from(filter.query());
        }

        let sidebar = kind == TreeKind::Sidebar;
        if matches_changed || self.mode != mode {
            self.mode = mode;
            self.tree = Tree::new(
                self.matches.iter().map(|(index, _)| files.file(*index)),
                mode,
            );
            self.file_rows = self
                .matches
                .iter()
                .map(|(index, matches)| {
                    presentation::file_row(&files.file(*index), matches, mode, sidebar, counts)
                })
                .collect();
            self.rows_revision += 1;
        } else if self.counts != counts && !sidebar {
            let mut cells_changed = false;
            for ((index, _), row) in self.matches.iter().zip(&mut self.file_rows) {
                let cells = presentation::line_count_cells(&files.file(*index), counts);
                if cells != row.cells {
                    row.cells = cells;
                    cells_changed = true;
                }
            }
            self.rows_revision += u64::from(cells_changed);
        }
        self.counts = counts;
    }

    pub const fn rows_revision(&self) -> u64 {
        self.rows_revision
    }

    pub fn rows(&self) -> Vec<DisplayRow> {
        presentation::rows(&self.tree, &self.file_rows, |id| {
            !self.query.text.is_empty() || !self.collapsed.contains(id)
        })
    }

    /// Byte range of the directory in a sidebar label, excluding any rename source.
    pub fn sidebar_directory(&self, row: &DisplayRow) -> Option<std::ops::Range<usize>> {
        if self.source.as_ref()?.kind != TreeKind::Sidebar {
            return None;
        }
        match ItemPath::parse(&row.id)? {
            ItemPath::Directory(_) => Some(0..row.text.len()),
            ItemPath::File(path) if self.mode == ViewMode::Flat => {
                let file = self.tree.files.get(path)?;
                let label = &self.file_rows[file.match_index].text;
                let (parent, name) = GitPath::new(path).parent_and_name();
                parent?;
                Some(label.len() - path.len()..label.len() - name.len())
            }
            ItemPath::File(_) => None,
        }
    }

    pub fn item_path(&self, id: &str) -> Option<ItemPath<'_>> {
        match ItemPath::parse(id)? {
            ItemPath::File(path) => self
                .tree
                .files
                .get_key_value(path)
                .map(|(path, _)| ItemPath::File(path)),
            ItemPath::Directory(path) => self
                .tree
                .directories
                .get_key_value(path)
                .map(|(id, _)| ItemPath::Directory(&id.0)),
        }
    }

    pub fn original_path(&self, id: &str) -> Option<&str> {
        let ItemPath::File(path) = ItemPath::parse(id)? else {
            return None;
        };
        self.tree.files.get(path)?.original_path.as_deref()
    }

    pub fn file_targets(&self, id: &str, side: Option<DiffSide>) -> Vec<DiffTarget> {
        let mut targets = Vec::new();
        match ItemPath::parse(id) {
            Some(ItemPath::Directory(path)) => {
                self.tree
                    .collect_targets(&self.tree.directories[path], side, &mut targets);
            }
            Some(ItemPath::File(path)) => {
                self.tree.files[path].append_target(path, side, &mut targets);
            }
            None => {}
        }
        targets
    }

    pub fn sidebar_file_near(&self, path: &str) -> Option<String> {
        let compare = |left: &&String, right: &&String| compare_file_paths(left, right);
        self.tree
            .files
            .keys()
            .filter(|candidate| compare_file_paths(candidate, path).is_ge())
            .min_by(compare)
            .or_else(|| self.tree.files.keys().max_by(compare))
            .map(|path| ItemPath::File(path).id())
    }

    pub fn reveal(&mut self, id: &str) {
        if !self.query.text.is_empty() {
            return;
        }
        let mut parent = match ItemPath::parse(id) {
            Some(ItemPath::Directory(path)) => self
                .tree
                .directories
                .get(path)
                .and_then(|directory| directory.parent.as_ref()),
            Some(ItemPath::File(path)) => self
                .tree
                .files
                .get(path)
                .and_then(|file| file.parent.as_ref()),
            None => None,
        };
        while let Some(id) = parent {
            if self.collapsed.remove(id) {
                self.rows_revision += 1;
            }
            parent = self.tree.directories[id].parent.as_ref();
        }
    }

    pub fn navigate(&mut self, event: TreeNavigation, primary: Option<&str>) -> Option<String> {
        let target = match (ItemPath::parse(primary?)?, event) {
            (ItemPath::Directory(path), TreeNavigation::Left) => {
                let (id, directory) = self.tree.directories.get_key_value(path)?;
                if self.collapsed.insert(id.clone()) {
                    self.rows_revision += 1;
                    return None;
                }
                ItemPath::Directory(&directory.parent.as_ref()?.0)
            }
            (ItemPath::File(path), TreeNavigation::Left) => {
                let parent = self.tree.files.get(path)?.parent.as_ref()?;
                ItemPath::Directory(&parent.0)
            }
            (ItemPath::Directory(path), TreeNavigation::Right) => {
                let (id, directory) = self.tree.directories.get_key_value(path)?;
                if self.collapsed.remove(id) {
                    self.rows_revision += 1;
                    return None;
                }
                match directory.children.first()? {
                    NodeId::Directory(id) => ItemPath::Directory(&id.0),
                    NodeId::File(path) => ItemPath::File(path),
                }
            }
            (ItemPath::File(_), TreeNavigation::Right) => return None,
        };
        Some(target.id())
    }
}

pub enum TreeNavigation {
    Left,
    Right,
}

#[derive(Default)]
struct Tree {
    directories: BTreeMap<DirectoryId, Directory>,
    files: BTreeMap<String, File>,
    roots: Vec<NodeId>,
}

impl Tree {
    fn new<'a>(files: impl Iterator<Item = TreeFile<'a>>, mode: ViewMode) -> Self {
        let mut tree = Self::default();
        for (match_index, file) in files.enumerate() {
            let path = file.path();
            let parent = match mode {
                ViewMode::Tree => GitPath::new(path)
                    .parent_and_name()
                    .0
                    .map(|path| tree.directory(path)),
                ViewMode::Flat => None,
            };
            let (staged, unstaged) = match file {
                TreeFile::Changed(entry) => (
                    entry.has_changes(DiffSide::Staged),
                    entry.has_changes(DiffSide::Unstaged),
                ),
                TreeFile::Recreated { .. } | TreeFile::Committed(_) => (true, true),
            };
            tree.append(parent.as_ref(), NodeId::File(path.to_owned()));
            tree.files.insert(
                path.to_owned(),
                File {
                    original_path: file.original_path().map(str::to_owned),
                    parent,
                    staged,
                    unstaged,
                    match_index,
                },
            );
        }
        tree
    }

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
        let parent = path.parent_and_name().0.map(|path| self.directory(path));
        self.append(parent.as_ref(), NodeId::Directory(id.clone()));
        self.directories.insert(
            id.clone(),
            Directory {
                parent,
                children: Vec::new(),
            },
        );
        id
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
                NodeId::File(path) => self.files[path].append_target(path, side, targets),
            }
        }
    }
}
