use std::sync::Arc;

use anyhow::{Context, Result};
use crossterm::event::{Event, KeyCode, KeyEventKind, KeyModifiers};
use zess_error::ErrorReport;
use zess_ipc::WakeSignal;
use zess_protocol::{ClientMessage, ServerMessage, SessionStatus, workspace_view::DocumentPane};
use zess_ui::Frame;

use crate::{
    ClickTracker, ClientConnection, ClientUiState, Clipboard, ConnectionFactory, ConnectionPage,
    ReceivedInput, RemoteStateCache, SessionMenu, SessionMenuAction, SessionMenuLauncher,
    TerminalIo,
    client_detach::{ClientDetach, LeaveTarget},
    confirmation::{confirmation_key, drain_confirmation_input},
    editor::ClientEditor,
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
    confirmation_visible: bool,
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
            confirmation_visible: false,
        })
    }

    pub(super) const fn editing(
        &self,
        connection: &ClientConnection,
        session: &ClientSession<impl Clipboard>,
    ) -> bool {
        session.remote.is_some()
            && !session.detach.recovering()
            && !self.page.needs_attention()
            && !matches!(
                connection,
                ClientConnection::Failed { .. } | ClientConnection::Cancelling { .. }
            )
    }

    pub(super) const fn session_menu_active(&self) -> bool {
        self.menu.is_some()
    }

    fn confirming(&self, session: &ClientSession<impl Clipboard>, editing: bool) -> bool {
        if let Some(menu) = &self.menu {
            return menu.layer.confirming();
        }
        editing
            && (matches!(session.detach, ClientDetach::Confirming(_))
                || session
                    .remote
                    .as_ref()
                    .is_some_and(|remote| session.workbench.confirmation_active(&remote.state)))
    }

    pub(super) fn prepare_confirmation(
        &mut self,
        terminal: &mut impl TerminalIo,
        editing: bool,
        connection: &mut ClientConnection,
        session: &mut ClientSession<impl Clipboard>,
        ui: &mut ClientUiState,
    ) -> Result<()> {
        let confirming = self.confirming(session, editing);
        if confirming && !self.confirmation_visible {
            // Typeahead belongs to the previous screen. Preserve focus and size changes.
            for event in drain_confirmation_input(terminal)? {
                self.dispatch(
                    InputEvent::Terminal(event),
                    terminal,
                    editing,
                    connection,
                    session,
                    ui,
                )?;
            }
            ui.dirty = true;
        }
        self.confirmation_visible = confirming;
        Ok(())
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

    pub(super) fn update_pages(
        &mut self,
        session: &mut ClientSession<impl Clipboard>,
        editing: bool,
    ) {
        let Some(remote) = &session.remote else {
            return;
        };
        let (width, height) = self.size;
        if let Some(manager) = &mut self.menu {
            manager.layer.update(width, height);
        } else if editing {
            session
                .workbench
                .prepare_frame(&remote.state, width, height);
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
        if let (Some(manager), Some(remote)) = (&mut self.menu, &session.remote) {
            self.workspace_frame = WorkspaceFrame::Hidden;
            manager.render(
                terminal,
                &remote.state,
                (width, height),
                ui,
                &session.workbench.editor,
                &mut self.presented,
            )?;
            ui.dirty = false;
        } else {
            if editing {
                let state = &session.remote.as_ref().unwrap().state;
                let frame = session.workbench.frame(state)?;
                let unobstructed = ui.notice(&state.status).is_none()
                    && !session.detach.requested()
                    && !session.workbench.confirmation_active(state);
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
                self.render_workspace(terminal, (width, height), connection, session, ui)?;
            } else if self.show_initial_progress
                || session.remote.is_some()
                || matches!(connection, ClientConnection::Failed { .. })
            {
                self.workspace_frame = WorkspaceFrame::Hidden;
                let panel =
                    self.connection_frame(connection, ui, session.remote.is_some(), width, height);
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

    fn render_workspace(
        &mut self,
        terminal: &mut impl TerminalIo,
        (width, height): (u16, u16),
        connection: &ClientConnection,
        session: &ClientSession<impl Clipboard>,
        ui: &ClientUiState,
    ) -> Result<()> {
        let state = &session.remote.as_ref().unwrap().state;
        let waiting = session.code_actions.notice();
        let restart = session
            .detach
            .render_restart_notice(&mut self.frame, &session.workbench.editor);
        let notice = restart
            .as_ref()
            .or_else(|| ui.notice(&state.status))
            .or(waiting.as_ref())
            .filter(|notice| {
                if session.detach.requested() {
                    return true;
                }
                if session.workbench.confirmation_active(state) {
                    return false;
                }
                !notice.errors.is_empty()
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
        )
    }

    fn connection_frame(
        &mut self,
        connection: &ClientConnection,
        ui: &ClientUiState,
        show_previous: bool,
        width: u16,
        height: u16,
    ) -> Frame {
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
        self.page
            .frame_with_notice(width, height, show_previous.then_some(&self.frame), notice)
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
        let replay = matches!(input, InputEvent::Replay(_));
        let event = match input {
            InputEvent::Terminal(event) => {
                let focus = match event {
                    Event::FocusGained | Event::Paste(_) => Some(true),
                    Event::FocusLost => Some(false),
                    Event::Key(key) if key.kind != KeyEventKind::Release => Some(true),
                    _ => None,
                };
                if let Some(focused) = focus {
                    ui.dirty |= session.workbench.set_terminal_focused(focused);
                    self.focus.observe(focused, connection)?;
                }
                if self.menu.is_none()
                    && !editing
                    && !connection.attached()
                    && let Some(outcome) = self.dispatch_connection(&event, connection, ui)
                {
                    return Ok(outcome);
                }
                if self
                    .presented
                    .as_mut()
                    .is_some_and(|frame| frame.handle_error_input(&event))
                {
                    self.clicks = ClickTracker::default();
                    ui.dirty = true;
                    return Ok(InputOutcome::Continue);
                }
                let Some(event) = self.clicks.receive(event) else {
                    return Ok(InputOutcome::Continue);
                };
                event
            }
            InputEvent::Replay(event) => event,
        };
        if matches!(event, ReceivedInput::Mouse(_)) && !terminal.mouse_capture() {
            return Ok(InputOutcome::Continue);
        }
        if !matches!(event, ReceivedInput::Resize(..)) {
            if let Some(menu) = &self.menu {
                if !replay || !menu.layer.confirming() {
                    self.dispatch_menu(event, session, ui);
                }
                return Ok(InputOutcome::Continue);
            }
            if editing
                && session
                    .detach
                    .handle_restart_input(&event, replay, &session.workbench.editor)
            {
                ui.dirty = true;
                return Ok(InputOutcome::Continue);
            }
            if replay && self.confirming(session, editing) {
                return Ok(InputOutcome::Continue);
            }
        }
        let synchronized = session.synchronized(connection);
        // Deferred input was received before the workspace edit reported its result.
        if !replay && synchronized && event.is_key_or_paste() {
            ui.dismiss_notice(session.remote.as_ref());
        }
        if !matches!(event, ReceivedInput::Resize(..))
            && (!editing
                || session.detach.blocks_input()
                || session.commands.blocks_input(connection.draining()))
        {
            return Ok(InputOutcome::Continue);
        }
        let Some(event) = session
            .commands
            .route_input(event, &mut session.workbench, synchronized)
        else {
            return Ok(InputOutcome::Continue);
        };
        if let ReceivedInput::Resize(new_width, new_height) = event {
            self.resize(new_width, new_height, session, connection)?;
            ui.dirty = true;
            return Ok(InputOutcome::Continue);
        }
        if matches!(self.workspace_frame, WorkspaceFrame::Retained(_)) {
            self.workspace_frame = WorkspaceFrame::Hidden;
            ui.dirty = true;
            // A click on the old pixels cannot target the incoming document.
            if matches!(event, ReceivedInput::Mouse(_)) {
                return Ok(InputOutcome::Continue);
            }
        }
        let escape = matches!(&event, ReceivedInput::Key(key) if key.code == KeyCode::Esc);
        if !matches!(&event, ReceivedInput::Mouse(mouse) if matches!(mouse.kind, zess_ui::MouseKind::Release))
            && let Some(active) = connection.attached_mut()
            && session.code_actions.interrupt(escape, active)?
        {
            ui.dirty = true;
            return Ok(InputOutcome::Continue);
        }
        self.dispatch_workbench(event, synchronized, session, ui)
    }

    fn resize(
        &mut self,
        width: u16,
        height: u16,
        session: &mut ClientSession<impl Clipboard>,
        connection: &mut ClientConnection,
    ) -> Result<()> {
        self.presented = None;
        self.workspace_frame = WorkspaceFrame::Hidden;
        self.size = (width, height);
        session.workbench.resize_pages(width, height);
        if let Some(active) = connection.attached_mut() {
            active.send(&ClientMessage::Resize { width, height })?;
        }
        Ok(())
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
        event: ReceivedInput,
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
        if event.is_key_or_paste() {
            ui.dismiss_notice(Some(remote));
        }
        let scroll_lines = remote.state.editor_options.scroll_lines;
        match menu.event(event, self.size, scroll_lines, &session.workbench.editor) {
            Ok(
                SessionMenuAction::Continue
                | SessionMenuAction::Prompt { .. }
                | SessionMenuAction::Confirm { .. },
            ) => {}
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
        &self,
        event: ReceivedInput,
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
        if session.workbench.confirmation_active(state) {
            if let ReceivedInput::Key(key) = event
                && let Some(key) = confirmation_key(key)
            {
                let result = session.workbench.key(&key, state, width);
                return session.accept_input(result, synchronized, ui);
            }
            return Ok(InputOutcome::Continue);
        }
        let result = match event {
            ReceivedInput::Key(key) => {
                if !session.workbench.editor.has_key_prefix()
                    && key.code == KeyCode::Char('z')
                    && key.modifiers.contains(KeyModifiers::CONTROL)
                {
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
            ReceivedInput::Paste(text) => session.workbench.paste(text, state),
            ReceivedInput::Mouse(mouse) => session.workbench.mouse(&mouse, state, width, height),
            ReceivedInput::Resize(..) => unreachable!("the screen consumes resize events"),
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
        ui: &ClientUiState,
        editor: &ClientEditor,
        presented: &mut Option<PresentedFrame>,
    ) -> Result<()> {
        let frame = self.layer.frame(
            width,
            height,
            state.styles.clone(),
            state.editor_options.mouse,
            self.layer.confirming().then(|| editor.confirmation_keys()),
        );
        terminal.set_mouse_capture(frame.mouse_enabled)?;
        if ui.dirty || self.presented.as_ref() != Some(&frame) {
            let notice = ui
                .notice(&state.status)
                .filter(|_| !self.layer.confirming());
            render(terminal.writer(), &frame, width, height, notice, presented)?;
            self.presented = Some(frame);
        }
        Ok(())
    }

    fn event(
        &mut self,
        event: ReceivedInput,
        (width, height): (u16, u16),
        scroll_lines: usize,
        editor: &ClientEditor,
    ) -> Result<SessionMenuAction> {
        let action = self.layer.event(
            event,
            width,
            height,
            scroll_lines,
            self.layer.confirming().then(|| editor.confirmation_keys()),
        );
        self.presented = None;
        action
    }
}
