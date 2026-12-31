use anyhow::ensure;
use helix_lsp_types::{CodeAction, CodeActionOrCommand, CodeActionResponse, Command};
use zess_protocol::{
    CodeActionItem, CodeActionMenu, CodeActionRequest, CodeActionRequestId, TextRange,
};

use super::{
    server::CommandId,
    workspace_edit::{PendingEdit, WorkspaceSnapshot},
    *,
};
use crate::editor::project_history::PendingTransaction;

#[derive(Clone)]
struct Provider {
    key: ServerKey,
    instance: ServerInstance,
}

impl Provider {
    fn validate_source<'a>(&self, source: &Source, session: &'a Session) -> Result<&'a Server> {
        source.current(session)?;
        let servers = &session.language_servers;
        let document = servers
            .documents
            .get(&source.buffer)
            .context("code action source is unavailable")?;
        ensure!(
            document
                .providers(Feature::CodeAction)
                .any(|(key, instance)| key == &self.key && instance == self.instance),
            "code action provider changed"
        );
        let Some(ServerState::Running(server)) = servers.servers.get(&self.key) else {
            bail!("language server {} is unavailable", self.key.name);
        };
        ensure!(
            server.instance == self.instance && server.synchronized(&document.uri, source.version),
            "language server has not received the current code action source"
        );
        Ok(server)
    }

    fn server<'a>(&self, servers: &'a mut LanguageServers) -> Result<&'a mut Server> {
        let Some(ServerState::Running(server)) = servers.servers.get_mut(&self.key) else {
            bail!("language server {} is unavailable", self.key.name);
        };
        ensure!(
            server.instance == self.instance,
            "language server {} was restarted",
            self.key.name
        );
        Ok(server)
    }
}

struct ProviderResult {
    provider: Provider,
    result: Option<Result<CodeActionResponse>>,
}

struct Menu {
    request: CodeActionRequestId,
    id: CodeActionMenuId,
    source: Source,
    workspace: WorkspaceSnapshot,
}

struct Choice {
    provider: Provider,
    action: CodeActionOrCommand,
}

impl Choice {
    fn preferred(&self) -> bool {
        matches!(&self.action, CodeActionOrCommand::CodeAction(action) if action.is_preferred == Some(true))
    }

    fn title(&self) -> String {
        let title = match &self.action {
            CodeActionOrCommand::CodeAction(action) => &action.title,
            CodeActionOrCommand::Command(command) => &command.title,
        };
        title.replace(char::is_control, " ")
    }

    fn item(&self) -> CodeActionItem {
        let kind = match &self.action {
            CodeActionOrCommand::CodeAction(action) => {
                action.kind.as_ref().map(|kind| kind.as_str().to_owned())
            }
            CodeActionOrCommand::Command(_) => None,
        };
        CodeActionItem {
            title: self.title(),
            kind,
            server: self.provider.key.name.clone(),
            preferred: self.preferred(),
        }
    }
}

#[derive(Default)]
pub(in crate::editor) struct ClientRequests {
    pub(super) messages: Vec<ServerMessage>,
    actions: Actions,
    execution: Option<Execution>,
    pub(super) formatting: Vec<super::formatting::Formatting>,
}

#[derive(Default)]
enum Actions {
    #[default]
    Idle,
    Collecting {
        menu: Menu,
        providers: Vec<ProviderResult>,
    },
    Ready {
        menu: Menu,
        choices: Vec<Choice>,
    },
}

impl Actions {
    const fn menu(&self) -> Option<&Menu> {
        match self {
            Self::Collecting { menu, .. } | Self::Ready { menu, .. } => Some(menu),
            Self::Idle => None,
        }
    }
}

impl ClientRequests {
    fn clear_actions(&mut self, servers: &mut LanguageServers) {
        if let Actions::Collecting { menu, .. } = std::mem::take(&mut self.actions) {
            // Menu IDs are unique across clients, unlike request IDs.
            servers.cancel(
                |pending| matches!(pending.target, Request::Actions(id, _) if id == menu.id),
            );
        }
    }

