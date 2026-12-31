use std::{
    borrow::Borrow,
    cmp::Ordering,
    collections::{BTreeMap, BTreeSet},
};

use serde::{Deserialize, Serialize};
use zess_filter::Query;

use crate::{ItemSelection, PathFilter};
use zess_git::{
    CommitFile, DiffSide, DiffTarget, GitEntry, GitPath, LineStats, TrackedChange,
    WorktreeEntryStatus, mutation::FileMutation,
};
use zess_ui::DisplayRow;

use crate::compare_file_paths;

mod filter;
mod presentation;
#[cfg(test)]
mod tests;

use self::filter::FileMatches;
pub use self::presentation::line_stats_cells;

#[derive(Clone, Copy, PartialEq)]
pub enum LineCountState {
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

    // A range can cross a directory row without selecting all its children.
    pub fn sidebar_directory(selection: &'a ItemSelection) -> Option<Self> {
        let [id] = selection.selected_or_primary() else {
            return None;
        };
        Self::parse(id).filter(|item| matches!(item, Self::Directory(_)))
    }

    pub fn mutation_directory(
        selection: &'a ItemSelection,
        operation: FileMutation,
    ) -> Option<Self> {
        match operation {
            FileMutation::Stage | FileMutation::Unstage => Self::sidebar_directory(selection),
            FileMutation::Discard => None,
        }
    }

