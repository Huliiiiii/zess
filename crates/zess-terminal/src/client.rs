use std::{collections::VecDeque, ops::ControlFlow, sync::Arc, time::Instant};

use anyhow::Result;
use zess_error::ErrorReport;
use zess_ipc::WakeSignal;
use zess_protocol::{ClientMessage, CommandAction, SessionId};

use crate::{
    ClientConnection, ClientUiState, Clipboard, EVENT_POLL_INTERVAL, ReceivedInput,
    RemoteStateCache, SessionMenuLauncher, TerminalIo,
    client_commands::{ClientCommands, DeferredInput, OperationCompletion},
    client_connection::AttachRequest,
    client_detach::{ClientDetach, ClientExit, LeaveTarget, OfflineExit, PendingRestart},
    clipboard_actions::ClipboardActions,
    workbench::{self, Workbench},
    workspace_view::WorkspaceViewSync,
};

mod code_actions;
mod screen;
mod server;

use code_actions::CodeActions;
use screen::ClientScreen;

pub(super) fn run_client<C: Clipboard>(
    mut connection: ClientConnection,
    client_id: &str,
    mut resume: Option<&SessionId>,
    files: &[String],
    terminal: &mut impl TerminalIo,
    provider: &mut C,
    launcher: Option<&dyn SessionMenuLauncher>,
) -> Result<ClientExit> {
    let wake = terminal.wake_signal();
    let factory = connection
        .factory()
        .expect("a new client owns its connection factory before connecting");
    let mut screen = ClientScreen::new(factory, terminal)?;
    let mut session = ClientSession::<C>::new();
    let mut ui = ClientUiState {
        notice: Some("Connecting to zess server...".into()),
        session_errors_dismissed: false,
        dirty: true,
    };

    loop {
        let Some(next) = connection.advance(
            &mut screen.page,
            &mut ui,
            &wake,
            &AttachRequest {
                client_id,
                files,
                session: session
                    .remote
                    .as_ref()
                    .map(|remote| &remote.session_id)
                    .or(resume),
                size: screen.size,
            },
        )?
        else {
            return Ok(ClientExit::Quit);
        };
        connection = next;

        match session.receive(connection, &screen, &mut ui, !files.is_empty())? {
            ControlFlow::Continue(next) => connection = next,
            ControlFlow::Break(exit) => return Ok(exit),
        }
        if session.remote.is_some() {
            resume = None;
        }
        let now = Instant::now();
        connection = connection.expire(now, &mut ui, &mut screen.page, &mut session.detach)?;
        if let Some(error) = session
            .clipboard
            .poll(provider, terminal.writer(), &mut connection)?
        {
            ui.show_error(ErrorReport::capture(&error));
        }

        session.update_page_availability(&connection);
        let editing = screen.editing(&connection, &session);
        session.apply_effects(
            &connection,
            &mut screen,
            &mut ui,
            launcher,
            client_id,
            &wake,
        )?;
        if !connection.draining() && !session.detach.sent_on_connection() {
            session.synchronize_workspace(&mut connection, &mut ui, &screen)?;
        }
        ui.dirty |=
            session.workbench.poll_syntax() || session.workbench.statuslines.loading_due(now);
        if let Some(remote) = &session.remote {
            ui.dirty |= session.workbench.poll_git_jump(&remote.state)?;
        }
        if let Some(message) = session.workbench.take_git_selection_notice() {
            ui.show_notice(message);
        }
        screen.prepare_confirmation(terminal, editing, &mut connection, &mut session, &mut ui)?;
        ui.dirty |= session
            .workbench
            .set_terminal_background(terminal.background_color());
        if ui.dirty || !connection.attached() || screen.session_menu_active() {
            screen.update_pages(&mut session, editing);
            screen.render(terminal, &connection, &mut session, &mut ui, editing)?;
        }
        if !connection.draining()
            && !session.detach.sent_on_connection()
            && let Some(active) = connection.synchronized_mut()
        {
            for message in session.workbench.documents.inlay_hint_requests() {
                active.send(&message)?;
            }
        }

        match session.process_input(&mut screen, terminal, editing, &mut connection, &mut ui)? {
            InputOutcome::Continue => {}
            InputOutcome::CancelConnection => {
                let Some(next) =
                    connection.cancel(&mut screen.page, resume.is_some(), &mut session.detach)?
                else {
                    return Ok(ClientExit::Quit);
                };
                connection = next;
                ui.dirty = true;
            }
            InputOutcome::RestartConnection => {
                match connection.retry(&mut screen.page, resume, client_id) {
                    ControlFlow::Break(restart) => return Ok(ClientExit::Restart(restart)),
                    ControlFlow::Continue(next) => connection = next,
                }
            }
            InputOutcome::Exit => return Ok(ClientExit::Quit),
        }
    }
}

