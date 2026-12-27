use std::{sync::Arc, time::Instant};

use anyhow::{Context, Result};
use crossterm::event::{Event, KeyCode, KeyEventKind, KeyModifiers};
use zess_error::ErrorReport;
use zess_ipc::WakeSignal;
use zess_protocol::{ClientMessage, ServerMessage, SessionStatus, workspace_view::DocumentPane};
use zess_ui::{Frame, MouseEvent};

use crate::{
    ClickTracker, ClientConnection, ClientUiState, Clipboard, ConnectionFactory, ConnectionPage,
    RemoteStateCache, SessionMenu, SessionMenuAction, SessionMenuLauncher, TerminalIo,
    client_detach::LeaveTarget,
    encode_key, session_menu,
    terminal_frame::{PresentedFrame, render},
    workbench,
};

use super::{ClientSession, InputEvent, InputOutcome};

enum WorkspaceFrame {
    Hidden,
    Visible,
    Retained(DocumentPane),
}

impl WorkspaceFrame {
    fn can_retain(&self, pane: DocumentPane) -> bool {
        match self {
            Self::Hidden => false,
            Self::Visible => true,
            Self::Retained(waiting) => *waiting == pane,
        }
    }
}

pub(super) struct ClientScreen {
    pub(super) page: ConnectionPage,
    pub(super) focus: TerminalFocus,
    pub(super) size: (u16, u16),
    frame: Frame,
    presented: Option<PresentedFrame>,
    workspace_frame: WorkspaceFrame,
    menu: Option<EmbeddedSessionMenu>,
    clicks: ClickTracker,
    show_initial_progress: bool,
}

impl ClientScreen {
    pub(super) fn new(
        factory: &dyn ConnectionFactory,
        terminal: &mut impl TerminalIo,
    ) -> Result<Self> {
        let (width, height) = terminal.size().unwrap_or((80, 24));
        let show_initial_progress = factory.show_initial_progress();
        let focus = TerminalFocus::new(factory.is_remote());
        let mut page = ConnectionPage::new(factory.display_target().to_owned());
        terminal.set_mouse_capture(false)?;
        let mut presented = None;
        if show_initial_progress {
            let initial = page.frame(width, height, None);
            render(
                terminal.writer(),
                &initial,
                width,
                height,
                None,
                &mut presented,
            )?;
        }
        Ok(Self {
            page,
            focus,
            size: (width, height),
            frame: Frame {
                width,
                height,
                ..Frame::default()
            },
            presented,
            workspace_frame: WorkspaceFrame::Hidden,
            menu: None,
            clicks: ClickTracker::default(),
            show_initial_progress,
        })
    }

    pub(super) const fn editing(
        &self,
        connection: &ClientConnection,
        session: &ClientSession<impl Clipboard>,
    ) -> bool {
        session.remote.is_some()
            && !self.page.needs_attention()
            && !matches!(connection, ClientConnection::Failed { .. })
    }

    pub(super) fn open_session_menu(
        &mut self,
        launcher: Option<&dyn SessionMenuLauncher>,
        connection: &ClientConnection,
        remote: &RemoteStateCache,
        workbench: &mut workbench::Workbench,
        wake: &Arc<WakeSignal>,
        ui: &mut ClientUiState,
    ) {
        match launcher
            .context("Session Manager is unavailable")
            .and_then(|launcher| {
                launcher.open(
                    &remote.session_id,
                    &remote.state.workspace_root,
                    connection
                        .factory()
                        .and_then(|factory| factory.session_menu_source()),
                    wake.clone(),
                )
            }) {
            Ok(menu) => {
                workbench.documents.clear_inlay_hints(|_, _| true);
                let catalog = workbench.editor.catalog().cloned().unwrap_or_default();
                self.menu = Some(EmbeddedSessionMenu::new(menu, catalog));
                self.clicks = ClickTracker::default();
            }
            Err(error) => ui.show_error(ErrorReport::capture(&error)),
        }
    }

