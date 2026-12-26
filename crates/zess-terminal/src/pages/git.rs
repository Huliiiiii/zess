use std::collections::HashMap;
use zess_filter::{Case, Query};
use zess_git::{
    GitLineCountPhase, GitStageUpdate, GitStatusRevision, GitWorktreeDelta, GitWorktreeSnapshot,
    GitWorktreeUpdate,
};
use zess_plugin::git_tree::{
    GitTree, ItemPath, LineCountState, SidebarItems, TreeFiles, TreeNavigation,
};
use zess_plugin::{FileBadges, GitFilePage, PathFilter};

use super::{filter::filter_query, *};

mod staging;
use staging::PendingStage;

#[derive(Default)]
pub(super) struct GitWorktree {
    server: Option<zess_protocol::ServerInstanceId>,
    snapshot: Option<GitWorktreeSnapshot>,
    file_badges: FileBadges,
    items_revision: u64,
    status: Value,
    required: Option<WorktreeVersion>,
    recovery: Option<u64>,
    comparison_versions: HashMap<String, GitStatusRevision>,
    pending: HashMap<String, PendingStage>,
}

#[derive(Clone, Copy)]
struct WorktreeVersion {
    scan: GitStatusRevision,
    line_counts: GitLineCountPhase,
}

impl WorktreeVersion {
    fn covers(self, required: Self) -> bool {
        self.scan > required.scan
            || (self.scan == required.scan
                && (self.line_counts == required.line_counts
                    || self.line_counts != GitLineCountPhase::Pending))
    }
}

#[derive(Clone, Copy)]
pub(crate) enum GitWorktreeChange {
    Updated,
    Resynchronized,
}

#[derive(Default)]
pub(crate) struct GitWorktreeChanges {
    pub(crate) inventory: Option<GitWorktreeChange>,
    pub(crate) comparisons: Vec<String>,
}

pub(super) enum WorktreePublication {
    Applied(GitWorktreeChange),
    Current,
    Stale,
    Gap,
}

pub(crate) enum StageWorktreePublication {
    Current {
        changes: GitWorktreeChanges,
        comparison_already_invalidated: bool,
    },
    Revalidate(GitWorktreeChanges),
}

fn has_duplicate_paths(snapshot: &GitWorktreeSnapshot) -> bool {
    let mut paths = HashSet::with_capacity(snapshot.entries.len());
    snapshot
        .entries
        .iter()
        .any(|entry| !paths.insert(&entry.path))
}

impl GitWorktree {
    pub(super) fn receive(
        &mut self,
        workspace: &str,
        update: GitWorktreeUpdate,
    ) -> WorktreePublication {
        let incoming_workspace = match &update {
            GitWorktreeUpdate::Snapshot(snapshot) => &snapshot.workspace,
            GitWorktreeUpdate::Delta(delta) => &delta.workspace,
        };
        if !workspace.is_empty() && incoming_workspace.to_string_lossy() != workspace {
            return WorktreePublication::Stale;
        }
        match update {
            GitWorktreeUpdate::Snapshot(snapshot) => self.receive_snapshot(snapshot),
            GitWorktreeUpdate::Delta(delta) => self.receive_delta(delta),
        }
    }

    fn receive_snapshot(&mut self, snapshot: GitWorktreeSnapshot) -> WorktreePublication {
        let version = WorktreeVersion {
            scan: snapshot.scan,
            line_counts: snapshot.line_counts,
        };
        if let Some(current) = self.version() {
            if current.scan > version.scan {
                return WorktreePublication::Stale;
            }
            if current.covers(version) {
                return WorktreePublication::Current;
            }
        }
        let changed_worktree = self
            .snapshot
            .as_ref()
            .is_some_and(|current| current.worktree != snapshot.worktree);
        let filled_gap = self.snapshot.is_some()
            && self
                .required
                .is_some_and(|required| version.covers(required));
        // Duplicate paths force a full snapshot, which carries no comparison invalidations.
        let replaced_delta = self.snapshot.as_ref().is_some_and(|current| {
            current.scan < snapshot.scan
                && (has_duplicate_paths(current) || has_duplicate_paths(&snapshot))
        });
        let change = if changed_worktree || filled_gap || replaced_delta {
            GitWorktreeChange::Resynchronized
        } else {
            GitWorktreeChange::Updated
        };
        if changed_worktree {
            self.comparison_versions.clear();
            self.pending.clear();
        }
        let items_changed = self
            .snapshot
            .as_ref()
            .is_none_or(|current| !current.same_ordered_items(&snapshot));
        self.publish(snapshot, items_changed);
        WorktreePublication::Applied(change)
    }

