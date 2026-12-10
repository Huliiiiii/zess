use std::sync::atomic::{AtomicU64, Ordering};

use anyhow::{Context, Result, bail, ensure};
use serde_json::Value;
use zess_git::{
    DiffSide, DiffTarget, GitEntry, GitStatusRevision, SelectedPath, StagingStatus,
    WorktreeEntryStatus,
    ignore::{IgnoreDestination, IgnoreRequest},
    mutation::{FileMutation, FileMutationRequest},
};
use zess_plugin::{
    HostRequest, ItemSelection, ItemSelectionSource, OperationCompletion, OperationResult,
    PluginInput, PluginOutput,
};

use super::{
    Event, GitView, ItemPath, LoadResult, Model, Page, Services, cancelled_operation,
    complete_operation, operation_failed,
};

fn selected_paths(selection: &ItemSelection, files_only: bool) -> Result<Vec<SelectedPath>> {
    let ids = if selection.selected.is_empty() {
        selection.primary.as_slice()
    } else {
        selection.selected.as_slice()
    };
    let mut paths = Vec::new();
    for id in ids {
        let (path, directory) = match ItemPath::parse(id) {
            Some(ItemPath::File(path)) => (path, false),
            Some(ItemPath::Directory(_)) if files_only => continue,
            Some(ItemPath::Directory(path)) => (path, true),
            None => bail!("Selected path is unavailable: {id}"),
        };
        paths.push(SelectedPath {
            path: path.into(),
            directory,
        });
    }
    if files_only && paths.is_empty() {
        bail!("Select a Git file");
    }
    Ok(paths)
}

fn entry_matches_path(entry: &GitEntry, path: &SelectedPath) -> bool {
    if path.directory {
        entry
            .path
            .strip_prefix(&path.path)
            .is_some_and(|suffix| suffix.starts_with('/'))
    } else {
        entry.path == path.path
    }
}

fn ensure_paths_available(paths: &[SelectedPath], entries: &[GitEntry]) -> Result<()> {
    for path in paths {
        ensure!(
            entries.iter().any(|entry| entry_matches_path(entry, path)),
            "Selected path is unavailable: {}",
            path.path
        );
    }
    Ok(())
}

enum MutationOperation {
    Files {
        operation: FileMutation,
        paths: Vec<String>,
    },
    Ignore(IgnoreDestination),
}

pub(super) struct RunningMutation {
    pub(super) task: zess_services::FileMutationTask,
    operation: MutationOperation,
    operation_id: Option<String>,
}

impl RunningMutation {
    pub(super) fn poll(
        &mut self,
        services: &Services,
    ) -> Option<(PluginOutput, Option<GitStatusRevision>)> {
        let result = self.task.poll()?;
        let operation_id = self.operation_id.take();
        if matches!(
            self.operation,
            MutationOperation::Ignore(_)
                | MutationOperation::Files {
                    operation: FileMutation::Discard,
                    ..
                }
        ) {
            services.borrow_mut().invalidate_fs();
        }
        let mut output = PluginOutput {
            changed: true,
            ..PluginOutput::default()
        };
        let mut checkpoint = None;
        match result {
            Ok(write) => {
                complete_operation(operation_id, OperationResult::Completed, &mut output);
                match &write.git_worktree {
                    Ok(snapshot) => {
                        let mut snapshot = snapshot.clone();
                        let affected = match &self.operation {
                            MutationOperation::Files { paths, .. } => Some(paths.as_slice()),
                            MutationOperation::Ignore(_) => None,
                        };
                        if let Err(error) = services
                            .borrow_mut()
                            .observe_git_write(&mut snapshot, affected)
                        {
                            output.requests.push(HostRequest::Error {
                                error: zess_error::ErrorReport::capture(&error),
                            });
                        }
                        checkpoint = Some(snapshot.scan);
                    }
                    Err(error) => output.requests.push(HostRequest::Error {
                        error: zess_error::ErrorReport::capture(error),
                    }),
                }
                if let MutationOperation::Ignore(destination) = &self.operation {
                    let text = match destination {
                        IgnoreDestination::Repository => "Ignore rules added to .gitignore",
                        IgnoreDestination::Local => {
                            "Ignore rules added to repository-local info/exclude"
                        }
                    };
                    output
                        .requests
                        .push(HostRequest::Message { text: text.into() });
                }
            }
            Err(error) => operation_failed(
                operation_id,
                zess_error::ErrorReport::capture(error),
                &mut output,
            ),
        }
        Some((output, checkpoint))
    }
}