    pub fn contains_file(&self, file: &str) -> bool {
        match self {
            Self::File(path) => file == *path,
            Self::Directory(path) => file
                .strip_prefix(*path)
                .is_some_and(|suffix| suffix.starts_with('/')),
        }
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
    unstaged: bool,
    match_index: usize,
}

impl File {
    fn target(&self, path: &str) -> DiffTarget {
        DiffTarget {
            path: path.to_owned(),
            original_path: self.original_path.clone(),
        }
    }
}

#[derive(Clone, Copy)]
pub enum TreeFiles<'a> {
    Sidebar(&'a [GitEntry]),
    Commit(&'a [CommitFile], LineCountState),
}

#[derive(Clone, Copy, PartialEq)]
enum TreeKind {
    Sidebar,
    Commit(LineCountState),
}

#[derive(Clone, Copy)]
struct FileIndex {
    primary: usize,
    untracked: Option<usize>,
}

impl<'a> TreeFiles<'a> {
    const fn kind(&self) -> TreeKind {
        match self {
            Self::Sidebar(_) => TreeKind::Sidebar,
            Self::Commit(_, counts) => TreeKind::Commit(*counts),
        }
    }

    const fn file(&self, index: FileIndex) -> TreeFile<'a> {
        match self {
            Self::Sidebar(entries) => match index.untracked {
                Some(other) => TreeFile::Recreated {
                    staged: &entries[index.primary],
                    untracked: &entries[other],
                },
                None => TreeFile::Changed(&entries[index.primary]),
            },
            Self::Commit(files, _) => TreeFile::Committed(&files[index.primary]),
        }
    }

    fn sorted_indices(&self) -> Vec<FileIndex> {
        let len = match self {
            Self::Sidebar(entries) => entries.len(),
            Self::Commit(files, _) => files.len(),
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
        if let Self::Sidebar(entries) = self {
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
    pub staged_worktree: Vec<DiffTarget>,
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
                .collect::<Vec<_>>()
        };
        Self {
            targets: targets(None),
            staged: targets(Some(DiffSide::Staged)),
            unstaged: targets(Some(DiffSide::Unstaged)),
            staged_worktree: order
                .iter()
                .filter(|index| index.untracked.is_none())
                .map(|index| &entries[index.primary])
                .filter(|entry| {
                    matches!(
                        entry.status,
                        WorktreeEntryStatus::Tracked {
                            index,
                            worktree: TrackedChange::Unmodified,
                        } if !matches!(index, TrackedChange::Deleted | TrackedChange::Unmodified)
                    )
                })
                .map(|entry| DiffTarget {
                    path: entry.path.clone(),
                    original_path: None,
                })
                .collect(),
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

    pub fn update(&mut self, files: TreeFiles<'_>, revision: u64, filter: &PathFilter) {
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
        if source_changed || &self.query != filter.query() {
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
            self.tree = Tree::new(self.matches.iter().map(|(index, _)| files.file(*index)));
            self.file_rows = self
                .matches
                .iter()
                .map(|(index, matches)| presentation::file_row(&files.file(*index), matches, kind))
                .collect();
            self.rows_revision += 1;
        }
    }

    pub const fn rows_revision(&self) -> u64 {
        self.rows_revision
    }

    pub fn rows(&self) -> Vec<DisplayRow> {
        presentation::rows(&self.tree, &self.file_rows, |id| {
            !self.query.text.is_empty() || !self.collapsed.contains(id)
        })
    }

    pub fn is_sidebar_directory(&self, id: &str) -> bool {
        self.source
            .as_ref()
            .is_some_and(|source| source.kind == TreeKind::Sidebar)
            && matches!(ItemPath::parse(id), Some(ItemPath::Directory(_)))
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

    pub fn file_targets(&self, id: &str) -> Vec<DiffTarget> {
        let mut targets = Vec::new();
        match ItemPath::parse(id) {
            Some(ItemPath::Directory(path)) => {
                self.tree
                    .collect_targets(&self.tree.directories[path], &mut targets);
            }
            Some(ItemPath::File(path)) => {
                targets.push(self.tree.files[path].target(path));
            }
            None => {}
        }
        targets
    }

    pub fn next_unstaged_file(
        &self,
        selection: &ItemSelection,
        pending: impl Fn(&str) -> bool,
    ) -> Option<String> {
        let files = &self.tree.files;
        let directory = ItemPath::sidebar_directory(selection);
        let last = if let Some(directory) = &directory {
            files
                .iter()
                .filter(|(path, _)| directory.contains_file(path))
                .map(|(_, file)| file.match_index)
                .max()?
        } else {
            selection
                .selected_or_primary()
                .iter()
                .filter_map(|id| files.get(id.strip_prefix(FILE_ID_PREFIX)?))
                .map(|file| file.match_index)
                .max()?
        };
        self.file_rows[last + 1..]
            .iter()
            .chain(&self.file_rows[..last])
            .find_map(|row| {
                let path = row.id.strip_prefix(FILE_ID_PREFIX)?;
                if !files[path].unstaged
                    || pending(path)
                    || directory
                        .as_ref()
                        .is_some_and(|item| item.contains_file(path))
                    || selection.selected_or_primary().contains(&row.id)
                {
                    return None;
                }
                Some(row.id.clone())
            })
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

    pub fn toggle_directory(&mut self, primary: &str) {
        let Some(ItemPath::Directory(path)) = ItemPath::parse(primary) else {
            return;
        };
        // A filter always reveals the parents of its matches.
        if !self.query.text.is_empty() {
            return;
        }
        let direction = if self.collapsed.contains(path) {
            TreeNavigation::Right
        } else {
            TreeNavigation::Left
        };
        self.navigate(direction, Some(primary));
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
    fn new<'a>(files: impl Iterator<Item = TreeFile<'a>>) -> Self {
        let mut tree = Self::default();
        for (match_index, file) in files.enumerate() {
            let path = file.path();
            let parent = GitPath::new(path)
                .parent_and_name()
                .0
                .map(|path| tree.directory(path));
            let unstaged = match file {
                TreeFile::Changed(entry) => entry.has_changes(DiffSide::Unstaged),
                TreeFile::Recreated { .. } => true,
                TreeFile::Committed(_) => false,
            };
            tree.append(parent.as_ref(), NodeId::File(path.to_owned()));
            tree.files.insert(
                path.to_owned(),
                File {
                    original_path: file.original_path().map(str::to_owned),
                    parent,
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

    fn collect_targets(&self, directory: &Directory, targets: &mut Vec<DiffTarget>) {
        for child in &directory.children {
            match child {
                NodeId::Directory(id) => self.collect_targets(&self.directories[id], targets),
                NodeId::File(path) => targets.push(self.files[path].target(path)),
            }
        }
    }
}