    fn receive_delta(&mut self, delta: GitWorktreeDelta) -> WorktreePublication {
        let version = WorktreeVersion {
            scan: delta.scan,
            line_counts: delta.line_counts,
        };
        if let Some(current) = self.version() {
            if current.scan > version.scan {
                return WorktreePublication::Stale;
            }
            if current.covers(version) {
                return WorktreePublication::Current;
            }
        }
        let Some(mut snapshot) = self.snapshot.take_if(|current| {
            let matches_base =
                current.scan == delta.base && current.line_counts == delta.base_line_counts;
            current.scope() == delta.scope() && matches_base
        }) else {
            self.require(version);
            return WorktreePublication::Gap;
        };

        let mut upserted = delta
            .upserted
            .into_iter()
            .map(|entry| (entry.path.clone(), entry))
            .collect::<BTreeMap<_, _>>();
        let removed: HashSet<_> = delta.removed.into_iter().collect();
        let mut items_changed = delta.scan != delta.base || !removed.is_empty();
        snapshot.entries.retain_mut(|entry| {
            if let Some(updated) = upserted.remove(&entry.path) {
                items_changed |= !entry.same_worktree_change(&updated);
                *entry = updated;
                true
            } else {
                !removed.contains(&entry.path)
            }
        });
        items_changed |= !upserted.is_empty();
        snapshot.entries.extend(upserted.into_values());
        snapshot.path_warning = delta.path_warning;
        snapshot.scan = delta.scan;
        snapshot.line_counts = delta.line_counts;
        self.publish(snapshot, items_changed);
        WorktreePublication::Applied(GitWorktreeChange::Updated)
    }

    fn version(&self) -> Option<WorktreeVersion> {
        self.snapshot.as_ref().map(|snapshot| WorktreeVersion {
            scan: snapshot.scan,
            line_counts: snapshot.line_counts,
        })
    }

    fn publish(&mut self, snapshot: GitWorktreeSnapshot, items_changed: bool) {
        self.settle_stages(snapshot.scan);
        if items_changed {
            self.file_badges = FileBadges::from_worktree(&snapshot.entries);
            self.items_revision += 1;
        }
        self.status = match snapshot.line_counts {
            GitLineCountPhase::Pending => json!({"state": "loading"}),
            GitLineCountPhase::Complete => {
                let mut additions = 0;
                let mut deletions = 0;
                let mut unknown_files = 0;
                for entry in &snapshot.entries {
                    if let Some(stats) = entry.line_stats {
                        additions += stats.additions;
                        deletions += stats.deletions;
                    } else {
                        unknown_files += 1;
                    }
                }
                json!({"state": "ready", "additions": additions, "deletions": deletions, "unknown_files": unknown_files})
            }
            GitLineCountPhase::Failed => json!({"state": "failed"}),
        };
        self.snapshot = Some(snapshot);
        if let Some(required) = self.required
            && self
                .version()
                .is_some_and(|current| current.covers(required))
        {
            self.required = None;
            self.recovery = None;
        }
    }

    fn require(&mut self, version: WorktreeVersion) {
        if self
            .required
            .is_none_or(|required| !required.covers(version))
        {
            self.required = Some(version);
        }
    }

    fn record_comparison_change(&mut self, path: &str, scan: GitStatusRevision) -> bool {
        use std::collections::hash_map::Entry;
        match self.comparison_versions.entry(path.into()) {
            Entry::Occupied(change) if *change.get() >= scan => false,
            Entry::Occupied(mut change) => {
                change.insert(scan);
                true
            }
            Entry::Vacant(change) => {
                change.insert(scan);
                true
            }
        }
    }

    pub(super) fn comparison_changes(&mut self, update: &GitWorktreeUpdate) -> Vec<String> {
        let GitWorktreeUpdate::Delta(delta) = update else {
            return Vec::new();
        };
        if !self
            .snapshot
            .as_ref()
            .is_some_and(|current| current.scope() == delta.scope())
        {
            return Vec::new();
        }
        delta
            .changed_comparisons
            .iter()
            .filter(|path| self.record_comparison_change(path, delta.scan))
            .cloned()
            .collect()
    }

