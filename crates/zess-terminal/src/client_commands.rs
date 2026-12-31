use std::collections::{HashMap, HashSet, VecDeque};

use anyhow::{Context, Result};
use zess_git::mutation::{CommitCommand, GitCommand};
use zess_ipc::framing;
use zess_plugin::HostRequest;
use zess_protocol::{
    ClientActionKind, ClientMessage, CodeActionMenuId, CommandAction, CommandOutcome,
    CommandTarget, MAX_INPUT_BYTES, OperationResult, RequestId, ServerInstanceId, ServerMessage,
    editor_events::EventSource,
};

use super::{
    ClientConnection, ClientUiState, Connection, ReceivedInput, RemoteStateCache,
    documents::LanguageSource, pages::PendingFileEdit, workbench,
};

pub(crate) enum DeferredInput {
    Edit(
        zess_protocol::workspace_view::DocumentPane,
        workbench::FileEdit,
    ),
    Event(ReceivedInput),
}

enum FileRequest {
    AwaitingAcceptance(VecDeque<ReceivedInput>),
    Accepted(VecDeque<ReceivedInput>),
    Inactive,
}

pub(super) enum OperationCompletion {
    None,
    FinishFileLayer,
    Theme,
    PublishReview,
    GitSidebarStage {
        subscription_id: u64,
        next_file: String,
    },
    PageCommand {
        source_item: Option<crate::pages::ItemJumpOrigin>,
        _edit: Option<PendingFileEdit>,
    },
    SavePage {
        model: zess_protocol::resource::PageId,
    },
    GitPatch,
    WorkspaceAction {
        id: u64,
        acknowledged_change: Option<ClientActionKind>,
    },
    PagePrompt {
        _edit: Option<PendingFileEdit>,
        subscription_id: u64,
        purpose: String,
    },
    OpenDocument {
        view_id: u64,
    },
    DocumentJump(workbench::JumpSource),
    DiscardScratch {
        buffer_id: u64,
    },
    Reload {
        buffer_id: u64,
    },
}

impl OperationCompletion {
    pub(super) fn for_action(action: &CommandAction, workbench: &workbench::Workbench) -> Self {
        match action {
            CommandAction::SetTheme { .. } => Self::Theme,
            CommandAction::PublishReview { .. } => Self::PublishReview,
            CommandAction::ClosePageDocument { buffer_id, .. }
                if workbench
                    .file_layer()
                    .is_some_and(|pane| pane.buffer_id == *buffer_id) =>
            {
                Self::FinishFileLayer
            }
            CommandAction::SavePage { model } => Self::SavePage { model: *model },
            CommandAction::ApplyPagePatch { .. } | CommandAction::StageWorktreeDeletion { .. } => {
                Self::GitPatch
            }
            CommandAction::PagePrompt {
                subscription_id,
                purpose,
                ..
            } => Self::PagePrompt {
                _edit: workbench
                    .pages
                    .track_file_edit(action, workbench.editor.catalog()),
                subscription_id: *subscription_id,
                purpose: purpose.clone(),
            },
            CommandAction::Invoke {
                target:
                    CommandTarget::Page {
                        input,
                        subscription_id,
                    },
                ..
            }
            | CommandAction::Request {
                target:
                    CommandTarget::Page {
                        input,
                        subscription_id,
                    },
                ..
            } => {
                if let Some((subscription_id, next_file)) = workbench.next_git_sidebar_file(action)
                {
                    Self::GitSidebarStage {
                        subscription_id,
                        next_file,
                    }
                } else {
                    Self::PageCommand {
                        source_item: workbench
                            .page_command_origin(*subscription_id, &input.selection),
                        _edit: workbench
                            .pages
                            .track_file_edit(action, workbench.editor.catalog()),
                    }
                }
            }
            CommandAction::DiscardDocument { buffer_id } => Self::Reload {
                buffer_id: *buffer_id,
            },
            CommandAction::DiscardScratch { buffer_id, .. } => Self::DiscardScratch {
                buffer_id: *buffer_id,
            },
            _ => Self::None,
        }
    }

    pub(super) fn not_submitted(
        &self,
        workbench: &mut workbench::Workbench,
        interaction: u64,
        reason: &str,
    ) {
        match self {
            Self::Theme => {
                workbench.editor.finish_theme_preview(interaction);
            }
            Self::SavePage { model } => workbench.stack_page_saved(*model, false),
            Self::PublishReview => workbench.review_result(false),
            Self::PagePrompt {
                subscription_id,
                purpose,
                ..
            } => workbench.page_prompt_result(
                *subscription_id,
                purpose,
                &CommandOutcome::Failed {
                    error: zess_error::ErrorReport::message(reason),
                },
            ),
            Self::DiscardScratch { buffer_id } => workbench.scratch_discard_result(*buffer_id),
            Self::Reload { buffer_id } => workbench.documents.cancel_queued_reload(*buffer_id),
            Self::None
            | Self::FinishFileLayer
            | Self::GitPatch
            | Self::GitSidebarStage { .. }
            | Self::PageCommand { .. }
            | Self::WorkspaceAction { .. }
            | Self::OpenDocument { .. }
            | Self::DocumentJump(_) => {}
        }
    }
}

struct QueuedCommand {
    interaction: u64,
    scope: CommandScope,
    action: QueuedAction,
}