    pub(super) fn render(
        &mut self,
        terminal: &mut impl TerminalIo,
        connection: &ClientConnection,
        session: &mut ClientSession<impl Clipboard>,
        ui: &mut ClientUiState,
        editing: bool,
    ) -> Result<()> {
        let (width, height) = self.size;
        ui.dirty |= session
            .workbench
            .set_terminal_background(terminal.background_color());
        if let (Some(manager), Some(remote)) = (&mut self.menu, &session.remote) {
            self.workspace_frame = WorkspaceFrame::Hidden;
            manager.render(
                terminal,
                &remote.state,
                (width, height),
                ui.notice(&remote.state.status),
                ui.dirty,
                &mut self.presented,
            )?;
            ui.dirty = false;
        } else if ui.dirty || !connection.attached() {
            if editing {
                let state = &session.remote.as_ref().unwrap().state;
                let frame = session.workbench.render(state, width, height)?;
                let unobstructed =
                    ui.notice(&state.status).is_none() && !session.detach.requested();
                if unobstructed
                    && let Some(pane) = session.workbench.pending_fullscreen_document(state)
                    && self.workspace_frame.can_retain(pane)
                {
                    self.workspace_frame = WorkspaceFrame::Retained(pane);
                    self.clicks = ClickTracker::default();
                    ui.dirty = false;
                    return Ok(());
                }
                self.workspace_frame = if unobstructed && session.workbench.workspace_available() {
                    WorkspaceFrame::Visible
                } else {
                    WorkspaceFrame::Hidden
                };
                self.frame = frame;
                if crate::style::uses_terminal_background(&self.frame.styles) {
                    terminal.request_background_color()?;
                }
            }
            terminal.set_mouse_capture(
                self.frame.mouse_enabled && editing && !session.detach.requested(),
            )?;
            if !terminal.mouse_capture() {
                self.clicks = ClickTracker::default();
            }
            let (width, height) = terminal
                .size()
                .unwrap_or((self.frame.width, self.frame.height));
            self.show_initial_progress |= self.page.awaiting_input();
            if editing {
                let status = &session.remote.as_ref().unwrap().state.status;
                let notice = ui.notice(status).filter(|notice| {
                    !notice.errors.is_empty()
                        || session.detach.requested()
                        || (!session.workbench.editor.external_prompt()
                            && (session.synchronized(connection)
                                || !session.workbench.editor.prompt_active()))
                });
                render(
                    terminal.writer(),
                    &self.frame,
                    width,
                    height,
                    notice,
                    &mut self.presented,
                )?;
            } else if self.show_initial_progress
                || session.remote.is_some()
                || matches!(connection, ClientConnection::Failed { .. })
            {
                self.workspace_frame = WorkspaceFrame::Hidden;
                let failure;
                let notice = match connection {
                    ClientConnection::Failed { error, .. } => {
                        self.page.failed = true;
                        failure = SessionStatus::from_error(error);
                        Some(&failure)
                    }
                    ClientConnection::Disconnected { .. } => ui.notice.as_ref(),
                    _ => None,
                };
                let panel = self.page.frame_with_notice(
                    width,
                    height,
                    session.remote.as_ref().map(|_| &self.frame),
                    notice,
                );
                render(
                    terminal.writer(),
                    &panel,
                    width,
                    height,
                    None,
                    &mut self.presented,
                )?;
            }
            ui.dirty = false;
        }
        Ok(())
    }

