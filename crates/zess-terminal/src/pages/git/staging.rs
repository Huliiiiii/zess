use std::borrow::Cow;

use anyhow::{Result, ensure};
use zess_git::{
    GitEntry, StagingStatus, TrackedChange, WorktreeEntryStatus, mutation::FileMutation,
};
use zess_plugin::{BindingCommand, git_tree::ItemPath};
use zess_protocol::RequestId;

use super::*;

#[derive(PartialEq)]
enum StageSource {
    Command(RequestId),
    Document(u64),
    AwaitingScan(GitStatusRevision),
}

pub(super) struct PendingStage {
    source: StageSource,
    status: Option<WorktreeEntryStatus>,
    file_side: Option<DiffSide>,
}

fn single_entry<'a>(snapshot: &'a GitWorktreeSnapshot, path: &str) -> Option<&'a GitEntry> {
    let mut entries = snapshot.entries.iter().filter(|entry| entry.path == path);
    let entry = entries.next()?;
    entries.next().is_none().then_some(entry)
}

fn can_predict_status(entry: &GitEntry, head_known: bool) -> bool {
    // Undoing a rename or copy can change which paths appear. With changes on
    // both sides, the worktree can already match HEAD.
    !matches!(
        entry.status,
        WorktreeEntryStatus::Tracked {
            index: TrackedChange::Renamed | TrackedChange::Copied,
            ..
        }
    ) && (head_known || entry.staging_status() != StagingStatus::Both)
}

const fn staged_change(status: WorktreeEntryStatus) -> TrackedChange {
    use TrackedChange::{Added, Deleted, Modified, Unmodified};

    match status {
        WorktreeEntryStatus::Untracked => Added,
        WorktreeEntryStatus::Tracked {
            worktree: Deleted, ..
        } => Deleted,
        WorktreeEntryStatus::Tracked {
            index: Unmodified,
            worktree,
        } => worktree,
        WorktreeEntryStatus::Tracked { index, .. } => index,
        _ => Modified,
    }
}

fn file_status(status: WorktreeEntryStatus, side: DiffSide) -> WorktreeEntryStatus {
    use TrackedChange::{Added, Unmodified};

    let change = staged_change(status);
    match side {
        DiffSide::Staged => WorktreeEntryStatus::Tracked {
            index: change,
            worktree: Unmodified,
        },
        DiffSide::Unstaged if change == Added => WorktreeEntryStatus::Untracked,
        DiffSide::Unstaged => WorktreeEntryStatus::Tracked {
            index: Unmodified,
            worktree: change,
        },
    }
}

struct FileCommand<'a> {
    subscription_id: u64,
    input: &'a PageCommandInput,
    operation: FileMutation,
}

impl<'a> FileCommand<'a> {
    fn entries<'b>(
        &'b self,
        snapshot: &'b GitWorktreeSnapshot,
    ) -> impl Iterator<Item = &'b GitEntry> + Clone {
        let selection = &self.input.selection;
        let files_only = !(self.operation == FileMutation::Stage
            && ItemPath::sidebar_stage_directory(selection).is_some());
        snapshot
            .entries
            .iter()
            .filter(move |entry| selected(&entry.path, selection, files_only))
    }

    fn from_action(action: &'a CommandAction, catalog: Option<&BindingCatalog>) -> Option<Self> {
        let (target, kind, event) = match action {
            CommandAction::Invoke { target, name, .. } => {
                let BindingCommand::BufferEvent { kind, event } = catalog?.implementation(name)?
                else {
                    return None;
                };
                (target, kind, event)
            }
            CommandAction::Request {
                target,
                request: HostRequest::BufferEvent { kind, event, .. },
            } => (target, kind, event),
            _ => return None,
        };
        let CommandTarget::Page {
            subscription_id,
            input,
        } = target
        else {
            return None;
        };
        if kind.as_str() != "git-sidebar" {
            return None;
        }
        let operation = match event.as_str() {
            "stage" => FileMutation::Stage,
            "unstage" => FileMutation::Unstage,
            "discard" => FileMutation::Discard,
            _ => return None,
        };
        Some(Self {
            subscription_id: *subscription_id,
            input,
            operation,
        })
    }
}