#[expect(
    clippy::large_enum_variant,
    reason = "Queue entries carry the command and its completion together until submission, avoiding a separate allocation for each command."
)]
enum QueuedAction {
    Command(CommandAction, OperationCompletion),
    Format(LanguageSource),
    Script(workbench::PendingScript),
    Reload(u64),
}

impl QueuedAction {
    fn prepare(
        self,
        workbench: &mut workbench::Workbench,
        state: &zess_protocol::SessionSnapshot,
        ui: &mut ClientUiState,
    ) -> Option<(CommandAction, OperationCompletion)> {
        Some(match self {
            Self::Command(action, completion) => (action, completion),
            Self::Script(script) => {
                let Some(action) = script.prepare(&workbench.documents) else {
                    ui.show_notice("Script command cancelled because the source document changed");
                    return None;
                };
                (action, OperationCompletion::None)
            }
            Self::Format(source) => {
                let buffer_id = source.pane.buffer_id;
                let Some(version) = workbench
                    .documents
                    .synchronized_version(buffer_id)
                    .filter(|_| workbench.format_source(state) == Some(source))
                else {
                    ui.show_notice("Formatting cancelled because the source document changed");
                    return None;
                };
                (
                    CommandAction::FormatDocument { buffer_id, version },
                    OperationCompletion::None,
                )
            }
            Self::Reload(buffer_id) => match workbench.documents.reload_action(buffer_id) {
                Ok(action) => (action, OperationCompletion::Reload { buffer_id }),
                Err(error) => {
                    workbench.documents.cancel_queued_reload(buffer_id);
                    ui.show_error(zess_error::ErrorReport::capture(&error));
                    return None;
                }
            },
        })
    }
}

enum CommandScope {
    Workspace,
    WorkspaceEdit(Option<CodeActionMenuId>),
    Commit {
        _reservation: crate::documents::CommitReservation,
        file_request: FileRequest,
    },
    Document(u64),
    Independent,
}

impl CommandScope {
    fn for_action(action: &CommandAction, workbench: &workbench::Workbench) -> Self {
        match action {
            CommandAction::Request {
                request: HostRequest::Action { name, argument },
                ..
            } if name == "git"
                && let Some(args) = argument["argument"].as_str()
                && let Ok(GitCommand::Commit(commit)) = args.parse::<GitCommand>() =>
            {
                Self::Commit {
                    _reservation: workbench.documents.reserve_index_for_commit(),
                    file_request: match commit {
                        CommitCommand::Edit { .. } => {
                            FileRequest::AwaitingAcceptance(VecDeque::new())
                        }
                        CommitCommand::AmendNoEdit => FileRequest::Inactive,
                    },
                }
            }
            CommandAction::ApplyCodeAction { menu, .. } => CommandScope::WorkspaceEdit(Some(*menu)),
            CommandAction::ProjectHistory { .. } | CommandAction::FormatDocument { .. } => {
                CommandScope::WorkspaceEdit(None)
            }
            CommandAction::ClientExit { .. }
            | CommandAction::ForceClientExit { .. }
            | CommandAction::StopSession { .. } => CommandScope::Workspace,
            CommandAction::Request {
                request: HostRequest::Action { name, .. },
                ..
            } if matches!(
                name.as_str(),
                "open" | "new" | "config-reload" | "buffers" | "git"
            ) =>
            {
                CommandScope::Independent
            }
            CommandAction::Invoke { target, .. }
            | CommandAction::Request { target, .. }
            | CommandAction::SetTheme { target, .. } => match target {
                CommandTarget::View { buffer_id, .. } | CommandTarget::Document { buffer_id } => {
                    CommandScope::Document(*buffer_id)
                }
                CommandTarget::Page { .. } => CommandScope::Independent,
            },
            CommandAction::Observe {
                source: EventSource::View { buffer_id, .. },
                ..
            }
            | CommandAction::CloseBuffer { buffer_id, .. }
            | CommandAction::ClosePageDocument { buffer_id, .. }
            | CommandAction::DiscardDocument { buffer_id }
            | CommandAction::DiscardScratch { buffer_id, .. }
            | CommandAction::ReloadDocument { buffer_id, .. }
            | CommandAction::GotoDefinition { buffer_id, .. }
            | CommandAction::GotoReferences { buffer_id, .. } => CommandScope::Document(*buffer_id),
            CommandAction::OpenComparisonSource {
                source_buffer_id, ..
            } => CommandScope::Document(*source_buffer_id),
            CommandAction::Observe {
                source: EventSource::Page { .. },
                ..
            }
            | CommandAction::AcknowledgeClientAction { .. }
            | CommandAction::SavePage { .. }
            | CommandAction::ApplyProjectChanges { .. }
            | CommandAction::ApplyPagePatch { .. }
            | CommandAction::StageWorktreeDeletion { .. }
            | CommandAction::RestoreWorktreeDeletion { .. }
            | CommandAction::PagePrompt { .. }
            | CommandAction::OpenDocument { .. }
            | CommandAction::PublishReview { .. }
            | CommandAction::OpenReviewSource { .. }
            | CommandAction::OpenFileReferences { .. } => CommandScope::Independent,
        }
    }
}

pub(super) enum ReplayAfter {
    Attach,
    Resync,
}

enum ExitNotice {
    None,
    Normal,
    Forced,
}

struct PendingOperation {
    scope: CommandScope,
    completion: OperationCompletion,
    writes_index: bool,
    interaction: u64,
    exit_notice: ExitNotice,
    waiting_for_page: Option<zess_protocol::resource::PageId>,
}