    pub(super) fn dispatch(
        &mut self,
        input: InputEvent,
        terminal: &impl TerminalIo,
        editing: bool,
        connection: &mut ClientConnection,
        session: &mut ClientSession<impl Clipboard>,
        ui: &mut ClientUiState,
    ) -> Result<InputOutcome> {
        let (event, replay) = match input {
            InputEvent::Terminal(event) => (event, false),
            InputEvent::Replay(event) => (event, true),
        };
        let new_input = match &event {
            Event::Paste(_) => true,
            Event::Key(key) => key.kind != KeyEventKind::Release,
            _ => false,
        };
        let observed_focus = match event {
            Event::FocusGained => Some(true),
            Event::FocusLost => Some(false),
            _ => new_input.then_some(true),
        };
        if let Some(focused) = observed_focus {
            ui.dirty |= session.workbench.set_terminal_focused(focused);
            self.focus.observe(focused, connection)?;
        }
        if matches!(event, Event::FocusGained | Event::FocusLost) {
            return Ok(InputOutcome::Continue);
        }
        if self.menu.is_some() && !matches!(event, Event::Resize(..)) {
            if !matches!(event, Event::Mouse(_)) || terminal.mouse_capture() {
                self.dispatch_menu(event, new_input, session, ui);
            }
            return Ok(InputOutcome::Continue);
        }
        if !editing
            && !connection.attached()
            && let Some(outcome) = self.dispatch_connection(&event, connection, ui)
        {
            return Ok(outcome);
        }
        let synchronized = session.synchronized(connection);
        if synchronized && new_input {
            ui.dismiss_notice(session.remote.as_ref());
        }
        if !matches!(event, Event::Mouse(_)) {
            self.clicks = ClickTracker::default();
        }
        if let Event::Resize(new_width, new_height) = event {
            self.presented = None;
            self.workspace_frame = WorkspaceFrame::Hidden;
            self.size = (new_width, new_height);
            session.workbench.resize_pages(new_width, new_height);
            ui.dirty = true;
            if let Some(active) = connection.attached_mut() {
                active.send(&ClientMessage::Resize {
                    width: new_width,
                    height: new_height,
                })?;
            }
            return Ok(InputOutcome::Continue);
        }
        if !editing
            || session.detach.blocks_input()
            || session.commands.blocks_input(connection.draining())
        {
            return Ok(InputOutcome::Continue);
        }
        if !replay {
            let queued = if session.workbench.file_layer().is_some() {
                session.workbench.queued_file_input()
            } else {
                session.commands.input_before_open()
            };
            if let Some(events) = queued {
                if new_input {
                    events.push_back(event);
                }
                return Ok(InputOutcome::Continue);
            }
        }
        if matches!(self.workspace_frame, WorkspaceFrame::Retained(_)) {
            let pointer =
                matches!(event, Event::Mouse(mouse) if crate::mouse_kind(mouse.kind).is_some());
            if new_input || pointer {
                self.workspace_frame = WorkspaceFrame::Hidden;
                ui.dirty = true;
            }
            // A click on the old pixels cannot target the incoming document.
            if pointer {
                return Ok(InputOutcome::Continue);
            }
        }
        self.dispatch_workbench(event, terminal, synchronized, session, ui)
    }

    fn dispatch_connection(
        &mut self,
        event: &Event,
        connection: &ClientConnection,
        ui: &mut ClientUiState,
    ) -> Option<InputOutcome> {
        let cancel = matches!(event, Event::Key(key)
            if key.kind != KeyEventKind::Release && (key.code == KeyCode::Esc
                || (key.code == KeyCode::Char('c') && key.modifiers.contains(KeyModifiers::CONTROL))
                || (key.code == KeyCode::Char('z') && key.modifiers.contains(KeyModifiers::CONTROL))));
        if cancel {
            return Some(InputOutcome::CancelConnection);
        }
        if self.page.cancelling {
            return Some(InputOutcome::Continue);
        }
        if matches!(connection, ClientConnection::Failed { .. })
            && matches!(event, Event::Key(key) if key.kind != KeyEventKind::Release && key.code == KeyCode::Char('r'))
        {
            return Some(InputOutcome::RestartConnection);
        }
        if self.page.event(event) {
            ui.dirty = true;
            return Some(InputOutcome::Continue);
        }
        None
    }

    fn dispatch_menu(
        &mut self,
        event: Event,
        new_input: bool,
        session: &mut ClientSession<impl Clipboard>,
        ui: &mut ClientUiState,
    ) {
        let menu = self
            .menu
            .as_mut()
            .expect("the Session Manager receives input while open");
        let remote = session
            .remote
            .as_ref()
            .expect("the Session Manager opens after attachment");
        if new_input {
            ui.dismiss_notice(Some(remote));
        }
        let scroll_lines = remote.state.editor_options.scroll_lines;
        match menu.event(event, &mut self.clicks, self.size, scroll_lines) {
            Ok(SessionMenuAction::Continue | SessionMenuAction::Prompt { .. }) => {}
            Ok(SessionMenuAction::Close) => self.menu = None,
            Ok(SessionMenuAction::Switch(factory)) => {
                let notice = match session.detach.request(
                    &session.workbench,
                    &remote.state,
                    LeaveTarget::Switch(factory),
                ) {
                    Ok(()) => {
                        self.menu = None;
                        "Synchronizing before switching sessions…".into()
                    }
                    Err(notice) => notice,
                };
                ui.show_notice(notice);
            }
            Err(error) => ui.show_error(ErrorReport::capture(&error)),
        }
        ui.dirty = true;
    }

