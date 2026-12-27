use std::{collections::VecDeque, ops::ControlFlow, sync::Arc, time::Instant};

use anyhow::Result;
use zess_error::ErrorReport;
use zess_ipc::WakeSignal;
use zess_protocol::{ClientMessage, CommandAction};

use crate::{
    ClientConnection, ClientUiState, Clipboard, ConnectionFactory, EVENT_POLL_INTERVAL,
    ReceivedInput, RemoteStateCache, SessionMenuLauncher, TerminalIo,
    client_commands::{ClientCommands, DeferredInput, OperationCompletion},
    client_connection::AttachRequest,
    client_detach::{ClientDetach, OfflineExit},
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
    factory: Box<dyn ConnectionFactory>,
    client_id: &str,
    files: &[String],
    terminal: &mut impl TerminalIo,
    provider: &mut C,
    launcher: Option<&dyn SessionMenuLauncher>,
) -> Result<Option<Box<dyn ConnectionFactory>>> {
    let wake = terminal.wake_signal();
    let mut screen = ClientScreen::new(factory.as_ref(), terminal)?;
    let mut connection = ClientConnection::disconnected(factory);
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
                session: session.remote.as_ref().map(|remote| &remote.session_id),
                size: screen.size,
            },
        )?
        else {
            return Ok(None);
        };
        connection = next;

        match session.receive(connection, &screen, &mut ui, !files.is_empty())? {
            ControlFlow::Continue(next) => connection = next,
            ControlFlow::Break(factory) => return Ok(factory),
        }
        let now = Instant::now();
        connection = connection.expire(now, &mut ui)?;
        if let Some(error) = session
            .clipboard
            .poll(provider, terminal.writer(), &mut connection)?
        {
            ui.show_error(ErrorReport::capture(&error));
        }

        session.update_page_availability(&connection);
        let editing = screen.editing(&connection, &session);
        session.apply_effects(&connection, &mut screen, &mut ui, launcher, &wake)?;
        if !connection.draining() {
            session.synchronize_workspace(&mut connection, &mut ui, &screen)?;
        }
        ui.dirty |=
            session.workbench.poll_syntax() || session.workbench.statuslines.loading_due(now);
        if let Some(remote) = &session.remote {
            ui.dirty |= session.workbench.poll_git_jump(&remote.state)?;
        }
        screen.render(terminal, &connection, &mut session, &mut ui, editing)?;
        if !connection.draining()
            && let Some(active) = connection.synchronized_mut()
        {
            for message in session.workbench.documents.inlay_hint_requests() {
                active.send(&message)?;
            }
        }

        let Some(event) = session.next_input(terminal, &connection, &mut ui)? else {
            continue;
        };
        if connection.waiting_for_exit() {
            continue;
        }
        match screen.dispatch(
            event,
            terminal,
            editing,
            &mut connection,
            &mut session,
            &mut ui,
        )? {
            InputOutcome::Continue => {}
            InputOutcome::CancelConnection => {
                let Some(next) = connection.cancel(&mut screen.page)? else {
                    return Ok(None);
                };
                connection = next;
                ui.dirty = true;
            }
            InputOutcome::RestartConnection => connection = connection.restart(&mut screen.page),
            InputOutcome::Exit => return Ok(None),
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
                workbench::Effect::CodeActions(_)
                | workbench::Effect::OpenDocument { .. }
                | workbench::Effect::DocumentJump { .. }
                    if !synchronized =>
                {
                    ui.show_notice("Workspace unavailable; command was not submitted");
                }
                workbench::Effect::CodeActions(query) => {
                    self.code_actions.open(query, Instant::now());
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
                workbench::Effect::Notice(message) => ui.show_notice(message),
                workbench::Effect::Error(error) => ui.show_error(error),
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
                self.detach.requested(),
            )?;
            self.commands.submit_ready(
                &remote.server_instance,
                active,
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

            let saved = self.workbench.workspace_view_ready()
                && self.workbench.detach_synchronized()
                && self
                    .positions
                    .synchronize(self.workbench.workspace_view(&remote.state), active)?;
            if saved {
                self.commands
                    .acknowledge_saved_pages(active, &remote.server_instance)?;
            }
            let ready_to_detach = saved && self.commands.is_idle() && self.clipboard.is_idle();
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