pub(super) struct ClientCommands {
    workspace: zess_protocol::ClientWorkspace,
    interaction: u64,
    next_request_id: u64,
    queued: VecDeque<QueuedCommand>,
    input_after_edit: VecDeque<ReceivedInput>,
    offered_menu: Option<CodeActionMenuId>,
    operations: HashMap<RequestId, PendingOperation>,
    page_acks: HashSet<RequestId>,
    submitted_actions: HashSet<u64>,
}

impl ClientCommands {
    pub(super) fn new() -> Self {
        Self {
            workspace: zess_protocol::ClientWorkspace::default(),
            interaction: 0,
            next_request_id: 1,
            queued: VecDeque::new(),
            input_after_edit: VecDeque::new(),
            offered_menu: None,
            operations: HashMap::new(),
            page_acks: HashSet::new(),
            submitted_actions: HashSet::new(),
        }
    }

    pub(super) fn workspace_snapshot(&mut self, workspace: &zess_protocol::ClientWorkspace) {
        self.workspace = workspace.clone();
    }

    pub(super) const fn next_interaction(&mut self) {
        self.interaction = self.interaction.wrapping_add(1);
    }

    pub(super) const fn interaction(&self) -> u64 {
        self.interaction
    }

    pub(super) fn is_idle(&self) -> bool {
        self.queued.is_empty() && self.operations.is_empty() && self.input_after_edit.is_empty()
    }

    pub(super) fn blocks_input(&self, draining: bool) -> bool {
        self.operations
            .values()
            .any(|operation| match operation.exit_notice {
                ExitNotice::None => false,
                ExitNotice::Normal => draining,
                ExitNotice::Forced => true,
            })
    }

    pub(super) fn cancel_file_requests(&mut self) {
        for operation in self.operations.values_mut() {
            if let CommandScope::Commit { file_request, .. } = &mut operation.scope {
                *file_request = FileRequest::Inactive;
            }
        }
    }

    // The session accepts one Git command per client and sends its Pending
    // result before polling Git for a file. An unconfirmed request may still
    // be rejected because an external command already owns the editor.
    fn take_accepted_file_input(&mut self) -> VecDeque<ReceivedInput> {
        for operation in self.operations.values_mut() {
            if let CommandScope::Commit { file_request, .. } = &mut operation.scope
                && let FileRequest::Accepted(events) = file_request
            {
                let events = std::mem::take(events);
                *file_request = FileRequest::Inactive;
                return events;
            }
        }
        VecDeque::new()
    }

    pub(super) const fn offer_code_actions(&mut self, menu: CodeActionMenuId) {
        self.offered_menu = Some(menu);
    }

    fn pending_scopes(&self) -> impl Iterator<Item = &CommandScope> {
        self.queued
            .iter()
            .map(|command| &command.scope)
            .chain(self.operations.values().map(|op| &op.scope))
    }

    fn workspace_edit_pending(&self) -> bool {
        self.pending_scopes()
            .any(|scope| matches!(scope, CommandScope::WorkspaceEdit(_)))
    }

    pub(super) fn code_actions_blocked(&self) -> bool {
        self.pending_scopes().any(|scope| {
            matches!(
                scope,
                CommandScope::WorkspaceEdit(_) | CommandScope::Workspace
            )
        })
    }

    pub(super) fn next_input(
        &mut self,
        workbench: &mut workbench::Workbench,
    ) -> Option<DeferredInput> {
        if self.workspace_edit_pending() {
            return None;
        }
        workbench
            .next_file_input()
            .or_else(|| self.input_after_edit.pop_front().map(DeferredInput::Event))
    }

    pub(super) fn route_input(
        &mut self,
        input: ReceivedInput,
        workbench: &mut workbench::Workbench,
        synchronized: bool,
    ) -> Option<ReceivedInput> {
        if self.workspace_edit_pending() || (!synchronized && !self.input_after_edit.is_empty()) {
            // Resizes and pointer events must see the same sequence of pane layouts.
            self.input_after_edit.push_back(input);
            return None;
        }
        if matches!(input, ReceivedInput::Resize(..)) {
            return Some(input);
        }
        let waiting = if workbench.file_layer().is_some() {
            workbench.queued_file_input(synchronized)
        } else {
            self.operations
                .values_mut()
                .map(|op| &mut op.scope)
                .chain(self.queued.iter_mut().map(|command| &mut command.scope))
                .find_map(|scope| match scope {
                    CommandScope::Commit {
                        file_request:
                            FileRequest::AwaitingAcceptance(events) | FileRequest::Accepted(events),
                        ..
                    } => Some(events),
                    _ => None,
                })
        };
        if let Some(events) = waiting {
            if input.is_key_or_paste() {
                events.push_back(input);
            }
            return None;
        }
        Some(input)
    }

    pub(super) fn enqueue(
        &mut self,
        action: CommandAction,
        completion: OperationCompletion,
        workbench: &workbench::Workbench,
    ) {
        self.queued.push_back(QueuedCommand {
            interaction: self.interaction,
            scope: CommandScope::for_action(&action, workbench),
            action: QueuedAction::Command(action, completion),
        });
    }

    pub(super) fn enqueue_script(&mut self, script: workbench::PendingScript) {
        self.queued.push_back(QueuedCommand {
            interaction: self.interaction,
            scope: CommandScope::Document(script.buffer_id()),
            action: QueuedAction::Script(script),
        });
    }