    pub(super) const fn request_recovery(&mut self, subscription: u64) -> bool {
        if self.required.is_some() && self.recovery.is_none() {
            self.recovery = Some(subscription);
            return true;
        }
        false
    }

    pub(super) fn release_recovery(&mut self, subscription: u64) {
        if self.recovery == Some(subscription) {
            self.recovery = None;
        }
    }

    pub(super) fn attach(&mut self, server: &zess_protocol::ServerInstanceId) {
        if self.server.as_ref() != Some(server) {
            self.snapshot = None;
            self.required = None;
            self.comparison_versions.clear();
            self.pending.clear();
            self.server = Some(server.clone());
        }
        self.recovery = None;
    }

    pub(super) fn set_workspace(&mut self, workspace: &str) {
        if self
            .snapshot
            .as_ref()
            .is_some_and(|snapshot| snapshot.workspace.to_string_lossy() != workspace)
        {
            self.snapshot = None;
            self.required = None;
            self.recovery = None;
            self.comparison_versions.clear();
            self.pending.clear();
        }
    }

    pub(super) const fn is_loaded(&self) -> bool {
        self.snapshot.is_some()
    }
}

impl PageTransport {
    pub(super) fn request_git_worktree(&self, subscription_id: u64) {
        if self
            .git_worktree
            .borrow_mut()
            .request_recovery(subscription_id)
        {
            self.requests.borrow_mut().push(ClientMessage::Resource {
                request: ResourceRequest::GitWorktree { subscription_id },
            });
        }
    }
}

#[derive(Default)]
pub(super) struct GitFiles {
    pub(super) tree: GitTree,
    filter: PathFilter,
}

impl Page {
    pub(super) const fn has_local_git_files(&self) -> bool {
        matches!(self.rows, PageRows::Git(_))
    }

    pub(super) fn selected_git_directory(&self) -> Option<&str> {
        if !self.has_local_git_files() && self.options.get("git-directory-click-command").is_none()
        {
            return None;
        }
        let primary = self.position.selection.primary.as_deref()?;
        matches!(ItemPath::parse(primary), Some(ItemPath::Directory(_))).then_some(primary)
    }

    pub(super) fn click_git_directory(&mut self, id: &str, height: u16) -> PageMouseHit {
        if let Some(command) = self
            .options
            .get("git-directory-click-command")
            .and_then(Value::as_str)
        {
            return PageMouseHit::Command(command.into());
        }
        let anchors = self.item_anchors();
        if let PageRows::Git(files) = &mut self.rows {
            files.tree.toggle_directory(id);
            self.set_git_file_rows(anchors, height);
        }
        PageMouseHit::Handled
    }

    pub(super) const fn local_git_filter(&self) -> Option<&PathFilter> {
        match &self.rows {
            PageRows::Git(files) => Some(&files.filter),
            _ => None,
        }
    }

    pub(super) fn prepare_git_files(&mut self) -> bool {
        if !matches!(self.cache_policy, PageCachePolicy::GitFiles(_)) {
            return false;
        }
        if !self.has_local_git_files() {
            let query = self
                .position
                .filter
                .as_ref()
                .map_or_else(Query::default, filter_query);
            let Ok(filter) = PathFilter::compile(&query, Case::Sensitive) else {
                return false;
            };
            self.rows = PageRows::Git(GitFiles {
                filter,
                ..GitFiles::default()
            });
        }
        true
    }

