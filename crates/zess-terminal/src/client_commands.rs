use std::collections::{HashMap, HashSet, VecDeque};

use anyhow::{Context, Result};
use crossterm::event::Event;
use zess_git::mutation::{CommitCommand, GitCommand};
use zess_ipc::framing;
use zess_plugin::HostRequest;
use zess_protocol::{
    ClientActionKind, ClientMessage, CommandAction, CommandOutcome, CommandTarget, MAX_INPUT_BYTES,
    OperationResult, RequestId, ServerInstanceId, ServerMessage, editor_events::EventSource,
};

use super::{
    ClientConnection, ClientUiState, Connection, RemoteStateCache, pages::PendingFileEdit,
    workbench,
};

pub(super) enum CommitInput {
    Event(Event),
    Edit(workbench::FileEdit),
}

pub(super) enum CommitEditor {
    Inactive,
    Waiting {
        buffer: Option<u64>,
        input: VecDeque<CommitInput>,
    },
}

pub(super) enum OperationCompletion {
    None,
    GitCommit {
        _reservation: crate::documents::CommitReservation,
        editor: CommitEditor,
    },
    FinishFileLayer,
    Theme,
    GitSidebarStage {
        subscription_id: u64,
        next_file: String,
    },
    PageCommand {
        source_item: Option<String>,
        _edit: Option<PendingFileEdit>,
    },
    SavePage {
        model: zess_protocol::resource::PageId,
    },
    GitPatch {
        subscription_id: u64,
        side: zess_git::DiffSide,
    },
    Definition,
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
    DocumentLocationOpened {
        source: zess_protocol::workspace_view::DocumentPane,
    },
    DiscardScratch {
        buffer_id: u64,
    },
    Reload {
        buffer_id: u64,
    },
}

impl OperationCompletion {
    const fn commit_editor(&mut self) -> Option<&mut CommitEditor> {
        match self {
            Self::GitCommit {
                editor: editor @ CommitEditor::Waiting { .. },
                ..
            } => Some(editor),
            _ => None,
        }
    }

