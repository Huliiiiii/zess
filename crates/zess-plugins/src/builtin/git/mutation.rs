use std::sync::atomic::{AtomicU64, Ordering};

use anyhow::{Context, Result, bail, ensure};
use serde_json::Value;
use zess_git::{
    DiffTarget, FileStatus, GitEntry, GitStatusRevision, SelectedPath, StagingStatus,
    WorktreeEntryStatus,
    ignore::{IgnoreDestination, IgnoreRequest},
    mutation::{FileMutation, FileMutationRequest},
};
use zess_plugin::{
    HostRequest, ItemSelection, ItemSelectionSource, OperationCompletion, OperationResult,
    PluginHost, PluginInput, PluginOutput,
};

use super::{
    Event, GitView, ItemPath, LoadResult, Services, SidebarModel, SidebarView, cancelled_operation,
    complete_operation, operation_failed,
};

fn selected_paths(selection: &ItemSelection, files_only: bool) -> Result<Vec<SelectedPath>> {
    let mut paths = Vec::new();
    for id in selection.selected_or_primary() {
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
    let item = if path.directory {
        ItemPath::Directory(&path.path)
    } else {
        ItemPath::File(&path.path)
    };
    item.contains_file(&entry.path)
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
                let outcome = match (&self.operation, checkpoint) {
                    (
                        MutationOperation::Files {
                            operation: FileMutation::Stage | FileMutation::Unstage,
                            ..
                        },
                        Some(scan),
                    ) => OperationResult::GitUpdated { scan },
                    _ => OperationResult::Completed,
                };
                complete_operation(operation_id, outcome, &mut output);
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
        host: &mut dyn PluginHost,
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
            if request.operation == FileMutation::Stage {
                for entry in &request.entries {
                    if entry.file_status() != FileStatus::Deleted {
                        host.save_workspace_document(&entry.path)?;
                    }
                }
            }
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
enum MutationAction {
    Files(FileMutation),
    Ignore(IgnoreDestination),
}

impl MutationAction {
    const fn for_event(event: Event) -> Option<Self> {
        match event {
            Event::Stage => Some(Self::Files(FileMutation::Stage)),
            Event::Unstage => Some(Self::Files(FileMutation::Unstage)),
            Event::Discard => Some(Self::Files(FileMutation::Discard)),
            Event::Ignore => Some(Self::Ignore(IgnoreDestination::Repository)),
            Event::Exclude => Some(Self::Ignore(IgnoreDestination::Local)),
            _ => None,
        }
    }

    fn select(self, model: &SidebarModel, input: &PluginInput) -> Result<SelectedMutation> {
        if let ItemSelectionSource::PageCommand(revision) = input.item_selection_source {
            ensure!(
                revision.is_some() && revision == model.item_source_revision(),
                "Git status changed; select the files again"
            );
        }
        ensure!(
            matches!(model.list.result, LoadResult::Ready | LoadResult::Partial),
            "Cannot change files while Git status is unavailable"
        );
        let files_only = match self {
            Self::Files(FileMutation::Stage) | Self::Ignore(_) => {
                ItemPath::sidebar_stage_directory(&input.selection).is_none()
            }
            Self::Files(FileMutation::Unstage | FileMutation::Discard) => true,
        };
        let paths = selected_paths(&input.selection, files_only)?;
        ensure_paths_available(&paths, model.entries())?;
        let operation = match self {
            Self::Files(operation) => operation,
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
        let side = operation.side();
        let has_selected_side = entries.iter().any(|entry| entry.has_changes(side));
        if !has_selected_side
            && matches!(model.mutation, MutationState::RefreshingStatus { .. })
            && matches!(operation, FileMutation::Stage | FileMutation::Unstage)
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
        let mut actions = Vec::new();
        for entry in &request.entries {
            let path = format!("{:?}", entry.path);
            if let Some(source) = FileMutation::Discard.affected_original_path(entry) {
                actions.push(format!(
                    "Restore {source:?} from the index and permanently delete the untracked file {path}"
                ));
            } else if entry.status == WorktreeEntryStatus::Untracked {
                untracked.push(path);
            } else {
                tracked.push(path);
            }
        }
        if !tracked.is_empty() {
            actions.push(format!(
                "Discard file changes (restore from index): {}",
                tracked.join(", ")
            ));
        }
        if !untracked.is_empty() {
            actions.push(format!("Delete untracked files: {}", untracked.join(", ")));
        }
        let purpose = actions.join("; ");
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
        event: Event,
        input: &'a PluginInput,
        model: &SidebarModel,
    ) -> Option<MutationCommand<'a>> {
        if event == Event::LayerResult {
            return Some(MutationCommand::Confirm(&input.argument));
        }
        let action = MutationAction::for_event(event)?;
        let selection = if matches!(model.mutation, MutationState::Writing { .. })
            || !matches!(self, Self::Idle)
        {
            Err(anyhow::anyhow!(match action {
                MutationAction::Ignore(_) => "Wait for the current Git file operation to finish",
                MutationAction::Files(_) => "Git file operation is running",
            }))
        } else {
            action.select(model, input)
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

    fn advance(
        &mut self,
        services: &Services,
        model: &mut SidebarModel,
        output: &mut PluginOutput,
        host: &mut dyn PluginHost,
    ) {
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
        if !matches!(model.list.result, LoadResult::Ready | LoadResult::Partial) {
            operation_failed(
                operation_id,
                zess_error::ErrorReport::message(
                    "Cannot change files while Git status is unavailable",
                ),
                output,
            );
            return;
        }
        let request = match selection {
            SelectedMutation::Files(request) => Ok(request),
            SelectedMutation::AfterWrite { operation, targets } => {
                files_after_write(operation, targets, model.entries())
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
                return;
            }
        };
        match request {
            Ok(request) if request.operation == FileMutation::Discard => {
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
            Ok(request) => {
                model
                    .mutation
                    .start_files(services, request, operation_id, output, host);
            }
            Err(error) => operation_failed(
                operation_id,
                zess_error::ErrorReport::capture(&error),
                output,
            ),
        }
    }

    fn submit_confirmation(
        &mut self,
        services: &Services,
        response: &Value,
        state: &mut MutationState,
        output: &mut PluginOutput,
        host: &mut dyn PluginHost,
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
        if response["cancelled"] != false || response["text"] != "" {
            return Ok(pending.operation_id.map(cancelled_operation));
        }
        if matches!(state, MutationState::Idle { epoch } if *epoch == pending.epoch) {
            state.start_files(
                services,
                pending.request,
                pending.operation_id,
                output,
                host,
            );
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
    view: &mut GitView<SidebarView>,
    model: &mut SidebarModel,
    command: Option<MutationCommand<'_>>,
    services: &Services,
    output: &mut PluginOutput,
    completions: &mut Vec<OperationCompletion>,
    host: &mut dyn PluginHost,
) -> Result<()> {
    match command {
        Some(MutationCommand::Select {
            selection,
            operation_id,
        }) => {
            view.state.mutation.queue(selection, operation_id, output);
        }
        Some(MutationCommand::Confirm(response)) => {
            completions.extend(view.state.mutation.submit_confirmation(
                services,
                response,
                &mut model.mutation,
                output,
                host,
            )?);
        }
        None => {}
    }
    if view.load.is_none() {
        view.state.mutation.advance(services, model, output, host);
    }
    Ok(())
}
