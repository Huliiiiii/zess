use std::{
    borrow::Cow,
    io::{IsTerminal, stdin, stdout},
    path::{Path, PathBuf},
    sync::mpsc::{self, Receiver, TryRecvError},
    thread,
    time::Duration,
};

use anyhow::{Context, Result, ensure};
use crossterm::event::{Event, KeyCode, KeyEvent, KeyEventKind, KeyModifiers};
use zess_ipc::SocketPath;
use zess_protocol::SessionId;
use zess_terminal::{CrosstermTerminal, TerminalIo, TerminalRows};
use zess_ui::{FrameRow, Span, StyleAttribute, TextStyle, fit};

use crate::{
    LocalSessionTarget, SessionConnectionFactory,
    server::{SessionInfo, SessionManager, SessionTarget},
};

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
        target: SessionTarget,
    },
}

impl Operation {
    fn perform(self, manager: &SessionManager, config: Option<&Path>) -> Result<Option<SessionId>> {
        match self {
            Self::Refresh => Ok(None),
            Self::Create { workspace, name } => {
                let name = (!name.is_empty()).then_some(name.as_str());
                let session = manager.create(&workspace, config, &[], name)?;
                Ok(Some(session.session_id))
            }
            Self::Change {
                action: SessionChange::Stop,
                target,
            } => {
                manager.stop_target(&target, false)?;
                Ok(None)
            }
            Self::Change {
                action: SessionChange::Restart,
                target,
            } => {
                let session = manager.restart_target(&target, None, config, false, None)?;
                Ok(Some(session.session_id))
            }
        }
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
        result: Receiver<Completion>,
    },
    Workspace(String),
    Name {
        workspace: PathBuf,
        input: String,
    },
    Confirm(SessionChange),
}

enum Choice {
    Quit,
    Attach(LocalSessionTarget),
}

struct SessionList {
    manager: SessionManager,
    workspace: PathBuf,
    config: Option<PathBuf>,
    entries: Vec<SessionInfo>,
    selected: usize,
    status: String,
    state: State,
}