    pub(super) fn refresh_code_actions(
        &mut self,
        servers: &mut LanguageServers,
        buffer_id: BufferId,
    ) {
        if self
            .actions
            .menu()
            .is_some_and(|menu| menu.source.buffer == buffer_id)
        {
            self.clear_actions(servers);
        }
        let queued = self.messages.iter().any(|message| {
            matches!(message, ServerMessage::RefreshCodeActions { buffer_id: id } if *id == buffer_id)
        });
        if !queued {
            self.messages
                .push(ServerMessage::RefreshCodeActions { buffer_id });
        }
    }

    fn publish_actions(&mut self, id: CodeActionRequestId, result: Result<CodeActionMenu>) {
        self.messages.push(ServerMessage::CodeActions {
            id,
            result: result.map_err(|error| zess_error::ErrorReport::capture(&error)),
        });
    }
}

struct Execution {
    transaction: PendingTransaction,
    operation: String,
    provider: Provider,
    source: Source,
    workspace: WorkspaceSnapshot,
    step: Step,
}

enum Step {
    Resolving,
    Editing(PendingEdit, AfterEdit),
    Executing(CommandId),
}

enum AfterEdit {
    Action(Option<Command>),
    Reply(CommandId),
}

impl Execution {
    fn start(&mut self, session: &mut Session, action: CodeActionOrCommand) -> Result<()> {
        match action {
            CodeActionOrCommand::Command(command) => self.execute(session, &command),
            CodeActionOrCommand::CodeAction(action) => {
                self.provider.validate_source(&self.source, session)?;
                let server = self.provider.server(&mut session.language_servers)?;
                if server.can_resolve()
                    && (action.edit.is_none()
                        || (action.command.is_none() && action.data.is_some()))
                {
                    server.request(
                        "codeAction/resolve",
                        serde_json::to_value(&action)?,
                        PendingRequest {
                            owner: session.active_client.clone(),
                            target: Request::Resolve {
                                operation: self.operation.clone(),
                                original: Box::new(action),
                            },
                        },
                    )
                } else {
                    self.apply(session, action)
                }
            }
        }
    }

    fn apply(&mut self, session: &mut Session, action: CodeAction) -> Result<()> {
        if let Some(disabled) = action.disabled {
            bail!("{}", disabled.reason);
        }
        if let Some(edit) = action.edit {
            let server = self.provider.validate_source(&self.source, session)?;
            if let Some(command) = &action.command {
                server.validate_command(&command.command)?;
            }
            let edit = PendingEdit::start(
                session,
                &self.workspace,
                edit,
                server.encoding(),
                server.instance,
            )?;
            self.step = Step::Editing(edit, AfterEdit::Action(action.command));
            Ok(())
        } else {
            self.execute(
                session,
                &action
                    .command
                    .context("code action has no edit or command")?,
            )
        }
    }

    fn execute(&mut self, session: &mut Session, command: &Command) -> Result<()> {
        let owner = session.active_client.clone();
        self.provider.validate_source(&self.source, session)?;
        let server = self.provider.server(&mut session.language_servers)?;
        let id = server.execute(owner, &self.operation, command)?;
        self.step = Step::Executing(id);
        Ok(())
    }

    fn begin_command_edit(&mut self, session: &mut Session, id: CommandId) -> Result<()> {
        let server = self.provider.server(&mut session.language_servers)?;
        let Some(edit) = server.take_edit(id) else {
            return Ok(());
        };
        let encoding = server.encoding();
        self.provider.validate_source(&self.source, session)?;
        let edit = PendingEdit::start(
            session,
            &self.workspace,
            serde_json::from_value(edit)?,
            encoding,
            self.provider.instance,
        )?;
        self.step = Step::Editing(edit, AfterEdit::Reply(id));
        Ok(())
    }