fn selected(path: &str, selection: &ItemSelection, files_only: bool) -> bool {
    selection
        .selected_or_primary()
        .iter()
        .filter_map(|id| ItemPath::parse(id))
        .any(|item| (!files_only || matches!(item, ItemPath::File(_))) && item.contains_file(path))
}

impl GitWorktree {
    fn finish_stage(&mut self, source: &StageSource, scan: Option<GitStatusRevision>) -> bool {
        let current = self.version();
        let count = self.pending.len();
        let mut missing = None;
        self.pending.retain(|_, stage| {
            if &stage.source != source {
                return true;
            }
            if let Some(required) = scan
                && current.is_none_or(|version| version.scan < required)
            {
                stage.source = StageSource::AwaitingScan(required);
                missing = Some(required);
                return true;
            }
            false
        });
        if let Some(scan) = missing {
            self.require(WorktreeVersion {
                scan,
                line_counts: GitLineCountPhase::Pending,
            });
        }
        if self.pending.len() == count {
            return false;
        }
        self.items_revision += 1;
        true
    }

    pub(super) fn projected_entries<'a>(&self, entries: &'a [GitEntry]) -> Cow<'a, [GitEntry]> {
        if self.pending.is_empty() {
            return Cow::Borrowed(entries);
        }
        let mut entries = entries.to_vec();
        for entry in &mut entries {
            if let Some(status) = self.pending.get(&entry.path).and_then(|stage| stage.status) {
                entry.status = status;
            }
        }
        Cow::Owned(entries)
    }

    pub(super) fn settle_stages(&mut self, scan: GitStatusRevision) {
        let count = self.pending.len();
        self.pending.retain(|_, stage| match stage.source {
            StageSource::AwaitingScan(required) => scan < required,
            StageSource::Command(_) | StageSource::Document(_) => true,
        });
        if self.pending.len() != count {
            self.items_revision += 1;
        }
    }

    fn stage_files(&mut self, id: RequestId, command: &FileCommand<'_>) -> Result<bool> {
        let input = command.input;
        let operation = command.operation;
        let Some(snapshot) = &self.snapshot else {
            return Ok(false);
        };
        let entries = command.entries(snapshot);
        ensure!(
            !entries
                .clone()
                .any(|entry| self.pending.contains_key(&entry.path)),
            "wait for Git to finish updating the selected files"
        );
        if operation == FileMutation::Discard
            || input.item_source_revision != Some(ItemSourceRevision(snapshot.scan.get()))
            || entries
                .clone()
                .any(|entry| entry.staging_status() == StagingStatus::Conflict)
        {
            return Ok(false);
        }

        let side = match operation {
            FileMutation::Stage => DiffSide::Staged,
            FileMutation::Unstage => DiffSide::Unstaged,
            FileMutation::Discard => unreachable!(),
        };
        // A path removed from the index can also have an untracked entry.
        let mut targets = HashMap::new();
        for entry in entries {
            let (applies, _) = targets
                .entry(entry.path.as_str())
                .and_modify(|(_, entry)| *entry = None)
                .or_insert((false, Some(entry)));
            *applies |= entry.has_changes(operation.side());
        }
        let count = self.pending.len();
        for (path, (applies, entry)) in targets {
            if !applies {
                continue;
            }
            let status = entry
                .filter(|entry| can_predict_status(entry, false))
                .map(|entry| file_status(entry.status, side));
            self.pending.insert(
                path.into(),
                PendingStage {
                    source: StageSource::Command(id),
                    status,
                    file_side: status.map(|_| side),
                },
            );
        }
        Ok(self.pending.len() != count)
    }
}