enum InputEvent {
    Terminal(crossterm::event::Event),
    Replay(ReceivedInput),
}

enum InputOutcome {
    Continue,
    CancelConnection,
    RestartConnection,
    Exit,
}

struct ClientSession<C: Clipboard> {
    remote: Option<RemoteStateCache>,
    workbench: Workbench,
    commands: ClientCommands,
    code_actions: CodeActions,
    positions: WorkspaceViewSync,
    detach: ClientDetach,
    effects: VecDeque<workbench::Effect>,
    clipboard: ClipboardActions<C::ReadJob, C::WriteJob>,
    pages_available: bool,
}

impl<C: Clipboard> ClientSession<C> {
    fn new() -> Self {
        Self {
            remote: None,
            workbench: Workbench::default(),
            commands: ClientCommands::new(),
            code_actions: CodeActions::default(),
            positions: WorkspaceViewSync::default(),
            detach: ClientDetach::Idle,
            effects: VecDeque::new(),
            clipboard: ClipboardActions::new(),
            pages_available: false,
        }
    }

    fn process_input(
        &mut self,
        screen: &mut ClientScreen,
        terminal: &mut impl TerminalIo,
        editing: bool,
        connection: &mut ClientConnection,
        ui: &mut ClientUiState,
    ) -> Result<InputOutcome> {
        let Some(event) = self.next_input(terminal, connection, ui)? else {
            return Ok(InputOutcome::Continue);
        };
        if connection.waiting_for_exit() {
            return Ok(InputOutcome::Continue);
        }
        screen.dispatch(event, terminal, editing, connection, self, ui)
    }

    fn next_input(
        &mut self,
        terminal: &mut impl TerminalIo,
        connection: &ClientConnection,
        ui: &mut ClientUiState,
    ) -> Result<Option<InputEvent>> {
        let poll_timeout = self
            .workbench
            .statuslines
            .loading_poll_timeout(Instant::now(), EVENT_POLL_INTERVAL);
        let pending = if self.synchronized(connection) {
            self.commands.next_input(&mut self.workbench)
        } else {
            None
        };
        let event = match pending {
            Some(DeferredInput::Edit(pane, edit)) => {
                let state = &self
                    .remote
                    .as_ref()
                    .expect("a synchronized session has a snapshot")
                    .state;
                let result = self.workbench.resume_file_edit(pane, edit, state);
                self.accept_input(result, true, ui)?;
                return Ok(None);
            }
            Some(DeferredInput::Event(event)) => InputEvent::Replay(event),
            None => return Ok(terminal.poll_event(poll_timeout)?.map(InputEvent::Terminal)),
        };
        Ok(Some(event))
    }

    fn update_page_availability(&mut self, connection: &ClientConnection) {
        if !connection.attached() {
            self.code_actions.disconnect();
            self.workbench.close_code_actions();
            self.commands.cancel_file_requests();
            self.workbench.clear_file_input();
        }
        let synchronized = self.synchronized(connection);
        if self.pages_available != synchronized {
            self.workbench.set_pages_available(synchronized);
            if !synchronized {
                self.workbench.editor.clear_pending_theme_preview();
            }
            self.pages_available = synchronized;
        }
    }

    const fn synchronized(&self, connection: &ClientConnection) -> bool {
        connection.synchronized() && !connection.draining() && self.remote.is_some()
    }