    pub(super) fn for_action(action: &CommandAction, workbench: &workbench::Workbench) -> Self {
        match action {
            CommandAction::Request {
                request: HostRequest::Action { name, argument },
                ..
            } if name == "git"
                && let Some(args) = argument["argument"].as_str()
                && let Ok(GitCommand::Commit(commit)) = args.parse::<GitCommand>() =>
            {
                Self::GitCommit {
                    _reservation: workbench.documents.reserve_index_for_commit(),
                    editor: match commit {
                        CommitCommand::Edit { .. } => CommitEditor::Waiting {
                            buffer: None,
                            input: VecDeque::new(),
                        },
                        CommitCommand::AmendNoEdit => CommitEditor::Inactive,
                    },
                }
            }
            CommandAction::SetTheme { .. } => Self::Theme,
            CommandAction::ClosePageDocument { buffer_id, .. }
                if workbench.file_layer() == Some(*buffer_id) =>
            {
                Self::FinishFileLayer
            }
            CommandAction::SavePage { model } => Self::SavePage { model: *model },
            CommandAction::ApplyPagePatch {
                subscription_id,
                request,
            } => Self::GitPatch {
                subscription_id: *subscription_id,
                side: request.side,
            },
            CommandAction::StageWorktreeDeletion {
                subscription_id, ..
            } => Self::GitPatch {
                subscription_id: *subscription_id,
                side: zess_git::DiffSide::Unstaged,
            },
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
                target: CommandTarget::Page { input, .. },
                ..
            }
            | CommandAction::Request {
                target: CommandTarget::Page { input, .. },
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
                        source_item: input.selection.primary.clone(),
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
            CommandAction::GotoDefinition { .. } => Self::Definition,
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
            | Self::GitCommit { .. }
            | Self::FinishFileLayer
            | Self::GitPatch { .. }
            | Self::GitSidebarStage { .. }
            | Self::PageCommand { .. }
            | Self::Definition
            | Self::WorkspaceAction { .. }
            | Self::OpenDocument { .. }
            | Self::DocumentLocationOpened { .. } => {}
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
    Reload(u64),
}

enum CommandScope {
    Workspace,
    Commit,
    Document(u64),
    Independent,
}

impl CommandScope {
    fn for_action(action: &CommandAction, completion: &OperationCompletion) -> Self {
        if matches!(completion, OperationCompletion::GitCommit { .. }) {
            return Self::Commit;
        }
        match action {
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
            | CommandAction::GotoDefinition { buffer_id, .. } => CommandScope::Document(*buffer_id),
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
        self.queued.is_empty() && self.operations.is_empty()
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

    // The session allows one Git command per client. Only a submitted commit
    // can own the file layer, even if another commit is queued.
    fn submitted_commit_editor(&mut self) -> Option<&mut CommitEditor> {
        self.operations
            .values_mut()
            .find_map(|operation| operation.completion.commit_editor())
    }

    pub(super) fn cancel_commit_editor(&mut self) {
        if let Some(editor) = self.submitted_commit_editor() {
            *editor = CommitEditor::Inactive;
        }
    }

    pub(super) fn defer_commit_input(&mut self, event: Event) -> Option<Event> {
        let submitted = self.operations.values_mut().map(|op| &mut op.completion);
        let queued = self
            .queued
            .iter_mut()
            .filter_map(|command| match &mut command.action {
                QueuedAction::Command(_, completion) => Some(completion),
                QueuedAction::Reload(_) => None,
            });
        let editor = submitted
            .chain(queued)
            .find_map(OperationCompletion::commit_editor);
        if let Some(CommitEditor::Waiting { buffer, input }) = editor
            && (buffer.is_none() || matches!(input.front(), Some(CommitInput::Edit(_))))
        {
            if matches!(event, Event::Key(_) | Event::Paste(_)) {
                input.push_back(CommitInput::Event(event));
            }
            return None;
        }
        Some(event)
    }

    pub(super) fn wait_for_file(&mut self, buffer: u64, edit: workbench::FileEdit) {
        if let Some(CommitEditor::Waiting {
            buffer: Some(target),
            input,
        }) = self.submitted_commit_editor()
            && *target == buffer
        {
            input.push_front(CommitInput::Edit(edit));
        }
    }

    pub(super) fn next_commit_input(
        &mut self,
        workbench: &workbench::Workbench,
    ) -> Option<CommitInput> {
        let editor = self.submitted_commit_editor()?;
        let CommitEditor::Waiting {
            buffer: Some(buffer),
            input,
        } = editor
        else {
            return None;
        };
        let ready = workbench.documents.contains(*buffer);
        if workbench.file_layer() != Some(*buffer) || (ready && input.is_empty()) {
            *editor = CommitEditor::Inactive;
            return None;
        }
        if !ready && matches!(input.front(), Some(CommitInput::Edit(_))) {
            return None;
        }
        input.pop_front()
    }

    pub(super) fn enqueue(&mut self, action: CommandAction, completion: OperationCompletion) {
        if matches!(completion, OperationCompletion::FinishFileLayer) {
            self.cancel_commit_editor();
        }
        self.queued.push_back(QueuedCommand {
            interaction: self.interaction,
            scope: CommandScope::for_action(&action, &completion),
            action: QueuedAction::Command(action, completion),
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
                if workbench.open_file_layer(*buffer_id, state) {
                    if let Some(CommitEditor::Waiting { buffer, .. }) =
                        self.submitted_commit_editor()
                    {
                        *buffer = Some(*buffer_id);
                    }
                } else {
                    self.enqueue(
                        CommandAction::ClosePageDocument {
                            buffer_id: *buffer_id,
                            force: true,
                        },
                        OperationCompletion::FinishFileLayer,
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
            .retain(|command| !matches!(command.scope, CommandScope::Commit));
        self.queued.len() != before
    }

    fn ready_command(&mut self, workbench: &workbench::Workbench) -> Option<QueuedCommand> {
        let mut waiting_for_workspace = false;
        for (index, command) in self.queued.iter().enumerate() {
            match command.scope {
                // Only pending index changes must finish. An active Git editor
                // still needs to be able to save and close its message buffer.
                CommandScope::Commit
                    if self
                        .operations
                        .values()
                        .any(|operation| operation.writes_index)
                        || workbench.documents.pending_stages().next().is_some() =>
                {
                    continue;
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
                        QueuedAction::Command(..) => workbench.documents.command_ready(buffer),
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
        server: &ServerInstanceId,
        active: &mut Connection,
        workbench: &mut workbench::Workbench,
        ui: &mut ClientUiState,
        effects: &mut VecDeque<workbench::Effect>,
    ) -> Result<()> {
        while let Some(command) = self.ready_command(workbench) {
            let (action, completion) = match command.action {
                QueuedAction::Command(action, completion) => (action, completion),
                QueuedAction::Reload(buffer_id) => {
                    match workbench.documents.reload_action(buffer_id) {
                        Ok(action) => (action, OperationCompletion::Reload { buffer_id }),
                        Err(error) => {
                            workbench.documents.cancel_queued_reload(buffer_id);
                            ui.show_error(zess_error::ErrorReport::capture(&error));
                            continue;
                        }
                    }
                }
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
                server_instance: server.clone(),
                action,
            };
            if framing::encode(&message)?.len() > MAX_INPUT_BYTES {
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
            if let OperationCompletion::Reload { buffer_id } = &completion {
                workbench.documents.reload_submitted(*buffer_id);
            }
            self.operations.insert(
                request_id,
                PendingOperation {
                    completion,
                    writes_index,
                    interaction: command.interaction,
                    exit_notice,
                    waiting_for_page: None,
                },
            );
            active.send(&message)?;
        }
        Ok(())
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
                    operation.completion,
                    OperationCompletion::OpenDocument { .. }
                        | OperationCompletion::GitCommit { .. }
                        | OperationCompletion::DocumentLocationOpened { .. }
                        | OperationCompletion::DiscardScratch { .. }
                        | OperationCompletion::SavePage { .. }
                        | OperationCompletion::PageCommand { .. }
                        | OperationCompletion::GitPatch { .. }
                        | OperationCompletion::GitSidebarStage { .. }
                        | OperationCompletion::Definition
                        | OperationCompletion::PagePrompt { .. }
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
        outcome: &CommandOutcome,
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
            OperationCompletion::GitPatch {
                subscription_id,
                side,
            } => {
                if advance {
                    workbench.advance_git_patch(subscription_id, side);
                    ui.dirty = true;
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
                workbench.stack_page_saved(model, matches!(outcome, CommandOutcome::Applied));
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
            } if matches!(outcome, CommandOutcome::Applied) => {
                self.workspace.apply(&change);
            }
            OperationCompletion::OpenDocument { view_id } => {
                if let CommandOutcome::DocumentOpened { buffer_id } = outcome {
                    effects.extend(workbench.document_opened(view_id, *buffer_id, state));
                    ui.dirty = true;
                }
            }
            OperationCompletion::DocumentLocationOpened { source } => {
                if operation.interaction == self.interaction
                    && let CommandOutcome::DocumentLocationOpened {
                        buffer_id,
                        position,
                        version,
                    } = outcome
                {
                    workbench
                        .document_location_opened(source, *buffer_id, *position, *version, state)?;
                    ui.dirty = true;
                }
            }
            OperationCompletion::None
            | OperationCompletion::GitCommit { .. }
            | OperationCompletion::FinishFileLayer
            | OperationCompletion::PageCommand { .. }
            | OperationCompletion::Definition
            | OperationCompletion::WorkspaceAction { .. } => {}
        }
        Ok(())
    }

    fn publish_outcome(
        &mut self,
        mut operation: PendingOperation,
        outcome: CommandOutcome,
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
        self.complete_operation(operation, &outcome, state, workbench, ui, effects)?;
        match outcome {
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
            CommandOutcome::DefinitionFound {
                source_buffer_id,
                source_version,
                buffer_id,
                position,
                version,
            } if interaction == self.interaction => {
                workbench.definition_found(
                    source_buffer_id,
                    source_version,
                    buffer_id,
                    position,
                    version,
                    state,
                )?;
                ui.dirty = true;
            }
            zess_protocol::CommandOutcome::ClientRequest { request }
                if interaction == self.interaction =>
            {
                effects.extend(workbench.apply_request(request, state)?);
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
            | OperationCompletion::GitCommit { .. }
            | OperationCompletion::FinishFileLayer
            | OperationCompletion::GitPatch { .. }
            | OperationCompletion::GitSidebarStage { .. }
            | OperationCompletion::PageCommand { .. }
            | OperationCompletion::Definition
            | OperationCompletion::OpenDocument { .. }
            | OperationCompletion::DocumentLocationOpened { .. }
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
                    | CommandOutcome::DefinitionFound { .. }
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
                        && matches!(outcome, CommandOutcome::Applied)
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
            OperationResult::Pending => {}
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
