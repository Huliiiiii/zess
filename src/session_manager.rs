use std::{
    io::{IsTerminal, stdin, stdout},
    path::{Path, PathBuf},
    sync::Arc,
};

use anyhow::{Context, Result, ensure};
use zess_ipc::{LocalIpc, SocketPath, WakeSignal};
use zess_protocol::SessionId;
use zess_terminal::{
    ConnectionContext, ConnectionFactory, ConnectionPage, ConnectionTask, CrosstermTerminal,
    SessionMenu, SessionMenuAction, SessionMenuCommand, SessionMenuEntries, SessionMenuEntry,
    SessionMenuLauncher, TerminalIo, run_session_manager,
};

use crate::{
    LocalSessionTarget, SessionConnectionFactory,
    remote::RemoteOptions,
    server::{SessionInfo, SessionManager, SessionTarget},
};

#[derive(Clone)]
pub(crate) enum Target {
    Local {
        manager: SessionManager,
        config: Option<PathBuf>,
    },
    Remote {
        options: RemoteOptions,
        config: Option<String>,
        ipc: Arc<dyn LocalIpc>,
        program: PathBuf,
    },
}

impl Target {
    fn supports_session_change(&self) -> bool {
        matches!(self, Self::Local { .. })
    }

    fn attach(&self, session: &SessionInfo) -> Box<dyn ConnectionFactory> {
        match self {
            Self::Local { manager, .. } => Box::new(SessionConnectionFactory {
                manager: manager.clone(),
                target: LocalSessionTarget::Session {
                    endpoint: SocketPath::from(PathBuf::from(&session.endpoint)),
                    id: session.session_id.clone(),
                },
            }),
            Self::Remote {
                options,
                config,
                ipc,
                program,
            } => Box::new(options.clone().selected_connection_factory(
                session,
                config.clone(),
                ipc.clone(),
                program.clone(),
            )),
        }
    }
}

#[derive(Clone, Copy)]
enum SessionChange {
    Stop,
    Restart,
}

enum Operation {
    Refresh,
    Create {
        workspace: PathBuf,
        name: String,
    },
    Change {
        action: SessionChange,
        endpoint: String,
        id: SessionId,
    },
}

impl Operation {
    fn perform_local(
        self,
        manager: &SessionManager,
        config: Option<&Path>,
    ) -> Result<Option<SessionId>> {
        match self {
            Self::Refresh => Ok(None),
            Self::Create { workspace, name } => {
                let name = (!name.is_empty()).then_some(name.as_str());
                let session = manager.create(&workspace, config, &[], name)?;
                Ok(Some(session.session_id))
            }
            Self::Change {
                action,
                endpoint,
                id,
            } => {
                let target = SessionTarget::Instance {
                    endpoint: SocketPath::from(PathBuf::from(endpoint)),
                    id,
                };
                match action {
                    SessionChange::Stop => {
                        manager.stop_target(&target, false)?;
                        Ok(None)
                    }
                    SessionChange::Restart => {
                        let session = manager.restart_target(&target, None, config, false, None)?;
                        Ok(Some(session.session_id))
                    }
                }
            }
        }
    }

    fn perform_remote(
        self,
        options: &RemoteOptions,
        config: Option<String>,
    ) -> Result<Option<SessionId>> {
        match self {
            Self::Refresh => Ok(None),
            Self::Create { workspace, name } => {
                let session = options.create(
                    crate::remote::path_string(&workspace)?,
                    config,
                    Vec::new(),
                    (!name.is_empty()).then_some(name),
                )?;
                Ok(Some(session.session_id))
            }
            Self::Change { .. } => {
                anyhow::bail!("Stopping or restarting a session requires a local manager")
            }
        }
    }

    fn perform(self, target: Target, context: &ConnectionContext) -> Result<Completion> {
        Ok(match target {
            Target::Local { manager, config } => {
                let manager = manager.with_cancellation(context.cancellation().clone());
                let operation = self.perform_local(&manager, config.as_deref());
                let sessions = manager.entries();
                Completion {
                    operation,
                    sessions,
                }
            }
            Target::Remote {
                options,
                config,
                ipc,
                program,
            } => {
                let (options, _broker) = options.with_connection_context(ipc, program, context)?;
                let operation = self.perform_remote(&options, config);
                let sessions = options.sessions();
                Completion {
                    operation,
                    sessions,
                }
            }
        })
    }
}