impl SessionList {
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
        let (sender, result) = mpsc::channel();
        let manager = self.manager.clone();
        let config = self.config.clone();
        thread::Builder::new()
            .name("zess-session-manager".into())
            .spawn(move || {
                let operation = operation.perform(&manager, config.as_deref());
                let sessions = manager.entries();
                let _ = sender.send(Completion {
                    operation,
                    sessions,
                });
            })
            .context("start session management operation")?;
        self.status.clear();
        self.state = State::Working { label, result };
        Ok(())
    }

    fn update(&mut self) -> bool {
        let State::Working { result, .. } = &self.state else {
            return false;
        };
        let completion = match result.try_recv() {
            Ok(completion) => completion,
            Err(TryRecvError::Empty) => return false,
            Err(TryRecvError::Disconnected) => {
                self.state = State::Browsing;
                self.status = "Session management operation ended unexpectedly".into();
                return true;
            }
        };
        self.state = State::Browsing;
        let selected_id = completion
            .operation
            .as_ref()
            .ok()
            .and_then(Option::as_ref)
            .or_else(|| {
                self.entries
                    .get(self.selected)
                    .map(|entry| &entry.session_id)
            });
        if let Ok(entries) = completion.sessions.as_ref() {
            self.selected = selected_id
                .and_then(|id| entries.iter().position(|entry| &entry.session_id == id))
                .unwrap_or_else(|| self.selected.min(entries.len().saturating_sub(1)));
        }
        if let Err(error) = completion.operation {
            self.status = format!("{error:#}");
        }
        match completion.sessions {
            Ok(entries) => self.entries = entries,
            Err(error) => {
                if !self.status.is_empty() {
                    self.status.push_str(" · ");
                }
                self.status
                    .push_str(&format!("Could not refresh sessions: {error:#}"));
            }
        }
        true
    }

    fn render(&self, terminal: &mut CrosstermTerminal, presenter: &mut TerminalRows) -> Result<()> {
        let (width, height) = terminal.size()?;
        let content_width = usize::from(width.saturating_sub(1));
        if height == 0 || content_width == 0 {
            return Ok(());
        }
        let row = |text: &str, style: &str| FrameRow {
            spans: vec![Span {
                text: fit(text, content_width),
                style: style.into(),
                base_style: None,
            }],
        };
        let styles = [
            ("title", StyleAttribute::Bold),
            ("selected", StyleAttribute::Reverse),
        ]
        .into_iter()
        .map(|(name, attribute)| {
            (
                name.into(),
                TextStyle {
                    attributes: vec![attribute],
                    ..TextStyle::default()
                },
            )
        })
        .collect();
        let mut rows = vec![row("Zess Session Manager", "title")];

        let visible = usize::from(height.saturating_sub(3));
        if visible > 0 {
            let start = self.selected.saturating_sub(visible - 1);
            for (index, entry) in self.entries.iter().skip(start).take(visible).enumerate() {
                let selected = start + index == self.selected;
                let pointer = if selected { "› " } else { "  " };
                let name = entry.name.as_deref().unwrap_or("unnamed");
                let attached = if entry.attached {
                    "attached"
                } else {
                    "detached"
                };
                let modified = if entry.modified { ", modified" } else { "" };
                let label = format!(
                    "{pointer}{name} [{attached}{modified}]  {}",
                    entry.workspace
                );
                rows.push(row(&label, if selected { "selected" } else { "" }));
            }
            if self.entries.is_empty()
                && matches!(self.state, State::Browsing)
                && self.status.is_empty()
            {
                rows.push(row("No sessions", ""));
            }
        }

        let (status, prompt) = match &self.state {
            State::Browsing => (
                if self.status.is_empty() {
                    Cow::Borrowed("s Stop  r Restart  f Refresh")
                } else {
                    Cow::Borrowed(self.status.as_str())
                },
                "↑/↓ Select  Enter Attach  n New  q Quit",
            ),
            State::Working { label, .. } => ("".into(), *label),
            State::Workspace(input) => {
                let workspace = if input.is_empty() {
                    self.workspace.to_string_lossy()
                } else {
                    input.as_str().into()
                };
                (
                    format!("Workspace › {workspace}").into(),
                    "Enter Continue  Esc Cancel",
                )
            }
            State::Name { input, .. } => (
                format!(
                    "Name › {}",
                    if input.is_empty() { "unnamed" } else { input }
                )
                .into(),
                "Enter Create  Esc Cancel",
            ),
            State::Confirm(SessionChange::Stop) => {
                ("Stop selected session?".into(), "y Stop  Esc Cancel")
            }
            State::Confirm(SessionChange::Restart) => (
                "Restart resets buffers, layout and undo history.".into(),
                "y Restart  Esc Cancel",
            ),
        };
        if height > 2 {
            rows.resize_with(usize::from(height - 2), FrameRow::default);
            rows.push(row(&status, ""));
        }
        if height > 1 {
            rows.push(row(prompt, ""));
        }
        presenter.present(terminal.writer(), &rows, &styles, (width, height))
    }

    fn handle_key(&mut self, key: KeyEvent) -> Result<Option<Choice>> {
        if matches!(self.state, State::Working { .. }) || key.kind == KeyEventKind::Release {
            return Ok(None);
        }
        if key.code == KeyCode::Char('c') && key.modifiers.contains(KeyModifiers::CONTROL) {
            return Ok(Some(Choice::Quit));
        }
        if key
            .modifiers
            .intersects(KeyModifiers::CONTROL | KeyModifiers::ALT)
        {
            return Ok(None);
        }
        match &mut self.state {
            State::Browsing => match key.code {
                KeyCode::Char('q') | KeyCode::Esc => return Ok(Some(Choice::Quit)),
                KeyCode::Up | KeyCode::Char('k') => self.selected = self.selected.saturating_sub(1),
                KeyCode::Down | KeyCode::Char('j') => {
                    self.selected = (self.selected + 1).min(self.entries.len().saturating_sub(1));
                }
                KeyCode::Home => self.selected = 0,
                KeyCode::End => self.selected = self.entries.len().saturating_sub(1),
                KeyCode::Char('n') => self.state = State::Workspace(String::new()),
                KeyCode::Char('f') => self.request(Operation::Refresh)?,
                code => {
                    if let Some(entry) = self.entries.get(self.selected) {
                        match code {
                            KeyCode::Char('s') => self.state = State::Confirm(SessionChange::Stop),
                            KeyCode::Char('r') => {
                                self.state = State::Confirm(SessionChange::Restart)
                            }
                            KeyCode::Enter => {
                                return Ok(Some(Choice::Attach(LocalSessionTarget::Session {
                                    endpoint: SocketPath::from(PathBuf::from(&entry.endpoint)),
                                    id: entry.session_id.clone(),
                                })));
                            }
                            _ => {}
                        }
                    }
                }
            },
            State::Workspace(input) if key.code == KeyCode::Enter => {
                let workspace = if input.is_empty() {
                    self.workspace.clone()
                } else {
                    PathBuf::from(std::mem::take(input))
                };
                self.state = State::Name {
                    workspace,
                    input: String::new(),
                };
            }
            State::Name { workspace, input } if key.code == KeyCode::Enter => {
                let operation = Operation::Create {
                    workspace: std::mem::take(workspace),
                    name: std::mem::take(input),
                };
                self.request(operation)?;
            }
            State::Confirm(action) if key.code == KeyCode::Char('y') => {
                let entry = &self.entries[self.selected];
                let operation = Operation::Change {
                    action: *action,
                    target: SessionTarget::Instance {
                        endpoint: SocketPath::from(PathBuf::from(&entry.endpoint)),
                        id: entry.session_id.clone(),
                    },
                };
                self.request(operation)?;
            }
            State::Workspace(_) | State::Name { .. } | State::Confirm(_)
                if key.code == KeyCode::Esc =>
            {
                self.state = State::Browsing;
            }
            State::Confirm(_) if key.code == KeyCode::Char('n') => {
                self.state = State::Browsing;
            }
            State::Workspace(input) | State::Name { input, .. } => match key.code {
                KeyCode::Backspace => {
                    input.pop();
                }
                KeyCode::Char(ch) if !ch.is_control() => {
                    input.push(ch);
                }
                _ => {}
            },
            State::Confirm(_) | State::Working { .. } => {}
        }
        Ok(None)
    }

    fn choose(&mut self) -> Result<Choice> {
        let mut terminal = CrosstermTerminal::enter()?;
        let mut presenter = TerminalRows::default();
        self.render(&mut terminal, &mut presenter)?;
        loop {
            if self.update() {
                self.render(&mut terminal, &mut presenter)?;
            }
            let changed = match terminal.poll_event(Duration::from_millis(100))? {
                Some(Event::Key(key)) => {
                    if let Some(choice) = self.handle_key(key)? {
                        return Ok(choice);
                    }
                    true
                }
                Some(Event::Paste(paste)) => match &mut self.state {
                    State::Workspace(input) | State::Name { input, .. } => {
                        input.extend(paste.chars().filter(|ch| !ch.is_control()));
                        true
                    }
                    _ => false,
                },
                Some(Event::Resize(..)) => {
                    presenter = TerminalRows::default();
                    true
                }
                _ => false,
            };
            if changed {
                self.render(&mut terminal, &mut presenter)?;
            }
        }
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
    let mut list = SessionList {
        manager,
        workspace,
        config,
        entries: Vec::new(),
        selected: 0,
        status: String::new(),
        state: State::Browsing,
    };
    list.request(Operation::Refresh)?;
    while let Choice::Attach(target) = list.choose()? {
        let factory = SessionConnectionFactory {
            manager: list.manager.clone(),
            target,
        };
        let attach = zess_terminal::run_connection(factory, &[]);
        list.request(Operation::Refresh)?;
        if let Err(error) = attach {
            list.status = format!("Could not attach: {error:#}");
        }
    }
    Ok(())
}