    fn refresh_git_files(&mut self, worktree: &GitWorktree, height: u16) {
        let Some(snapshot) = worktree.snapshot.as_ref() else {
            return;
        };
        let PageCachePolicy::GitFiles(page) = self.cache_policy else {
            return;
        };
        let entries = worktree.projected_entries(&snapshot.entries);
        let files = match page {
            GitFilePage::Sidebar => TreeFiles::Sidebar(&entries),
            GitFilePage::Changes => TreeFiles::Changes(&entries),
        };
        if !self.prepare_git_files() {
            return;
        }
        let counts = match snapshot.line_counts {
            GitLineCountPhase::Pending => LineCountState::Loading,
            GitLineCountPhase::Complete => LineCountState::Ready,
            GitLineCountPhase::Failed => LineCountState::Failed,
        };
        let anchors = self.item_anchors();
        let PageRows::Git(projection) = &mut self.rows else {
            unreachable!("a Git file page owns its projection");
        };
        projection
            .tree
            .update(files, worktree.items_revision, &projection.filter, counts);
        self.set_git_file_rows(anchors, height);
        let status = &mut self.display.status["git"];
        for field in ["additions", "deletions", "unknown_files"] {
            if let Some(value) = worktree.status.get(field) {
                status[field] = value.clone();
            } else if let Some(status) = status.as_object_mut() {
                status.remove(field);
            }
        }
        let state = &worktree.status["state"];
        if *state != "ready" || status["state"] != "refreshing" {
            status["state"] = state.clone();
        }
        if let Some(subscription) = self.subscription.as_mut() {
            subscription.item_source_revision = Some(ItemSourceRevision(snapshot.scan.get()));
        }
    }

    fn set_git_file_rows(&mut self, mut anchors: ItemAnchors, height: u16) {
        let PageRows::Git(files) = &self.rows else {
            unreachable!("a Git file page owns its projection");
        };
        let rows = files.tree.rows();
        if self
            .display
            .rows
            .iter()
            .map(|row| &row.id)
            .ne(rows.iter().map(|row| &row.id))
        {
            self.jump = None;
        }
        let reveal = if anchors
            .selection
            .primary
            .as_deref()
            .is_none_or(|id| !files.filter.is_empty() && files.tree.item_path(id).is_none())
            && let Some((index, row)) = rows
                .iter()
                .enumerate()
                .find(|(_, row)| matches!(ItemPath::parse(&row.id), Some(ItemPath::File(_))))
        {
            anchors.selection.primary = Some(row.id.clone());
            Some(index)
        } else {
            None
        };
        self.display.rows = rows;
        self.measure_display();
        let moved = self.restore_item_anchors(anchors, height);
        let visible_rows = self.item_rows(height);
        if let Some(index) = reveal
            && !visible_rows.is_empty()
        {
            self.position.scroll =
                zess_ui::scroll_with_margin(self.position.scroll, index, visible_rows.len(), 5);
        }
        if moved
            && self.preview_primary.is_some()
            && self.preview_primary != self.position.selection.primary
        {
            self.preview_selection_pending();
        }
    }

    pub(super) fn reveal_git_file(&mut self, id: &str, height: u16) -> bool {
        if self.display.rows.iter().any(|row| row.id == id) {
            return true;
        }
        let anchors = self.item_anchors();
        let PageRows::Git(files) = &mut self.rows else {
            return false;
        };
        files.tree.reveal(id);
        self.set_git_file_rows(anchors, height);
        self.display.rows.iter().any(|row| row.id == id)
    }
}

impl Pages {
    #[cfg(test)]
    pub(crate) fn publish_git_worktree(
        &self,
        snapshot: GitWorktreeSnapshot,
    ) -> Option<GitWorktreeChange> {
        match self
            .transport
            .git_worktree
            .borrow_mut()
            .receive(&self.workspace, GitWorktreeUpdate::Snapshot(snapshot))
        {
            WorktreePublication::Applied(change) => Some(change),
            _ => None,
        }
    }