struct Completion {
    operation: Result<Option<SessionId>>,
    sessions: Result<Vec<SessionInfo>>,
}

enum State {
    Browsing,
    Working {
        label: &'static str,
        task: ConnectionTask<Result<Completion>>,
        page: Box<ConnectionPage>,
    },
    Workspace,
    Name(PathBuf),
    Confirm(Operation),
}

struct SessionList {
    target: Target,
    workspace: PathBuf,
    current: Option<SessionId>,
    wake: Arc<WakeSignal>,
    entries: Vec<SessionInfo>,
    status: String,
    state: State,
}

impl SessionList {
    fn new(
        target: Target,
        workspace: PathBuf,
        current: Option<SessionId>,
        wake: Arc<WakeSignal>,
    ) -> Result<Self> {
        let mut list = Self {
            target,
            workspace,
            current,
            wake,
            entries: Vec::new(),
            status: String::new(),
            state: State::Browsing,
        };
        list.request(Operation::Refresh)?;
        Ok(list)
    }

    fn request(&mut self, operation: Operation) -> Result<()> {
        let label = match &operation {
            Operation::Refresh => "Reading sessions…",
            Operation::Create { .. } => "Creating session…",
            Operation::Change {
                action: SessionChange::Stop,
                ..
            } => "Stopping session…",
            Operation::Change {
                action: SessionChange::Restart,
                ..
            } => "Restarting session…",
        };
        let target_name = match &self.target {
            Target::Local { .. } => "zess".to_owned(),
            Target::Remote { options, .. } => options.target.host.clone(),
        };
        let target = self.target.clone();
        let task = ConnectionTask::start(None, self.wake.clone(), move |context| {
            operation.perform(target, context)
        })
        .context("start session management operation")?;
        self.status.clear();
        self.state = State::Working {
            label,
            task,
            page: Box::new(ConnectionPage::new(target_name)),
        };
        Ok(())
    }
}

impl SessionMenu for SessionList {
    fn update(&mut self) -> Option<SessionMenuEntries> {
        let State::Working { task, page, .. } = &mut self.state else {
            return None;
        };
        task.update(page);
        let completion = task.finish()?;
        self.state = State::Browsing;
        let Completion {
            operation,
            sessions,
        } = match completion.and_then(|result| result) {
            Ok(completion) => completion,
            Err(error) => {
                self.status = format!("{error:#}");
                return None;
            }
        };
        let preferred = match operation {
            Ok(preferred) => preferred,
            Err(error) => {
                self.status = format!("{error:#}");
                None
            }
        };
        let entries = match sessions {
            Ok(entries) => entries,
            Err(error) => {
                if !self.status.is_empty() {
                    self.status.push_str(" · ");
                }
                self.status
                    .push_str(&format!("Could not refresh sessions: {error:#}"));
                return None;
            }
        };
        let preferred =
            preferred.or_else(|| self.current.clone().filter(|_| self.entries.is_empty()));
        self.entries = entries;
        let rows = self
            .entries
            .iter()
            .map(|entry| {
                let name = entry.name.as_deref().unwrap_or("unnamed");
                let attached = if self.current.as_ref() == Some(&entry.session_id) {
                    "current"
                } else if entry.attached {
                    "attached"
                } else {
                    "detached"
                };
                let modified = if entry.modified { ", modified" } else { "" };
                SessionMenuEntry {
                    id: entry.session_id.clone(),
                    label: format!("{name} [{attached}{modified}]  {}", entry.workspace),
                }
            })
            .collect();
        Some(SessionMenuEntries { rows, preferred })
    }

    fn status(&self) -> &str {
        match &self.state {
            State::Working { label, .. } if self.status.is_empty() => label,
            _ => &self.status,
        }
    }