    fn poll(&mut self, session: &mut Session) -> Option<Result<()>> {
        if let Step::Executing(id) = self.step {
            return self.begin_command_edit(session, id).err().map(Err);
        }
        let Step::Editing(_, after) = &self.step else {
            return None;
        };
        let validation = self
            .provider
            .validate_source(&self.source, session)
            .and_then(|server| {
                if let AfterEdit::Action(Some(command)) = after {
                    server.validate_command(&command.command)?;
                }
                Ok(())
            });
        let Step::Editing(edit, _) = &mut self.step else {
            unreachable!()
        };
        let result = match validation {
            Ok(()) => edit.try_apply(session, &mut self.transaction)?,
            Err(error) => Err(error),
        };
        if let Err(error) = result {
            return Some(Err(error));
        }
        self.source.version = session
            .document(self.source.buffer)
            .expect("text edits retain the source document")
            .document_version();
        session.sync_language_servers();
        self.workspace.advance(session, &self.transaction);
        let Step::Editing(_, after) = &mut self.step else {
            unreachable!()
        };
        let result = match after {
            AfterEdit::Action(command) => {
                let Some(command) = command.take() else {
                    return Some(Ok(()));
                };
                self.execute(session, &command)
            }
            AfterEdit::Reply(id) => {
                let id = *id;
                self.step = Step::Executing(id);
                self.provider
                    .server(&mut session.language_servers)
                    .and_then(|server| server.edit_applied(id))
            }
        };
        result.err().map(Err)
    }
}

impl Server {
    fn code_actions(
        &mut self,
        document: &Document,
        text: &TextBuffer,
        range: &TextRange,
        pending: PendingRequest,
    ) -> Result<()> {
        let encoding = self.encoding();
        let start = range.anchor.min(range.head);
        let end = range.anchor.max(range.head);
        let diagnostics = self
            .diagnostics(&document.uri, text.document_version())
            .iter()
            .filter(|(range, _)| {
                if start == end || range.is_empty() {
                    range.start <= end && range.end >= start
                } else {
                    range.start < end && range.end > start
                }
            })
            .map(|(_, diagnostic)| diagnostic)
            .collect::<Vec<_>>();
        let range = helix_lsp_types::Range::new(
            encoding.at(text.rope(), start)?,
            encoding.at(text.rope(), end)?,
        );
        self.request(
            "textDocument/codeAction",
            json!({
                "textDocument":{"uri":document.uri}, "range":range,
                "context":{"diagnostics":diagnostics}
            }),
            pending,
        )
    }
}

impl Session {
    pub(crate) fn request_code_actions(&mut self, request: &CodeActionRequest) {
        self.client_state
            .lsp
            .clear_actions(&mut self.language_servers);
        if let Err(error) = self.send_code_action_requests(request) {
            self.client_state
                .lsp
                .publish_actions(request.id, Err(error));
        }
    }

    fn send_code_action_requests(&mut self, request: &CodeActionRequest) -> Result<()> {
        let buffer = request.buffer_id;
        ensure!(
            self.document_visible_to_client(buffer),
            "document is unavailable"
        );
        self.sync_language_servers();
        let id = CodeActionMenuId(self.id());
        let Some(Buffer::Text(text)) = self.buffers.get(&buffer) else {
            bail!("code actions require an editable file buffer")
        };
        let document = self
            .language_servers
            .documents
            .get(&buffer)
            .context("code actions require a language server")?;
        let source = Source::capture(buffer, text, document)?;
        ensure!(
            request.version == source.version,
            "code action source changed"
        );
        let menu = Menu {
            request: request.id,
            id,
            source,
            workspace: WorkspaceSnapshot::capture(self),
        };
        let mut providers = Vec::new();
        for (key, instance) in document.providers(Feature::CodeAction) {
            let Some(ServerState::Running(server)) = self.language_servers.servers.get_mut(key)
            else {
                unreachable!("an active provider has a running server")
            };
            let pending = PendingRequest {
                owner: self.active_client.clone(),
                target: Request::Actions(id, providers.len()),
            };
            let result = server
                .code_actions(document, text, &request.range, pending)
                .err()
                .map(Err);
            providers.push(ProviderResult {
                provider: Provider {
                    key: key.clone(),
                    instance,
                },
                result,
            });
        }
        ensure!(
            !providers.is_empty(),
            "no language server supports code actions for this document"
        );
        self.client_state.lsp.actions = Actions::Collecting { menu, providers };
        self.finish_code_action_menu();
        Ok(())
    }