    pub(crate) fn receive_git_stage(
        &self,
        stage: GitStageUpdate,
        path: Option<&str>,
    ) -> StageWorktreePublication {
        let mut worktree = self.transport.git_worktree.borrow_mut();
        let comparison_version =
            path.and_then(|path| worktree.comparison_versions.get(path).copied());
        let update = stage.delta.map(GitWorktreeUpdate::Delta);
        let mut changes = GitWorktreeChanges::default();
        if let Some(update) = &update {
            changes.comparisons = worktree.comparison_changes(update);
            changes.comparisons.retain(|changed| path != Some(changed));
        }
        if (!self.workspace.is_empty() && stage.workspace.to_string_lossy() != self.workspace)
            || comparison_version.is_some_and(|scan| scan > stage.scan)
            || worktree.snapshot.as_ref().is_some_and(|current| {
                current.workspace != stage.workspace || current.scan > stage.scan
            })
        {
            return StageWorktreePublication::Revalidate(changes);
        }
        let version = WorktreeVersion {
            scan: stage.scan,
            line_counts: GitLineCountPhase::Pending,
        };
        if worktree
            .snapshot
            .as_ref()
            .is_some_and(|current| current.worktree != stage.worktree)
        {
            worktree.require(version);
            return StageWorktreePublication::Revalidate(changes);
        }
        if let Some(update) = update {
            match worktree.receive(&self.workspace, update) {
                WorktreePublication::Applied(change) => changes.inventory = Some(change),
                WorktreePublication::Current => {}
                WorktreePublication::Stale | WorktreePublication::Gap => {
                    return StageWorktreePublication::Revalidate(changes);
                }
            }
        } else if worktree
            .version()
            .is_none_or(|current| !current.covers(version))
        {
            worktree.require(version);
        }
        if let Some(path) = path {
            worktree.record_comparison_change(path, stage.scan);
        }
        StageWorktreePublication::Current {
            changes,
            comparison_already_invalidated: comparison_version == Some(stage.scan),
        }
    }

    pub(crate) fn awaiting_git_worktree(&self) -> bool {
        self.transport.git_worktree.borrow().required.is_some()
    }

    pub(crate) fn request_git_worktree(&self, subscription_id: u64) {
        self.transport.request_git_worktree(subscription_id);
    }

    pub(crate) fn refresh_git_files(&mut self) {
        let transport = Rc::clone(&self.transport);
        let worktree = transport.git_worktree.borrow();
        if let Some(snapshot) = &worktree.snapshot {
            self.apply_workspace_file_badges(snapshot.scan, &worktree.file_badges);
        }
        let Some(page) = self.stack.last_mut() else {
            return;
        };
        if !worktree.is_loaded() {
            if page.has_local_git_files() {
                page.rows = PageRows::default();
                page.display.rows.clear();
                page.measure_display();
                if let Some(subscription) = &mut page.subscription {
                    subscription.item_source_revision = None;
                }
            }
            return;
        }
        page.refresh_git_files(&worktree, self.height);
    }

    pub(super) fn apply_local_git_filter(&mut self, filter: &PathFilter) -> bool {
        let Some(page) = self.stack.last_mut() else {
            return false;
        };
        let PageRows::Git(files) = &mut page.rows else {
            return false;
        };
        files.filter = filter.clone();
        page.refresh_git_files(&self.transport.git_worktree.borrow(), self.height);
        true
    }

    pub(crate) fn git_items(&self) -> Option<SidebarItems> {
        let worktree = self.transport.git_worktree.borrow();
        Some(SidebarItems::from_entries(
            &worktree.snapshot.as_ref()?.entries,
        ))
    }

    pub(crate) fn git_sidebar_selection_has_changes(&self, side: DiffSide) -> bool {
        let Some(page) = self.stack.last() else {
            return false;
        };
        let worktree = self.transport.git_worktree.borrow();
        let Some(snapshot) = worktree.snapshot.as_ref() else {
            return false;
        };
        let selection = &page.position.selection;
        let ids = if selection.selected.is_empty() {
            selection.primary.as_slice()
        } else {
            &selection.selected
        };
        let mut paths = ids.iter().filter_map(|id| id.strip_prefix("file:"));
        !paths
            .clone()
            .any(|path| worktree.pending.contains_key(path))
            && paths.any(|path| {
                snapshot
                    .entries
                    .iter()
                    .any(|entry| entry.path == path && entry.has_changes(side))
            })
    }

    pub(crate) fn git_tree_command(&mut self, name: &str) -> bool {
        let Some(page) = self
            .stack
            .last_mut()
            .filter(|page| page.has_local_git_files())
        else {
            return false;
        };
        let direction = match name {
            "git.sidebar.left" | "git.left" => TreeNavigation::Left,
            "git.sidebar.right" | "git.right" => TreeNavigation::Right,
            _ => return false,
        };
        let anchors = page.item_anchors();
        let PageRows::Git(files) = &mut page.rows else {
            return false;
        };
        let selected = files
            .tree
            .navigate(direction, page.position.selection.primary.as_deref());
        page.set_git_file_rows(anchors, self.height);
        if let Some(id) = selected {
            self.select_git_sidebar_item(&id);
        }
        true
    }
}