    pub(super) fn enqueue_format(&mut self, source: LanguageSource) {
        self.queued.push_back(QueuedCommand {
            interaction: self.interaction,
            scope: CommandScope::WorkspaceEdit(None),
            action: QueuedAction::Format(source),
        });
    }

    pub(super) fn enqueue_reload(&mut self, buffer_id: u64) {
        self.queued.push_back(QueuedCommand {
            interaction: self.interaction,
            scope: CommandScope::Document(buffer_id),
            action: QueuedAction::Reload(buffer_id),
        });
    }

    pub(super) fn queue_workspace_action(
        &mut self,
        state: &zess_protocol::SessionSnapshot,
        workbench: &mut workbench::Workbench,
        ui: &mut ClientUiState,
    ) -> bool {
        if self.operations.values().any(|operation| {
            matches!(
                operation.completion,
                OperationCompletion::WorkspaceAction { .. }
            )
        }) {
            return false;
        }
        for pending in &state.client_actions {
            if self.submitted_actions.contains(&pending.id) {
                continue;
            }
            // Directory discovery starts at attachment, before the first workbench input.
            let superseded = self.interaction != 0
                && matches!(pending.kind, ClientActionKind::OpenDirectoryPage { .. });
            let action = match &pending.kind {
                ClientActionKind::OpenDirectoryPage { .. } | ClientActionKind::OpenPage { .. }
                    if !superseded && !workbench.workspace_available() =>
                {
                    continue;
                }
                ClientActionKind::Close { buffer_id, force } => {
                    let Some(buffer) = state.buffers.iter().find(|buffer| buffer.id == *buffer_id)
                    else {
                        continue;
                    };
                    let exit = if *force {
                        self.workspace.buffers == [*buffer_id]
                            && matches!(
                                &buffer.kind,
                                zess_protocol::BufferKind::Text { path: None }
                            )
                            && !buffer.modified
                    } else {
                        workbench.is_last_document_pane(*buffer_id, state)
                    };
                    if exit {
                        if workbench.documents.has_closed_edits() {
                            continue;
                        }
                        CommandAction::ClientExit {
                            action_id: pending.id,
                            buffer_id: *buffer_id,
                        }
                    } else {
                        CommandAction::CloseBuffer {
                            action_id: pending.id,
                            buffer_id: *buffer_id,
                            replacement: self
                                .workspace
                                .buffers
                                .iter()
                                .copied()
                                .find(|id| *id != *buffer_id),
                            force: *force,
                        }
                    }
                }
                _ => CommandAction::AcknowledgeClientAction {
                    action_id: pending.id,
                },
            };
            let acknowledged_change =
                matches!(action, CommandAction::AcknowledgeClientAction { .. })
                    .then(|| pending.kind.clone());
            self.submitted_actions.insert(pending.id);
            self.enqueue(
                action,
                OperationCompletion::WorkspaceAction {
                    id: pending.id,
                    acknowledged_change,
                },
                workbench,
            );
            if superseded {
                return false;
            }
            return self.apply_workspace_action(&pending.kind, state, workbench, ui);
        }
        false
    }

    fn apply_workspace_action(
        &mut self,
        action: &ClientActionKind,
        state: &zess_protocol::SessionSnapshot,
        workbench: &mut workbench::Workbench,
        ui: &mut ClientUiState,
    ) -> bool {
        match action {
            ClientActionKind::OpenDirectoryPage { page } => {
                match page {
                    zess_plugin::DirectoryPage::Git => {
                        if let Err(error) = workbench.open_git_sidebar(state) {
                            ui.show_error(zess_error::ErrorReport::capture(&error));
                        }
                    }
                    zess_plugin::DirectoryPage::Files => {
                        workbench
                            .pages
                            .open("files", serde_json::json!({"path": ""}));
                    }
                }
                true
            }
            ClientActionKind::OpenPage { source } => {
                workbench
                    .pages
                    .open(source.kind.as_str(), source.argument.clone());
                true
            }
            ClientActionKind::OpenFileLayer { buffer_id } => {
                let input = self.take_accepted_file_input();
                if !workbench.open_file_layer(*buffer_id, state, input) {
                    self.enqueue(
                        CommandAction::ClosePageDocument {
                            buffer_id: *buffer_id,
                            force: true,
                        },
                        OperationCompletion::FinishFileLayer,
                        workbench,
                    );
                }
                true
            }
            _ => false,
        }
    }

    pub(super) fn update_stack_documents(
        &mut self,
        workbench: &mut workbench::Workbench,
    ) -> Option<ClientMessage> {
        let buffers = workbench.stack_documents();
        self.queued.retain(|queued| !matches!(
            queued.action,
            QueuedAction::Command(CommandAction::DiscardDocument { buffer_id }, _) if buffers.contains(&buffer_id)
        ));
        workbench.documents.update_stack_documents(buffers)
    }

    pub(super) fn cancel_queued_commits(&mut self) -> bool {
        let before = self.queued.len();
        self.queued
            .retain(|command| !matches!(command.scope, CommandScope::Commit { .. }));
        self.queued.len() != before
    }