    pub(super) fn collect_code_actions(
        &mut self,
        id: CodeActionMenuId,
        slot: usize,
        result: Result<Value>,
    ) {
        let Actions::Collecting {
            menu, providers, ..
        } = &mut self.client_state.lsp.actions
        else {
            return;
        };
        if menu.id != id {
            return;
        }
        providers[slot].result = Some(result.and_then(|value| {
            Ok(serde_json::from_value::<Option<CodeActionResponse>>(value)?.unwrap_or_default())
        }));
        self.finish_code_action_menu();
    }

    fn finish_code_action_menu(&mut self) {
        let Actions::Collecting { providers, .. } = &self.client_state.lsp.actions else {
            return;
        };
        if providers.iter().any(|provider| provider.result.is_none()) {
            return;
        }
        let Actions::Collecting { menu, providers } =
            std::mem::take(&mut self.client_state.lsp.actions)
        else {
            unreachable!()
        };
        let id = menu.request;
        let result = self.code_action_menu(menu, providers);
        self.client_state.lsp.publish_actions(id, result);
    }

    fn code_action_menu(
        &mut self,
        menu: Menu,
        providers: Vec<ProviderResult>,
    ) -> Result<CodeActionMenu> {
        menu.source.current(self)?;
        let mut choices = Vec::new();
        let mut failure = None;
        for ProviderResult { provider, result } in providers {
            let actions = result
                .expect("all code action requests have completed")
                .and_then(|actions| {
                    provider.server(&mut self.language_servers)?;
                    Ok(actions)
                });
            match actions {
                Ok(actions) => {
                    for action in actions {
                        if let CodeActionOrCommand::CodeAction(action) = &action
                            && action.disabled.is_some()
                        {
                            continue;
                        }
                        choices.push(Choice {
                            provider: provider.clone(),
                            action,
                        });
                    }
                }
                Err(error) => failure = Some(error.context(provider.key.name)),
            }
        }
        if choices.is_empty()
            && let Some(error) = failure
        {
            return Err(error);
        }
        choices.sort_by_key(|choice| !choice.preferred());
        let outcome = CodeActionMenu {
            menu: menu.id,
            items: choices.iter().map(Choice::item).collect(),
        };
        if !choices.is_empty() {
            self.client_state.lsp.actions = Actions::Ready { menu, choices };
        }
        Ok(outcome)
    }

    pub(in crate::editor) fn apply_code_action(
        &mut self,
        id: CodeActionMenuId,
        index: usize,
    ) -> Result<CommandOutcome> {
        let operation = self
            .client_state
            .current_operation
            .clone()
            .context("applying a code action requires an operation ID")?;
        ensure!(
            self.client_state.lsp.execution.is_none(),
            "a code action is already being applied"
        );
        ensure!(
            matches!(
                &self.client_state.lsp.actions,
                Actions::Ready { menu, choices } if menu.id == id && index < choices.len()
            ),
            "code action selection is no longer available"
        );
        let Actions::Ready { menu, mut choices } =
            std::mem::take(&mut self.client_state.lsp.actions)
        else {
            unreachable!()
        };
        let choice = choices.swap_remove(index);
        let transaction = PendingTransaction::new(choice.title());
        let Choice { provider, action } = choice;
        let mut execution = Execution {
            transaction,
            operation: operation.clone(),
            provider,
            source: menu.source,
            workspace: menu.workspace,
            step: Step::Resolving,
        };
        if let Err(error) = execution.start(self, action) {
            self.finish_code_action(execution, Err(error));
            return Ok(CommandOutcome::Applied);
        }
        self.client_state.pending_operations.insert(operation);
        self.client_state.lsp.execution = Some(execution);
        Ok(CommandOutcome::Applied)
    }

    fn take_execution(&mut self, operation: &str) -> Option<Execution> {
        self.client_state
            .lsp
            .execution
            .take_if(|execution| execution.operation == operation)
    }