impl Pages {
    pub(crate) fn stage_sources_ready(
        &self,
        action: &CommandAction,
        catalog: Option<&BindingCatalog>,
        documents: &Documents,
        reload_follows: impl Fn(u64) -> bool,
    ) -> bool {
        let Some(command) = FileCommand::from_action(action, catalog) else {
            return true;
        };
        if command.operation != FileMutation::Stage {
            return true;
        }
        let worktree = self.transport.git_worktree.borrow();
        let Some(snapshot) = &worktree.snapshot else {
            return true;
        };
        let paths = command
            .entries(snapshot)
            .filter(|entry| entry.has_changes(DiffSide::Unstaged))
            .map(|entry| entry.path.as_str());
        documents.workspace_sources_ready(&self.workspace, &paths, reload_follows)
    }

    pub(crate) fn writes_git_index(
        action: &CommandAction,
        catalog: Option<&BindingCatalog>,
    ) -> bool {
        match action {
            CommandAction::ApplyPagePatch { .. }
            | CommandAction::ApplyProjectChanges { .. }
            | CommandAction::StageWorktreeDeletion { .. } => true,
            _ => FileCommand::from_action(action, catalog)
                .is_some_and(|command| command.operation != FileMutation::Discard),
        }
    }

    pub(crate) fn project_document_stages(&self, documents: &Documents) {
        use TrackedChange::{Modified, Unmodified};
        let mut worktree = self.transport.git_worktree.borrow_mut();
        for (buffer, path, prediction) in documents.pending_stages() {
            let status = prediction.and_then(|prediction| {
                let previous = single_entry(worktree.snapshot.as_ref()?, path)?;
                if !can_predict_status(previous, prediction.head.is_some()) {
                    return None;
                }
                let index = if prediction.staged.changes.is_empty() && prediction.head.is_some() {
                    Unmodified
                } else {
                    staged_change(previous.status)
                };
                let unstaged = prediction.has_unstaged;
                Some(WorktreeEntryStatus::Tracked {
                    index,
                    worktree: if unstaged { Modified } else { Unmodified },
                })
            });
            worktree.pending.insert(
                path.into(),
                PendingStage {
                    source: StageSource::Document(buffer),
                    status,
                    file_side: None,
                },
            );
        }
        worktree.items_revision += 1;
    }

    pub(crate) fn finish_document_stage(
        &self,
        buffer: u64,
        scan: Option<GitStatusRevision>,
    ) -> bool {
        self.transport
            .git_worktree
            .borrow_mut()
            .finish_stage(&StageSource::Document(buffer), scan)
    }

    pub(crate) fn git_path_pending(&self, path: &str) -> bool {
        self.transport
            .git_worktree
            .borrow()
            .pending
            .contains_key(path)
    }

    pub(crate) fn pending_git_file_side(&self, path: &str) -> Option<DiffSide> {
        self.transport
            .git_worktree
            .borrow()
            .pending
            .get(path)?
            .file_side
    }

    pub(crate) fn git_sidebar_directory_has_changes(&self, side: DiffSide) -> bool {
        let Some(directory) = self
            .stack
            .last()
            .and_then(|page| ItemPath::sidebar_stage_directory(&page.position.selection))
        else {
            return false;
        };
        let worktree = self.transport.git_worktree.borrow();
        let Some(snapshot) = &worktree.snapshot else {
            return false;
        };
        !worktree
            .pending
            .keys()
            .any(|path| directory.contains_file(path))
            && snapshot
                .entries
                .iter()
                .any(|entry| entry.has_changes(side) && directory.contains_file(&entry.path))
    }

    fn next_unstaged_file(&self, selection: &ItemSelection) -> Option<String> {
        let PageRows::Git(files) = &self.stack.last()?.rows else {
            return None;
        };
        let worktree = self.transport.git_worktree.borrow();
        files
            .tree
            .next_unstaged_file(selection, |path| worktree.pending.contains_key(path))
    }