    #[expect(
        clippy::too_many_lines,
        reason = "The effect drain preserves queue order while deciding which effects can run locally and which require a synchronized connection."
    )]
    fn apply_effects(
        &mut self,
        connection: &ClientConnection,
        screen: &mut ClientScreen,
        ui: &mut ClientUiState,
        launcher: Option<&dyn SessionMenuLauncher>,
        client_id: &str,
        wake: &Arc<WakeSignal>,
    ) -> Result<()> {
        let synchronized = self.synchronized(connection);
        if let Some((id, result)) = self.clipboard.take_local_result()
            && let Some(state) = &self.remote
        {
            self.effects
                .extend(self.workbench.paste_clipboard(id, result, &state.state)?);
            ui.dirty = true;
        }
        if synchronized && let Some(state) = &self.remote {
            self.effects
                .extend(self.workbench.retire_unused_git_documents(&state.state));
        }
        while let Some(effect) = self.effects.pop_front() {
            match effect {
                workbench::Effect::IndexWriteFailed => {
                    if self.commands.cancel_queued_commits() {
                        let status = ui.notice.get_or_insert_default();
                        status.errors.push(ErrorReport::message(
                            "Commit cancelled because an earlier Git index update failed",
                        ));
                        ui.dirty = true;
                    }
                }
                workbench::Effect::Command(action) => {
                    if crate::pages::Pages::writes_git_index(
                        &action,
                        self.workbench.editor.catalog(),
                    ) && let Err(error) = self.workbench.documents.check_index_write()
                    {
                        ui.show_error(ErrorReport::capture(&error));
                        continue;
                    }
                    let completion = OperationCompletion::for_action(&action, &self.workbench);
                    if synchronized {
                        if let CommandAction::SetTheme { name, .. } = &action {
                            self.workbench
                                .editor
                                .hold_theme_preview(self.commands.interaction(), name);
                        }
                        self.commands.enqueue(action, completion, &self.workbench);
                    } else {
                        let reason = "Workspace unavailable; command was not submitted";
                        completion.not_submitted(
                            &mut self.workbench,
                            self.commands.interaction(),
                            reason,
                        );
                        ui.show_notice(reason);
                    }
                }
                workbench::Effect::ReloadDocument { buffer_id } => {
                    if synchronized {
                        self.commands.enqueue_reload(buffer_id);
                    } else {
                        self.workbench.documents.cancel_queued_reload(buffer_id);
                        ui.show_notice("Workspace unavailable; command was not submitted");
                    }
                }
                workbench::Effect::Restart(_)
                | workbench::Effect::CodeActions(_)
                | workbench::Effect::PendingScript(_)
                | workbench::Effect::FormatDocument(_)
                | workbench::Effect::OpenDocument { .. }
                | workbench::Effect::DocumentJump { .. }
                    if !synchronized =>
                {
                    ui.show_notice("Workspace unavailable; command was not submitted");
                }
                workbench::Effect::CodeActions(query) => {
                    self.code_actions.open(query, Instant::now());
                }
                workbench::Effect::PendingScript(script) => self.commands.enqueue_script(script),
                workbench::Effect::FormatDocument(source) => {
                    self.commands.enqueue_format(source);
                }
                workbench::Effect::OpenDocument { view_id, path } => {
                    self.commands.enqueue(
                        CommandAction::OpenDocument { path },
                        OperationCompletion::OpenDocument { view_id },
                        &self.workbench,
                    );
                }
                workbench::Effect::DocumentJump { source, action } => {
                    self.commands.enqueue(
                        action,
                        OperationCompletion::DocumentJump(source),
                        &self.workbench,
                    );
                }
                workbench::Effect::ClipboardRead { id, primary } => {
                    self.clipboard.read_for_editor(id, primary);
                }
                workbench::Effect::ClipboardWrite { primary, text } => {
                    self.clipboard.copy(primary, text);
                }
                workbench::Effect::CopySymbolName { position, word } => {
                    self.clipboard.copy_symbol_name(position, word);
                }
                workbench::Effect::CopySessionId => {
                    if let Some(remote) = &self.remote {
                        self.clipboard.copy(false, remote.session_id.0.clone());
                    } else {
                        ui.show_notice("No session attached");
                    }
                }
                workbench::Effect::Notice(message) => ui.show_notice(message),
                workbench::Effect::Error(error) => ui.show_error(error),
                workbench::Effect::Restart(target) => {
                    if self.detach.requested() {
                        continue;
                    }
                    let remote = self
                        .remote
                        .as_ref()
                        .expect("a synchronized session has a snapshot");
                    match PendingRestart::prepare(
                        target,
                        connection,
                        remote,
                        launcher.map(|_| client_id),
                    ) {
                        Ok(restart) => {
                            if let Err(notice) = self.detach.request(
                                &self.workbench,
                                &remote.state,
                                LeaveTarget::Restart(restart),
                            ) {
                                ui.show_notice(notice);
                            }
                        }
                        Err(error) => ui.show_error(ErrorReport::capture(&error)),
                    }
                }
                workbench::Effect::OpenSessionManager => {
                    if !self.detach.requested()
                        && let Some(remote) = &self.remote
                    {
                        screen.open_session_menu(
                            launcher,
                            connection,
                            remote,
                            &mut self.workbench,
                            wake,
                            ui,
                        );
                    }
                }
            }
            ui.dirty = true;
        }
        Ok(())
    }

    fn synchronize_workspace(
        &mut self,
        connection: &mut ClientConnection,
        ui: &mut ClientUiState,
        screen: &ClientScreen,
    ) -> Result<()> {
        if let (Some(active), Some(remote)) = (connection.synchronized_mut(), &self.remote) {
            if self
                .commands
                .queue_workspace_action(&remote.state, &mut self.workbench, ui)
            {
                ui.dirty = true;
            }

            self.workbench.cancel_stale_search_resolution();
            if let Some(message) = self.commands.update_stack_documents(&mut self.workbench) {
                active.send(&message)?;
            }
            for request in self.workbench.documents.requests() {
                active.send(&ClientMessage::Document(request))?;
            }
            for request in self.workbench.statuslines.requests() {
                active.send(&request)?;
            }
            if let Some(interest) = self.workbench.pages.cache_interest() {
                active.send(&interest)?;
            }
            for message in self
                .workbench
                .pages
                .take_ready_requests(&self.workbench.documents)
            {
                active.send(&message)?;
            }

            // The key that opens a page can already emit events for its new subscription.
            self.commands.resume_page_commands(
                &remote.server_instance,
                active,
                &self.workbench,
                self.detach.leaving(),
            )?;
            self.commands.submit_ready(
                remote,
                active,
                &mut self.positions,
                &mut self.workbench,
                ui,
                &mut self.effects,
            )?;

            let target = if self.detach.requested()
                || screen.session_menu_active()
                || self.commands.code_actions_blocked()
            {
                None
            } else {
                self.workbench.code_action_target(&remote.state)
            };
            self.code_actions.synchronize(
                target,
                Instant::now(),
                active,
                &mut self.workbench,
                ui,
            )?;
            if let Some(menu) = self.workbench.code_action_menu() {
                self.commands.offer_code_actions(menu);
            }

            let saved =
                if self.workbench.workspace_view_ready() && self.workbench.detach_synchronized() {
                    self.positions
                        .synchronize(self.workbench.workspace_view(&remote.state), active)?
                } else {
                    None
                };
            if saved.is_some() {
                self.commands
                    .acknowledge_saved_pages(active, &remote.server_instance)?;
            }
            let ready_to_detach = saved.as_ref().filter(|_| {
                self.commands.is_idle()
                    && self.clipboard.is_idle()
                    && self.effects.is_empty()
                    && !self.workbench.has_pending_file_input()
            });
            ui.dirty |= ready_to_detach.is_some() && self.detach.leaving();
            if let Some(notice) = self.detach.send_if_ready(
                active,
                &self.workbench,
                &remote.state,
                ready_to_detach,
            )? {
                ui.show_notice(notice);
            }
        }
        Ok(())
    }

    fn accept_input(
        &mut self,
        result: Result<Vec<workbench::Effect>>,
        synchronized: bool,
        ui: &mut ClientUiState,
    ) -> Result<InputOutcome> {
        self.commands.next_interaction();
        match result {
            Ok(effects) => {
                let state = &self
                    .remote
                    .as_ref()
                    .expect("the workbench receives input only after a snapshot")
                    .state;
                for effect in effects {
                    if !synchronized
                        && matches!(
                            effect,
                            workbench::Effect::Restart(_) | workbench::Effect::PendingScript(_)
                        )
                    {
                        ui.show_notice("Workspace unavailable; command was not submitted");
                        continue;
                    }
                    if !synchronized && let workbench::Effect::Command(action) = &effect {
                        if let Some(exit) = OfflineExit::for_action(action, &self.workbench, state)
                        {
                            if let Some(notice) = self.workbench.offline_leave_notice(state) {
                                ui.show_notice(notice);
                            } else if !self.commands.is_idle() {
                                ui.show_notice(
                                    "Workspace unavailable; reconnect to resolve pending commands before leaving",
                                );
                            } else {
                                match exit {
                                    OfflineExit::Quit => return Ok(InputOutcome::Exit),
                                    OfflineExit::StopServer => anyhow::bail!(
                                        "Workspace unavailable; the client exited and the server stop was not requested"
                                    ),
                                }
                            }
                            continue;
                        }
                        let reason = "Workspace unavailable; command was not submitted";
                        OperationCompletion::for_action(action, &self.workbench).not_submitted(
                            &mut self.workbench,
                            self.commands.interaction(),
                            reason,
                        );
                        ui.show_notice(reason);
                    } else {
                        self.effects.push_back(effect);
                    }
                }
            }
            Err(error) => ui.show_error(ErrorReport::capture(&error)),
        }
        ui.dirty = true;
        Ok(InputOutcome::Continue)
    }
}