    fn ready_command(
        &mut self,
        workbench: &workbench::Workbench,
        positions: &mut crate::workspace_view::WorkspaceViewSync,
    ) -> Option<QueuedCommand> {
        let mut waiting_for_workspace = false;
        for (index, command) in self.queued.iter().enumerate() {
            if let QueuedAction::Command(action, _) = &command.action
                && !workbench.pages.stage_sources_ready(
                    action,
                    workbench.editor.catalog(),
                    &workbench.documents,
                    |buffer| {
                        self.queued.range(index + 1..).any(|later| {
                            matches!(later.action, QueuedAction::Reload(id) if id == buffer)
                        })
                    },
                )
            {
                return None;
            }
            if let QueuedAction::Command(CommandAction::PublishReview { drafts }, _) =
                &command.action
                && !positions.begin_review_publication(drafts)
            {
                continue;
            }
            match command.scope {
                // Only pending index changes must finish. An active Git editor
                // still needs to be able to save and close its message buffer.
                CommandScope::Commit { .. }
                    if self
                        .operations
                        .values()
                        .any(|operation| operation.writes_index)
                        || workbench.documents.pending_stages().next().is_some() => {}
                CommandScope::WorkspaceEdit(_)
                    if !workbench.documents.workspace_command_ready()
                        && workbench.documents.conflict_notice().is_none()
                        && !workbench.documents.has_closed_edits() =>
                {
                    waiting_for_workspace = true;
                }
                CommandScope::Workspace
                    if !self.operations.is_empty()
                        || !workbench.documents.workspace_command_ready() =>
                {
                    waiting_for_workspace = true;
                }
                CommandScope::Document(buffer) => {
                    let ready = match &command.action {
                        QueuedAction::Reload(_) => workbench.documents.reload_ready(buffer),
                        QueuedAction::Command(..)
                        | QueuedAction::Format(_)
                        | QueuedAction::Script(_) => workbench.documents.command_ready(buffer),
                    };
                    // A queued exit can be waiting on the command that requested this file.
                    let finishes_file_layer = matches!(
                        command.action,
                        QueuedAction::Command(_, OperationCompletion::FinishFileLayer)
                    );
                    if ready && (!waiting_for_workspace || finishes_file_layer) {
                        return self.queued.remove(index);
                    }
                }
                _ => return self.queued.remove(index),
            }
        }
        None
    }

    pub(super) fn resume_page_commands(
        &mut self,
        server: &ServerInstanceId,
        active: &mut Connection,
        workbench: &workbench::Workbench,
        detaching: bool,
    ) -> Result<()> {
        let leaving = detaching
            || self
                .queued
                .iter()
                .any(|command| matches!(command.scope, CommandScope::Workspace));
        let mut ready = self
            .operations
            .iter()
            .filter_map(|(&id, operation)| {
                let page = operation.waiting_for_page?;
                (leaving || !workbench.page_covered(page)).then_some(id)
            })
            .collect::<Vec<_>>();
        ready.sort_unstable();
        for request_id in ready {
            if leaving {
                self.take_operation(request_id);
                self.acknowledge_result(active, server.clone(), request_id)?;
            } else {
                self.operations
                    .get_mut(&request_id)
                    .expect("each ready command should still be pending")
                    .waiting_for_page = None;
                active.send(&ClientMessage::QueryOperation {
                    request_id,
                    server_instance: server.clone(),
                })?;
            }
        }
        Ok(())
    }

    pub(super) fn submit_ready(
        &mut self,
        remote: &RemoteStateCache,
        active: &mut Connection,
        positions: &mut crate::workspace_view::WorkspaceViewSync,
        workbench: &mut workbench::Workbench,
        ui: &mut ClientUiState,
        effects: &mut VecDeque<workbench::Effect>,
    ) -> Result<()> {
        while let Some(command) = self.ready_command(workbench, positions) {
            if matches!(command.scope, CommandScope::WorkspaceEdit(_))
                && !workbench.documents.workspace_command_ready()
            {
                ui.show_notice("Resolve pending document conflicts before editing the workspace");
                continue;
            }
            let Some((action, completion)) = command.action.prepare(workbench, &remote.state, ui)
            else {
                continue;
            };
            if matches!(action, CommandAction::ForceClientExit { .. })
                && command.interaction != self.interaction
            {
                ui.show_notice("Exit cancelled after further input.");
                continue;
            }
            let sequence = self.next_request_id;
            self.next_request_id = sequence
                .checked_add(1)
                .context("client request ID sequence exhausted")?;
            let request_id = RequestId(sequence);
            let exit_notice = match action {
                CommandAction::ForceClientExit { .. } => ExitNotice::Forced,
                CommandAction::ClientExit { .. } | CommandAction::StopSession { .. } => {
                    ExitNotice::Normal
                }
                _ => ExitNotice::None,
            };
            let writes_index =
                crate::pages::Pages::writes_git_index(&action, workbench.editor.catalog());
            match workbench.begin_git_command(request_id, &action) {
                Ok(changed) => ui.dirty |= changed,
                Err(error) => {
                    ui.show_error(zess_error::ErrorReport::capture(&error));
                    if writes_index {
                        effects.push_back(workbench::Effect::IndexWriteFailed);
                        break;
                    }
                    continue;
                }
            }
            let message = ClientMessage::Command {
                request_id,
                server_instance: remote.server_instance.clone(),
                action,
            };
            // A review contains multiple independently bounded excerpts and comments.
            // Keep the batch atomic through the same chunked transport as its saved view.
            if !matches!(completion, OperationCompletion::PublishReview)
                && framing::encode(&message)?.len() > MAX_INPUT_BYTES
            {
                ui.dirty |= workbench.finish_git_command(request_id, None);
                let reason = "Command exceeds the input byte limit";
                completion.not_submitted(workbench, command.interaction, reason);
                ui.show_notice(reason);
                if writes_index {
                    effects.push_back(workbench::Effect::IndexWriteFailed);
                    break;
                }
                continue;
            }
            if let ClientMessage::Command {
                action: CommandAction::PublishReview { drafts },
                ..
            } = &message
            {
                workbench.review_submitted(drafts.len());
            }
            if let OperationCompletion::Reload { buffer_id } = &completion {
                workbench.documents.reload_submitted(*buffer_id);
            }
            if let CommandScope::WorkspaceEdit(Some(_)) = command.scope {
                self.offered_menu = None;
            }
            self.operations.insert(
                request_id,
                PendingOperation {
                    scope: command.scope,
                    completion,
                    writes_index,
                    interaction: command.interaction,
                    exit_notice,
                    waiting_for_page: None,
                },
            );
            active.send(&message)?;
        }
        // A confirmed action can still be waiting for edits in other documents.
        if let Some(menu) = self.offered_menu
            && workbench.code_action_menu() != Some(menu)
            && !self.queued.iter().any(
                |command| matches!(command.scope, CommandScope::WorkspaceEdit(Some(id)) if id == menu),
            )
        {
            self.offered_menu = None;
            active.send(&ClientMessage::DismissCodeActions { menu })?;
        }
        Ok(())
    }