    pub(super) fn resolved_code_action(
        &mut self,
        operation: &str,
        original: CodeAction,
        result: Result<Value>,
    ) {
        let Some(mut execution) = self.take_execution(operation) else {
            return;
        };
        let result = result.and_then(|value| {
            let mut resolved: CodeAction = serde_json::from_value(value)?;
            ensure!(
                resolved.title == original.title,
                "the language server resolved a different code action"
            );
            if let Some(edit) = original.edit {
                ensure!(
                    resolved
                        .edit
                        .as_ref()
                        .is_none_or(|updated| updated == &edit),
                    "the language server changed the selected edit"
                );
                resolved.edit = Some(edit);
            }
            if let Some(command) = original.command {
                ensure!(
                    resolved
                        .command
                        .as_ref()
                        .is_none_or(|updated| updated == &command),
                    "the language server changed the selected command"
                );
                resolved.command = Some(command);
            }
            execution.apply(self, resolved)
        });
        match result {
            Ok(()) => self.client_state.lsp.execution = Some(execution),
            Err(error) => self.finish_code_action(execution, Err(error)),
        }
    }

    pub(super) fn executed_code_action(&mut self, operation: &str, result: Result<Value>) {
        let Some(execution) = self.take_execution(operation) else {
            return;
        };
        let result = result.and_then(|_| {
            ensure!(
                matches!(execution.step, Step::Executing(_)),
                "language server ended the command before its edit completed"
            );
            Ok(())
        });
        self.finish_code_action(execution, result);
    }

    fn finish_code_action(&mut self, execution: Execution, result: Result<()>) {
        if let Err(error) = &result {
            match execution.step {
                Step::Executing(id) | Step::Editing(_, AfterEdit::Reply(id)) => {
                    if let Ok(server) = execution.provider.server(&mut self.language_servers) {
                        server.cancel_command(id, &error.to_string());
                    }
                }
                Step::Resolving => {
                    let operation = &execution.operation;
                    self.cancel_language_requests(|request| {
                        matches!(request, Request::Resolve { operation: id, .. } if id == operation)
                    });
                }
                Step::Editing(_, AfterEdit::Action(_)) => {}
            }
        }
        let outcome = self.finish_project_transaction(execution.transaction, result);
        self.finish_operation(execution.operation, outcome);
    }

    pub(super) fn poll_code_action_edit(&mut self) -> bool {
        let Some(mut execution) = self
            .client_state
            .lsp
            .execution
            .take_if(|execution| !matches!(execution.step, Step::Resolving))
        else {
            return false;
        };
        let editing = matches!(execution.step, Step::Editing(..));
        let result = execution.poll(self);
        let changed = editing && (!matches!(execution.step, Step::Editing(..)) || result.is_some());
        match result {
            Some(result) => self.finish_code_action(execution, result),
            None => self.client_state.lsp.execution = Some(execution),
        }
        changed
    }

    pub(crate) fn dismiss_code_actions(&mut self, id: CodeActionMenuId) {
        if matches!(&self.client_state.lsp.actions, Actions::Ready { menu, .. } if menu.id == id) {
            self.client_state.lsp.actions = Actions::Idle;
        }
    }

    pub(crate) fn cancel_code_actions(&mut self, id: CodeActionRequestId) {
        if self
            .client_state
            .lsp
            .actions
            .menu()
            .is_some_and(|menu| menu.request == id)
        {
            self.client_state
                .lsp
                .clear_actions(&mut self.language_servers);
        }
        self.client_state.lsp.messages.retain(|message| {
            !matches!(message, ServerMessage::CodeActions { id: request, .. } if *request == id)
        });
    }

    pub(super) fn expire_code_actions(&mut self) {
        if let Some(menu) = self.client_state.lsp.actions.menu()
            && menu.source.current(self).is_err()
        {
            self.cancel_code_actions(menu.request);
        }
    }

    pub(super) fn detach_code_actions(&mut self) {
        self.client_state
            .lsp
            .clear_actions(&mut self.language_servers);
        if let Some(execution) = self.client_state.lsp.execution.take() {
            self.finish_code_action(execution, Err(anyhow::anyhow!("code action cancelled")));
        }
    }
}