pub(super) enum MutationState {
    Idle {
        epoch: u64,
    },
    Writing {
        epoch: u64,
        mutation: RunningMutation,
    },
    RefreshingStatus {
        epoch: u64,
        paths: Option<Vec<String>>,
        checkpoint: Option<GitStatusRevision>,
    },
}

impl Default for MutationState {
    fn default() -> Self {
        Self::Idle { epoch: 0 }
    }
}

impl MutationState {
    pub(super) const fn epoch(&self) -> u64 {
        match self {
            Self::Idle { epoch }
            | Self::Writing { epoch, .. }
            | Self::RefreshingStatus { epoch, .. } => *epoch,
        }
    }

    fn start(
        &mut self,
        operation: MutationOperation,
        operation_id: Option<String>,
        output: &mut PluginOutput,
        start_task: impl FnOnce() -> Result<zess_services::FileMutationTask>,
    ) {
        let Self::Idle { epoch } = self else {
            operation_failed(
                operation_id,
                zess_error::ErrorReport::message("Git status changed; retry the file operation"),
                output,
            );
            return;
        };
        match start_task() {
            Ok(task) => {
                *self = Self::Writing {
                    epoch: *epoch,
                    mutation: RunningMutation {
                        task,
                        operation,
                        operation_id,
                    },
                }
            }
            Err(error) => operation_failed(
                operation_id,
                zess_error::ErrorReport::capture(&error),
                output,
            ),
        }
    }

    fn start_files(
        &mut self,
        services: &Services,
        request: FileMutationRequest,
        operation_id: Option<String>,
        output: &mut PluginOutput,
    ) {
        let operation = MutationOperation::Files {
            operation: request.operation,
            paths: request
                .entries
                .iter()
                .flat_map(|entry| {
                    std::iter::once(entry.path.as_str())
                        .chain(request.operation.affected_original_path(entry))
                })
                .map(str::to_owned)
                .collect(),
        };
        self.start(operation, operation_id, output, || {
            services.borrow().start_file_mutation(request)
        });
    }

    pub(super) fn poll(&mut self, services: &Services) -> Option<PluginOutput> {
        let Self::Writing { epoch, mutation } = self else {
            return None;
        };
        let (output, checkpoint) = mutation.poll(services)?;
        let paths = match &mut mutation.operation {
            MutationOperation::Files { paths, .. } => Some(std::mem::take(paths)),
            MutationOperation::Ignore(_) => None,
        };
        *self = Self::RefreshingStatus {
            epoch: *epoch + 1,
            paths,
            checkpoint,
        };
        Some(output)
    }

    pub(super) fn status_settled(&mut self) {
        if let Self::RefreshingStatus { epoch, .. } = self {
            *self = Self::Idle { epoch: *epoch };
        }
    }
}

pub(super) enum SelectedMutation {
    Files(FileMutationRequest),
    AfterWrite {
        operation: FileMutation,
        targets: Vec<DiffTarget>,
    },
    Ignore(IgnoreRequest),
}

#[derive(Clone, Copy)]
enum FileAction {
    Explicit(FileMutation),
    ToggleStage,
}

#[derive(Clone, Copy)]
enum MutationAction {
    Files(FileAction),
    Ignore(IgnoreDestination),
}