    pub(super) fn expire_code_actions(&mut self, ui: &mut ClientUiState) {
        self.offered_menu = None;
        self.queued.retain(|command| {
            if matches!(command.scope, CommandScope::WorkspaceEdit(Some(_))) {
                ui.show_notice(
                    "Code action cancelled because the connection was lost before submission",
                );
                return false;
            }
            true
        });
    }

    pub(super) fn query_outstanding(
        &mut self,
        active: &mut Connection,
        server: &ServerInstanceId,
        after: &ReplayAfter,
    ) -> Result<()> {
        let reattached = matches!(after, ReplayAfter::Attach);
        for (request_id, operation) in &mut self.operations {
            if reattached {
                // A command result can be replayed on attach, but its exit notice cannot.
                operation.exit_notice = ExitNotice::None;
            }
            if reattached
                || matches!(
                    operation.scope,
                    CommandScope::Commit { .. } | CommandScope::WorkspaceEdit(_)
                )
                || matches!(
                    operation.completion,
                    OperationCompletion::OpenDocument { .. }
                        | OperationCompletion::DocumentJump(_)
                        | OperationCompletion::DiscardScratch { .. }
                        | OperationCompletion::SavePage { .. }
                        | OperationCompletion::PageCommand { .. }
                        | OperationCompletion::GitPatch
                        | OperationCompletion::GitSidebarStage { .. }
                        | OperationCompletion::PagePrompt { .. }
                        | OperationCompletion::PublishReview
                        | OperationCompletion::Reload { .. }
                )
            {
                active.send(&ClientMessage::QueryOperation {
                    request_id: *request_id,
                    server_instance: server.clone(),
                })?;
            }
        }
        Ok(())
    }

    fn take_operation(&mut self, request_id: RequestId) -> Option<PendingOperation> {
        self.operations.remove(&request_id)
    }

    fn take_unknown_operation(&mut self, request_id: RequestId) -> Option<PendingOperation> {
        let operation = self.take_operation(request_id)?;
        if let OperationCompletion::WorkspaceAction { id, .. } = &operation.completion {
            self.submitted_actions.remove(id);
        }
        Some(operation)
    }

    fn acknowledge_result(
        &self,
        active: &mut Connection,
        server_instance: ServerInstanceId,
        request_id: RequestId,
    ) -> Result<()> {
        // A result whose earlier ACK was lost needs another ACK, but its effect
        // has already been applied. A page effect still waits for a saved view.
        if !self.page_acks.contains(&request_id) {
            active.send(&ClientMessage::ResultAck {
                request_id,
                server_instance,
            })?;
        }
        Ok(())
    }

    fn wait_for_page_save(&mut self, request_id: RequestId) {
        self.page_acks.insert(request_id);
    }