    fn command(
        &mut self,
        command: SessionMenuCommand<'_>,
        selected: Option<&SessionId>,
    ) -> Result<SessionMenuAction> {
        if matches!(self.state, State::Working { .. }) {
            return Ok(SessionMenuAction::Continue);
        }
        match command {
            SessionMenuCommand::Submit(input) => {
                match std::mem::replace(&mut self.state, State::Browsing) {
                    State::Workspace => {
                        let workspace = if input.is_empty() {
                            self.workspace.clone()
                        } else {
                            PathBuf::from(input)
                        };
                        self.state = State::Name(workspace);
                        return Ok(SessionMenuAction::Prompt {
                            label: "Name".into(),
                            text: String::new(),
                            confirm: false,
                        });
                    }
                    State::Name(workspace) => self.request(Operation::Create {
                        workspace,
                        name: input.to_owned(),
                    })?,
                    State::Confirm(operation) if input == "y" => self.request(operation)?,
                    _ => {}
                }
            }
            SessionMenuCommand::Cancel => self.state = State::Browsing,
            SessionMenuCommand::Create => {
                self.state = State::Workspace;
                return Ok(SessionMenuAction::Prompt {
                    label: format!("Workspace [{}]", self.workspace.display()),
                    text: String::new(),
                    confirm: false,
                });
            }
            SessionMenuCommand::Refresh => self.request(Operation::Refresh)?,
            command @ (SessionMenuCommand::Attach
            | SessionMenuCommand::Stop
            | SessionMenuCommand::Restart) => {
                let Some(entry) = self
                    .entries
                    .iter()
                    .find(|entry| Some(&entry.session_id) == selected)
                else {
                    return Ok(SessionMenuAction::Continue);
                };
                if matches!(command, SessionMenuCommand::Attach) {
                    if self.current.as_ref() != Some(&entry.session_id) {
                        return Ok(SessionMenuAction::Switch(self.target.attach(entry)));
                    }
                    return Ok(SessionMenuAction::Continue);
                }
                if !self.target.supports_session_change() {
                    return Ok(SessionMenuAction::Continue);
                }
                if self.current.as_ref() == Some(&entry.session_id) {
                    self.status =
                        "Switch sessions before stopping or restarting the current session".into();
                    return Ok(SessionMenuAction::Continue);
                }
                let (action, label) = if matches!(command, SessionMenuCommand::Stop) {
                    (SessionChange::Stop, "Stop selected session? (y/n)")
                } else {
                    (
                        SessionChange::Restart,
                        "Restart resets buffers, layout and undo history. Continue? (y/n)",
                    )
                };
                self.state = State::Confirm(Operation::Change {
                    action,
                    endpoint: entry.endpoint.clone(),
                    id: entry.session_id.clone(),
                });
                return Ok(SessionMenuAction::Prompt {
                    label: label.into(),
                    text: String::new(),
                    confirm: true,
                });
            }
        }
        Ok(SessionMenuAction::Continue)
    }

    fn connection_prompt(&mut self) -> Option<&mut ConnectionPage> {
        let State::Working { page, .. } = &mut self.state else {
            return None;
        };
        page.awaiting_input().then_some(page.as_mut())
    }

    fn cancel_operation(&mut self) {
        if let State::Working { task, page, .. } = &mut self.state {
            task.cancel();
            page.cancel();
        }
    }
}

impl SessionMenuLauncher for Target {
    fn open(
        &self,
        session: &SessionId,
        workspace: &str,
        wake: Arc<WakeSignal>,
    ) -> Result<Box<dyn SessionMenu>> {
        Ok(Box::new(SessionList::new(
            self.clone(),
            PathBuf::from(workspace),
            Some(session.clone()),
            wake,
        )?))
    }
}

pub(crate) fn run(
    manager: SessionManager,
    workspace: PathBuf,
    config: Option<PathBuf>,
) -> Result<()> {
    ensure!(
        stdin().is_terminal() && stdout().is_terminal(),
        "session manager requires an interactive terminal"
    );
    let (catalog, styles, editor_options) = {
        let mut session = zess_session::Session::new(workspace.clone(), &[], None)?;
        let state = session.snapshot();
        (
            session.binding_catalog(),
            state.styles,
            state.editor_options,
        )
    };
    let target = Target::Local { manager, config };
    let mut attach_error: Option<anyhow::Error> = None;
    loop {
        let mut terminal = CrosstermTerminal::enter()?;
        let mut list = SessionList::new(
            target.clone(),
            workspace.clone(),
            None,
            terminal.wake_signal(),
        )?;
        if let Some(error) = attach_error.take() {
            list.status = format!("Could not attach: {error:#}");
        }
        let SessionMenuAction::Switch(factory) = run_session_manager(
            Box::new(list),
            &mut terminal,
            catalog.clone(),
            styles.clone(),
            editor_options.mouse,
            editor_options.scroll_lines,
        )?
        else {
            return Ok(());
        };
        drop(terminal);
        attach_error = zess_terminal::run_with_session_menu(factory, &[], &target).err();
    }
}