impl MutationAction {
    const fn for_event(page: Page, event: Event) -> Option<Self> {
        match (page, event) {
            (Page::Changes | Page::Sidebar, Event::Stage) => {
                Some(Self::Files(FileAction::Explicit(FileMutation::Stage)))
            }
            (Page::Changes | Page::Sidebar, Event::Unstage) => {
                Some(Self::Files(FileAction::Explicit(FileMutation::Unstage)))
            }
            (Page::Changes | Page::Sidebar, Event::Discard) => {
                Some(Self::Files(FileAction::Explicit(FileMutation::Discard)))
            }
            (Page::Sidebar, Event::ApplyFiles) => Some(Self::Files(FileAction::ToggleStage)),
            (Page::Changes, Event::Ignore) => Some(Self::Ignore(IgnoreDestination::Repository)),
            (Page::Changes, Event::Exclude) => Some(Self::Ignore(IgnoreDestination::Local)),
            _ => None,
        }
    }

    fn select(self, page: Page, model: &Model, input: &PluginInput) -> Result<SelectedMutation> {
        if let ItemSelectionSource::PageCommand(revision) = input.item_selection_source {
            ensure!(
                revision.is_some() && revision == model.item_source_revision(),
                "Git status changed; select the files again"
            );
        }
        ensure!(
            matches!(model.result, LoadResult::Ready | LoadResult::Partial),
            "Cannot change files while Git status is unavailable"
        );
        let paths = selected_paths(&input.selection, page == Page::Sidebar)?;
        ensure_paths_available(&paths, model.entries())?;
        let action = match self {
            Self::Files(action) => action,
            Self::Ignore(destination) => {
                return Ok(SelectedMutation::Ignore(IgnoreRequest {
                    destination,
                    paths,
                }));
            }
        };

        let mut entries = model
            .entries()
            .iter()
            .filter(|entry| paths.iter().any(|path| entry_matches_path(entry, path)))
            .collect::<Vec<_>>();
        ensure!(
            entries
                .iter()
                .all(|entry| entry.staging_status() != StagingStatus::Conflict),
            "Cannot change a selection containing unresolved conflicts"
        );
        let operation = match action {
            FileAction::Explicit(operation) => operation,
            FileAction::ToggleStage => {
                if entries
                    .iter()
                    .any(|entry| entry.has_changes(DiffSide::Unstaged))
                {
                    FileMutation::Stage
                } else {
                    FileMutation::Unstage
                }
            }
        };
        let side = operation.side();
        let has_selected_side = entries.iter().any(|entry| entry.has_changes(side));
        if !has_selected_side
            && matches!(model.mutation, MutationState::RefreshingStatus { .. })
            && matches!(
                action,
                FileAction::Explicit(FileMutation::Stage | FileMutation::Unstage)
            )
        {
            // An index write just finished. Wait for its side to appear on the
            // selected files, keeping their paths and rename sources fixed.
            return Ok(SelectedMutation::AfterWrite {
                operation,
                targets: entries
                    .into_iter()
                    .map(|entry| DiffTarget {
                        path: entry.path.clone(),
                        original_path: entry.original_path.clone(),
                    })
                    .collect(),
            });
        }
        ensure!(has_selected_side, "No changes on the selected side");
        entries.retain(|entry| entry.has_changes(side));
        Ok(SelectedMutation::Files(FileMutationRequest {
            operation,
            entries: entries.into_iter().cloned().collect(),
        }))
    }
}

fn files_after_write(
    operation: FileMutation,
    targets: Vec<DiffTarget>,
    status: &[GitEntry],
) -> Result<FileMutationRequest> {
    let mut entries = Vec::new();
    for target in targets {
        let entry = status
            .iter()
            .find(|entry| entry.path == target.path && entry.original_path == target.original_path)
            .with_context(|| format!("Git changes changed; select {} again", target.path))?;
        if entry.has_changes(operation.side()) {
            entries.push(entry.clone());
        }
    }
    ensure!(!entries.is_empty(), "No changes on the selected side");
    Ok(FileMutationRequest { operation, entries })
}