    fn complete_operation(
        &mut self,
        operation: PendingOperation,
        outcome: &mut CommandOutcome,
        state: &zess_protocol::SessionSnapshot,
        workbench: &mut workbench::Workbench,
        ui: &mut ClientUiState,
        effects: &mut Vec<workbench::Effect>,
    ) -> Result<()> {
        let advance = operation.interaction == self.interaction
            && matches!(
                outcome,
                CommandOutcome::Applied | CommandOutcome::GitUpdated { .. }
            );
        match operation.completion {
            OperationCompletion::GitSidebarStage {
                subscription_id,
                next_file,
            } => {
                if advance {
                    workbench.advance_git_sidebar(subscription_id, &next_file, state)?;
                    ui.dirty = true;
                }
            }
            OperationCompletion::GitPatch => ui.dirty |= advance,
            OperationCompletion::PublishReview => {
                let published = *outcome == CommandOutcome::Applied;
                workbench.review_result(published);
                if published && operation.interaction == self.interaction {
                    ui.show_notice("Review published");
                }
            }
            OperationCompletion::Theme => {
                ui.dirty |= workbench.editor.finish_theme_preview(operation.interaction);
            }
            OperationCompletion::DiscardScratch { buffer_id } => {
                workbench.scratch_discard_result(buffer_id);
            }
            OperationCompletion::Reload { buffer_id } => match outcome {
                CommandOutcome::ScratchDiscarded { .. } => {
                    workbench.scratch_discard_result(buffer_id);
                }
                CommandOutcome::DocumentReloaded { version, .. } => {
                    workbench.documents.reload_result(buffer_id, Some(*version));
                }
                _ => workbench.documents.reload_result(buffer_id, None),
            },
            OperationCompletion::SavePage { model } => {
                workbench.stack_page_saved(model, *outcome == CommandOutcome::Applied);
                workbench.finish_stack_save(state, effects)?;
                ui.dirty = true;
            }
            OperationCompletion::PagePrompt {
                subscription_id,
                purpose,
                ..
            } => {
                workbench.page_prompt_result(subscription_id, &purpose, outcome);
                ui.dirty = true;
            }
            OperationCompletion::WorkspaceAction {
                acknowledged_change: Some(change),
                ..
            } if *outcome == CommandOutcome::Applied => {
                self.workspace.apply(&change);
            }
            OperationCompletion::OpenDocument { view_id } => {
                if let CommandOutcome::DocumentOpened { buffer_id } = outcome {
                    effects.extend(workbench.document_opened(view_id, *buffer_id, state));
                    ui.dirty = true;
                }
            }
            OperationCompletion::DocumentJump(source) => {
                if operation.interaction == self.interaction {
                    let result = if let CommandOutcome::ReferencesFound {
                        source_buffer_id,
                        source_version,
                        locations,
                    } = outcome
                    {
                        workbench.resolve_references(
                            source,
                            *source_buffer_id,
                            *source_version,
                            std::mem::take(locations),
                            state,
                        )
                    } else {
                        workbench.complete_document_jump(source, outcome, state)
                    };
                    match result {
                        Ok(changed) => ui.dirty |= changed,
                        Err(error) => ui.show_error(zess_error::ErrorReport::capture(&error)),
                    }
                }
            }
            OperationCompletion::None
            | OperationCompletion::FinishFileLayer
            | OperationCompletion::PageCommand { .. }
            | OperationCompletion::WorkspaceAction { .. } => {}
        }
        Ok(())
    }

    fn publish_outcome(
        &mut self,
        mut operation: PendingOperation,
        mut outcome: CommandOutcome,
        state: &zess_protocol::SessionSnapshot,
        workbench: &mut workbench::Workbench,
        ui: &mut ClientUiState,
        effects: &mut Vec<workbench::Effect>,
    ) -> Result<bool> {
        let interaction = operation.interaction;
        let source_item = match &mut operation.completion {
            OperationCompletion::PageCommand { source_item, .. } => source_item.take(),
            _ => None,
        };
        self.complete_operation(operation, &mut outcome, state, workbench, ui, effects)?;
        match outcome {
            CommandOutcome::ProjectEdited { transaction, error } => {
                let focus = self.input_after_edit.iter().all(|event| match event {
                    ReceivedInput::Resize(..) => true,
                    ReceivedInput::Mouse(mouse) => {
                        matches!(mouse.kind, zess_ui::MouseKind::Release)
                    }
                    ReceivedInput::Key(_) | ReceivedInput::Paste(_) => false,
                });
                effects.extend(workbench.code_action_applied(transaction, error, state, focus));
                ui.dirty = true;
                return Ok(true);
            }
            CommandOutcome::ProjectHistoryChanged { transaction, .. } => {
                effects.extend(workbench.project_history_changed(&transaction));
                ui.dirty = true;
                return Ok(true);
            }
            CommandOutcome::BufferClosed {
                buffer_id,
                replacement,
            } => {
                self.workspace.buffers.retain(|id| *id != buffer_id);
                if !self.workspace.buffers.contains(&replacement) {
                    self.workspace.buffers.push(replacement);
                }
                self.workspace.current = Some(replacement);
            }
            CommandOutcome::PageDocumentClosed { buffer_id } => {
                workbench.page_document_closed(buffer_id);
                ui.dirty = true;
            }
            CommandOutcome::PageApplied {
                page_id,
                subscription_id,
                navigation,
                document,
            } => {
                if let Some(applied) = workbench.apply_page_result(
                    page_id,
                    subscription_id,
                    navigation,
                    document,
                    source_item,
                    state,
                )? {
                    effects.extend(applied);
                    ui.dirty = true;
                    return Ok(true);
                }
            }
            CommandOutcome::ScratchDiscarded {
                buffer_id,
                replacement,
            } => {
                if self.workspace.current == Some(buffer_id) {
                    self.workspace.apply(&ClientActionKind::Open {
                        buffer_id: replacement,
                    });
                    self.workspace.current = Some(replacement);
                }
                self.workspace.buffers.retain(|id| *id != buffer_id);
            }
            zess_protocol::CommandOutcome::Failed { error } => {
                ui.show_error(error);
            }
            zess_protocol::CommandOutcome::Message { message } => {
                ui.show_notice(message);
            }
            CommandOutcome::Status { status } | CommandOutcome::DocumentReloaded { status, .. } => {
                ui.show_status(status);
            }
            zess_protocol::CommandOutcome::Yanked { values, register } => {
                effects.extend(workbench.yank(register, values)?);
                ui.dirty = true;
            }
            zess_protocol::CommandOutcome::ClientRequest { request }
                if interaction == self.interaction =>
            {
                match workbench.apply_request(request, state) {
                    Ok(request_effects) => effects.extend(request_effects),
                    Err(error) => ui.show_error(zess_error::ErrorReport::capture(&error)),
                }
                ui.dirty = true;
            }
            _ => {}
        }
        Ok(false)
    }