    pub(crate) fn skip_staged_files(&mut self) -> bool {
        if self.git_sidebar_selection_has_changes(DiffSide::Unstaged)
            || self.git_sidebar_directory_has_changes(DiffSide::Unstaged)
        {
            return false;
        }
        if let Some(page) = self.stack.last()
            && let Some(id) = self.next_unstaged_file(&page.position.selection)
        {
            self.select_git_sidebar_item(&id);
        }
        true
    }

    pub(crate) fn next_git_sidebar_file(
        &self,
        action: &CommandAction,
        catalog: Option<&BindingCatalog>,
    ) -> Option<(u64, String)> {
        let command = FileCommand::from_action(action, catalog)?;
        if command.operation != FileMutation::Stage
            || self.subscription() != Some(command.subscription_id)
        {
            return None;
        }
        let id = self.next_unstaged_file(&command.input.selection)?;
        Some((command.subscription_id, id))
    }

    pub(crate) fn begin_git_command(
        &self,
        id: RequestId,
        action: &CommandAction,
        catalog: Option<&BindingCatalog>,
        covers_file: Option<bool>,
    ) -> Result<bool> {
        let mut worktree = self.transport.git_worktree.borrow_mut();
        match action {
            CommandAction::ApplyProjectChanges { changes, .. } => {
                ensure!(
                    changes
                        .iter()
                        .all(|change| !worktree.pending.contains_key(change.path())),
                    "wait for Git to finish updating the selected files"
                );
                for change in changes {
                    worktree.pending.insert(
                        change.path().into(),
                        PendingStage {
                            source: StageSource::Command(id),
                            status: None,
                            file_side: None,
                        },
                    );
                }
                worktree.items_revision += 1;
                return Ok(true);
            }
            CommandAction::ApplyPagePatch {
                request:
                    zess_protocol::resource::PagePatch {
                        target: zess_git::DiffTarget { path, .. },
                        ..
                    },
                ..
            }
            | CommandAction::StageWorktreeDeletion { path, .. }
            | CommandAction::RestoreWorktreeDeletion { path, .. } => {
                ensure!(
                    !worktree.pending.contains_key(path),
                    "wait for Git to finish updating this file"
                );
                let Some(snapshot) = &worktree.snapshot else {
                    return Ok(false);
                };
                let entry =
                    single_entry(snapshot, path).filter(|entry| can_predict_status(entry, false));
                let file_side = entry.and_then(|_| match action {
                    CommandAction::StageWorktreeDeletion { selection: zess_git::DeletionSelection::File, .. } => Some(DiffSide::Staged),
                    CommandAction::ApplyPagePatch { request, .. } if covers_file == Some(true) => {
                        Some(match request.side {
                            DiffSide::Staged => DiffSide::Unstaged,
                            DiffSide::Unstaged => DiffSide::Staged,
                        })
                    }
                    _ => None,
                });
                let status = entry.and_then(|entry| {
                    if let Some(side) = file_side {
                        return Some(file_status(entry.status, side));
                    }
                    (covers_file == Some(false)).then(|| WorktreeEntryStatus::Tracked {
                        index: staged_change(entry.status),
                        worktree: TrackedChange::Modified,
                    })
                });
                worktree.pending.insert(
                    path.clone(),
                    PendingStage {
                        source: StageSource::Command(id),
                        status,
                        file_side,
                    },
                );
                worktree.items_revision += 1;
                return Ok(true);
            }
            _ => {}
        }
        let Some(command) = FileCommand::from_action(action, catalog) else {
            return Ok(false);
        };
        let changed = worktree.stage_files(id, &command)?;
        if changed {
            worktree.items_revision += 1;
        }
        Ok(changed)
    }

    pub(crate) fn finish_git_command(
        &self,
        id: RequestId,
        scan: Option<GitStatusRevision>,
    ) -> bool {
        self.transport
            .git_worktree
            .borrow_mut()
            .finish_stage(&StageSource::Command(id), scan)
    }
}