pub(super) struct QueuedMutation {
    selection: SelectedMutation,
    operation_id: Option<String>,
}

pub(super) struct DiscardConfirmation {
    operation_id: Option<String>,
    token: String,
    purpose: String,
    epoch: u64,
    request: FileMutationRequest,
}

impl DiscardConfirmation {
    fn new(operation_id: Option<String>, epoch: u64, request: FileMutationRequest) -> Self {
        let mut tracked = Vec::new();
        let mut untracked = Vec::new();
        for entry in &request.entries {
            let path = format!("{:?}", entry.path);
            if entry.status == WorktreeEntryStatus::Untracked {
                untracked.push(path);
            } else {
                tracked.push(path);
            }
        }
        let mut actions = Vec::new();
        if !tracked.is_empty() {
            actions.push(format!(
                "Restore working tree from index: {}",
                tracked.join(", ")
            ));
        }
        if !untracked.is_empty() {
            actions.push(format!("Delete untracked files: {}", untracked.join(", ")));
        }
        let purpose = format!("{}. Type yes to confirm", actions.join("; "));
        let token = operation_id.clone().unwrap_or_else(|| {
            static NEXT_CONFIRMATION: AtomicU64 = AtomicU64::new(1);
            format!(
                "git-discard:{}",
                NEXT_CONFIRMATION.fetch_add(1, Ordering::Relaxed)
            )
        });
        Self {
            operation_id,
            token,
            purpose,
            epoch,
            request,
        }
    }
}

pub(super) enum MutationCommand<'a> {
    Select {
        selection: Result<SelectedMutation>,
        operation_id: Option<String>,
    },
    Confirm(&'a Value),
}

#[derive(Default)]
pub(super) enum MutationIntent {
    #[default]
    Idle,
    WaitingForStatus(QueuedMutation),
    ConfirmingDiscard(DiscardConfirmation),
}

impl MutationIntent {
    pub(super) fn cancel(self) -> Option<OperationCompletion> {
        let operation_id = match self {
            Self::Idle => None,
            Self::WaitingForStatus(pending) => pending.operation_id,
            Self::ConfirmingDiscard(pending) => pending.operation_id,
        };
        operation_id.map(cancelled_operation)
    }