    fn apply_unknown(
        operation: PendingOperation,
        workbench: &mut workbench::Workbench,
        ui: &mut ClientUiState,
    ) {
        let reason =
            "The previous operation's outcome is unknown; check the remote state before retrying";
        match operation.completion {
            OperationCompletion::Theme => {
                workbench.editor.finish_theme_preview(operation.interaction);
            }
            OperationCompletion::DiscardScratch { buffer_id } => {
                workbench.scratch_discard_result(buffer_id);
            }
            OperationCompletion::Reload { buffer_id } => {
                workbench.documents.reload_result(buffer_id, None);
            }
            OperationCompletion::SavePage { model } => workbench.stack_page_saved(model, false),
            OperationCompletion::PublishReview => workbench.review_result(false),
            OperationCompletion::PagePrompt {
                subscription_id,
                purpose,
                ..
            } => {
                workbench.page_prompt_result(
                    subscription_id,
                    &purpose,
                    &CommandOutcome::Failed {
                        error: zess_error::ErrorReport::message(reason),
                    },
                );
            }
            OperationCompletion::None
            | OperationCompletion::FinishFileLayer
            | OperationCompletion::GitPatch
            | OperationCompletion::GitSidebarStage { .. }
            | OperationCompletion::PageCommand { .. }
            | OperationCompletion::OpenDocument { .. }
            | OperationCompletion::DocumentJump(_)
            | OperationCompletion::WorkspaceAction { .. } => {}
        }
        ui.show_notice(reason);
    }

    pub(super) fn receive_result(
        &mut self,
        message: ServerMessage,
        connection: &mut ClientConnection,
        remote: &RemoteStateCache,
        workbench: &mut workbench::Workbench,
        ui: &mut ClientUiState,
    ) -> Result<Vec<workbench::Effect>> {
        let ServerMessage::CommandResult {
            request_id,
            server_instance,
            result,
        } = message
        else {
            unreachable!("a command result can only be received from a CommandResult message");
        };
        let mut effects = Vec::new();
        if !connection.attached() || server_instance != remote.server_instance {
            return Ok(effects);
        }
        match result {
            OperationResult::Completed {
                outcome:
                    CommandOutcome::DocumentOpened { .. }
                    | CommandOutcome::DocumentLocationOpened { .. }
                    | CommandOutcome::ReviewSourceOpened { .. }
                    | CommandOutcome::DefinitionFound { .. }
                    | CommandOutcome::ReferencesFound { .. }
                    | CommandOutcome::ProjectEdited { .. }
                    | CommandOutcome::ProjectHistoryChanged { .. }
                    | CommandOutcome::ScratchDiscarded { .. }
                    | CommandOutcome::PageApplied { .. },
                ..
            } if !connection.synchronized() => {}
            OperationResult::Completed { outcome, .. } => {
                // The session retains private page documents until their command result is acknowledged.
                if let CommandOutcome::PageApplied {
                    page_id,
                    navigation,
                    document,
                    ..
                } = &outcome
                    && (!navigation.is_empty() || document.is_some())
                    && workbench.page_covered(*page_id)
                    && let Some(operation) = self.operations.get_mut(&request_id)
                {
                    operation.waiting_for_page = Some(*page_id);
                    return Ok(effects);
                }
                if let Some(operation) = self.take_operation(request_id) {
                    if operation.writes_index
                        && !matches!(
                            outcome,
                            CommandOutcome::Applied | CommandOutcome::GitUpdated { .. }
                        )
                    {
                        effects.push(workbench::Effect::IndexWriteFailed);
                    }
                    ui.dirty |= workbench.finish_git_command(request_id, Some(&outcome));
                    if !matches!(operation.exit_notice, ExitNotice::None)
                        && outcome == CommandOutcome::Applied
                    {
                        connection.await_exit_notice();
                        ui.show_notice("Waiting for the server to confirm exit…");
                    }
                    if self.publish_outcome(
                        operation,
                        outcome,
                        &remote.state,
                        workbench,
                        ui,
                        &mut effects,
                    )? {
                        self.wait_for_page_save(request_id);
                    }
                }
                if let Some(active) = connection.attached_mut() {
                    self.acknowledge_result(active, server_instance, request_id)?;
                }
            }
            OperationResult::Unknown => {
                if let Some(operation) = self.take_unknown_operation(request_id) {
                    if operation.writes_index {
                        effects.push(workbench::Effect::IndexWriteFailed);
                    }
                    ui.dirty |= workbench.finish_git_command(request_id, None);
                    Self::apply_unknown(operation, workbench, ui);
                }
            }
            OperationResult::Pending => {
                if let Some(operation) = self.operations.get_mut(&request_id)
                    && let CommandScope::Commit { file_request, .. } = &mut operation.scope
                    && let FileRequest::AwaitingAcceptance(events) = file_request
                {
                    *file_request = FileRequest::Accepted(std::mem::take(events));
                }
            }
        }
        Ok(effects)
    }

    pub(super) fn acknowledge_saved_pages(
        &mut self,
        active: &mut Connection,
        server: &ServerInstanceId,
    ) -> Result<()> {
        for request_id in self.page_acks.drain() {
            active.send(&ClientMessage::ResultAck {
                request_id,
                server_instance: server.clone(),
            })?;
        }
        Ok(())
    }
}