    fn dispatch_workbench(
        &mut self,
        event: Event,
        terminal: &impl TerminalIo,
        synchronized: bool,
        session: &mut ClientSession<impl Clipboard>,
        ui: &mut ClientUiState,
    ) -> Result<InputOutcome> {
        let (width, height) = self.size;
        let state = &session
            .remote
            .as_ref()
            .expect("the workbench receives input once a session snapshot is available")
            .state;
        let result = match event {
            Event::Key(key) if key.kind != KeyEventKind::Release => {
                if key.code == KeyCode::Char('z') && key.modifiers.contains(KeyModifiers::CONTROL) {
                    let notice =
                        match session
                            .detach
                            .request(&session.workbench, state, LeaveTarget::Detach)
                        {
                            Ok(()) => "Synchronizing before detach…".into(),
                            Err(notice) => notice,
                        };
                    ui.show_notice(notice);
                    Ok(Vec::new())
                } else if session.detach.requested() && key.code == KeyCode::Esc {
                    session.detach.cancel();
                    ui.notice = None;
                    Ok(Vec::new())
                } else {
                    let Some(key) = encode_key(key) else {
                        return Ok(InputOutcome::Continue);
                    };
                    session.workbench.key(&key, state, width)
                }
            }
            Event::Paste(text) => session.workbench.paste(text, state),
            Event::Mouse(mouse) if terminal.mouse_capture() => {
                let Some(kind) =
                    self.clicks
                        .at(mouse.kind, mouse.column, mouse.row, Instant::now())
                else {
                    return Ok(InputOutcome::Continue);
                };
                session.workbench.mouse(
                    &MouseEvent {
                        kind,
                        column: mouse.column,
                        row: mouse.row,
                    },
                    state,
                    width,
                    height,
                )
            }
            _ => return Ok(InputOutcome::Continue),
        };
        session.accept_input(result, synchronized, ui)
    }
}

pub(super) enum TerminalFocus {
    Local,
    Remote { generation: u64, focused: bool },
}

impl TerminalFocus {
    const fn new(remote: bool) -> Self {
        if remote {
            Self::Remote {
                generation: 0,
                focused: true,
            }
        } else {
            Self::Local
        }
    }

    pub(super) const fn message(&self) -> Option<ClientMessage> {
        let Self::Remote {
            generation,
            focused,
        } = *self
        else {
            return None;
        };
        Some(ClientMessage::TerminalFocus {
            generation,
            focused,
        })
    }

    fn observe(&mut self, focused: bool, connection: &mut ClientConnection) -> Result<()> {
        let Self::Remote {
            generation,
            focused: previous,
        } = self
        else {
            return Ok(());
        };
        if *previous == focused {
            return Ok(());
        }
        *generation += 1;
        *previous = focused;
        if let Some(active) = connection.attached_mut()
            && let Some(message) = self.message()
        {
            active.send(&message)?;
        }
        Ok(())
    }

    pub(super) fn filter_message(&self, message: ServerMessage) -> Option<ServerMessage> {
        match message {
            ServerMessage::ResourceForFocusGeneration {
                focus_generation,
                replaceable,
                update,
            } => {
                let current = matches!(self, Self::Remote { generation, focused: true }
                    if *generation == focus_generation);
                if !current && replaceable {
                    return None;
                }
                Some(ServerMessage::Resource { update })
            }
            message => Some(message),
        }
    }
}

struct EmbeddedSessionMenu {
    layer: session_menu::SessionManagerLayer,
    presented: Option<Frame>,
}

impl EmbeddedSessionMenu {
    fn new(menu: Box<dyn SessionMenu>, catalog: zess_plugin::BindingCatalog) -> Self {
        Self {
            layer: session_menu::SessionManagerLayer::new(menu, catalog),
            presented: None,
        }
    }

    fn render(
        &mut self,
        terminal: &mut impl TerminalIo,
        state: &zess_protocol::SessionSnapshot,
        (width, height): (u16, u16),
        notice: Option<&SessionStatus>,
        dirty: bool,
        presented: &mut Option<PresentedFrame>,
    ) -> Result<()> {
        let frame = self.layer.frame(
            width,
            height,
            state.styles.clone(),
            state.editor_options.mouse,
        );
        terminal.set_mouse_capture(frame.mouse_enabled)?;
        if dirty || self.presented.as_ref() != Some(&frame) {
            render(terminal.writer(), &frame, width, height, notice, presented)?;
            self.presented = Some(frame);
        }
        Ok(())
    }

    fn event(
        &mut self,
        event: Event,
        clicks: &mut ClickTracker,
        (width, height): (u16, u16),
        scroll_lines: usize,
    ) -> Result<SessionMenuAction> {
        let action = self.layer.event(event, clicks, width, height, scroll_lines);
        self.presented = None;
        action
    }
}