    pub(super) fn capture<'a>(
        &self,
        page: Page,
        event: Event,
        input: &'a PluginInput,
        model: &Model,
    ) -> Option<MutationCommand<'a>> {
        if event == Event::LayerResult && matches!(page, Page::Changes | Page::Sidebar) {
            return Some(MutationCommand::Confirm(&input.argument));
        }
        let action = MutationAction::for_event(page, event)?;
        let selection = if matches!(model.mutation, MutationState::Writing { .. })
            || !matches!(self, Self::Idle)
        {
            Err(anyhow::anyhow!(match action {
                MutationAction::Ignore(_) => "Wait for the current Git file operation to finish",
                MutationAction::Files(_) => "Git file operation is running",
            }))
        } else {
            action.select(page, model, input)
        };
        Some(MutationCommand::Select {
            selection,
            operation_id: input.context.operation_id.clone(),
        })
    }

    fn queue(
        &mut self,
        selection: Result<SelectedMutation>,
        operation_id: Option<String>,
        output: &mut PluginOutput,
    ) {
        match selection {
            Ok(selection) => {
                output.pending_operations.extend(operation_id.clone());
                *self = Self::WaitingForStatus(QueuedMutation {
                    selection,
                    operation_id,
                });
            }
            Err(error) => operation_failed(
                operation_id,
                zess_error::ErrorReport::capture(&error),
                output,
            ),
        }
    }

    fn advance(&mut self, services: &Services, model: &mut Model, output: &mut PluginOutput) {
        if !matches!(model.mutation, MutationState::Idle { .. }) {
            return;
        }
        let QueuedMutation {
            selection,
            operation_id,
        } = match std::mem::take(self) {
            Self::WaitingForStatus(pending) => pending,
            previous => {
                *self = previous;
                return;
            }
        };
        if !matches!(model.result, LoadResult::Ready | LoadResult::Partial) {
            operation_failed(
                operation_id,
                zess_error::ErrorReport::message(
                    "Cannot change files while Git status is unavailable",
                ),
                output,
            );
            return;
        }
        match selection {
            SelectedMutation::Files(request) if request.operation == FileMutation::Discard => {
                let pending =
                    DiscardConfirmation::new(operation_id, model.mutation.epoch(), request);
                output.requests.push(HostRequest::MiniBuffer {
                    purpose: pending.purpose.clone(),
                    text: String::new(),
                    mode: zess_plugin::MiniBufferMode::Text,
                    key_scope: None,
                    confirmation: Some(pending.token.clone()),
                });
                *self = Self::ConfirmingDiscard(pending);
            }
            SelectedMutation::Files(request) => {
                model
                    .mutation
                    .start_files(services, request, operation_id, output);
            }
            SelectedMutation::AfterWrite { operation, targets } => {
                match files_after_write(operation, targets, model.entries()) {
                    Ok(request) => {
                        model
                            .mutation
                            .start_files(services, request, operation_id, output);
                    }
                    Err(error) => operation_failed(
                        operation_id,
                        zess_error::ErrorReport::capture(&error),
                        output,
                    ),
                }
            }
            SelectedMutation::Ignore(request) => {
                if let Err(error) = ensure_paths_available(&request.paths, model.entries()) {
                    operation_failed(
                        operation_id,
                        zess_error::ErrorReport::capture(&error),
                        output,
                    );
                    return;
                }
                let operation = MutationOperation::Ignore(request.destination);
                model.mutation.start(operation, operation_id, output, || {
                    services.borrow().start_ignore(request)
                });
            }
        }
    }

    fn submit_confirmation(
        &mut self,
        services: &Services,
        response: &Value,
        state: &mut MutationState,
        output: &mut PluginOutput,
    ) -> Result<Option<OperationCompletion>> {
        let confirmation = response["confirmation"].as_str();
        let pending = match std::mem::take(self) {
            Self::ConfirmingDiscard(pending)
                if response["purpose"] == pending.purpose
                    && confirmation == Some(pending.token.as_str()) =>
            {
                pending
            }
            previous => {
                *self = previous;
                if confirmation.is_none() && !matches!(self, Self::ConfirmingDiscard(_)) {
                    return Ok(None);
                }
                bail!("Git discard confirmation expired; run discard again");
            }
        };
        let confirmed = response["cancelled"] != true
            && response["text"]
                .as_str()
                .is_some_and(|text| text.trim() == "yes");
        if !confirmed {
            return Ok(pending.operation_id.map(cancelled_operation));
        }
        if matches!(state, MutationState::Idle { epoch } if *epoch == pending.epoch) {
            state.start_files(services, pending.request, pending.operation_id, output);
        } else {
            operation_failed(
                pending.operation_id,
                zess_error::ErrorReport::message("Git status changed; retry the file operation"),
                output,
            );
        }
        Ok(None)
    }
}

pub(super) fn finish_mutation_update(
    view: &mut GitView,
    model: &mut Model,
    command: Option<MutationCommand<'_>>,
    services: &Services,
    output: &mut PluginOutput,
    completions: &mut Vec<OperationCompletion>,
) -> Result<()> {
    match command {
        Some(MutationCommand::Select {
            selection,
            operation_id,
        }) => {
            view.mutation.queue(selection, operation_id, output);
        }
        Some(MutationCommand::Confirm(response)) => {
            completions.extend(view.mutation.submit_confirmation(
                services,
                response,
                &mut model.mutation,
                output,
            )?);
        }
        None => {}
    }
    if view.load.is_none() {
        view.mutation.advance(services, model, output);
    }
    Ok(())
}
