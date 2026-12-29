use std::{
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
        mpsc::{self, Receiver, RecvTimeoutError, Sender, TryRecvError},
    },
    thread::{self, JoinHandle},
    time::Duration,
};

use anyhow::{Context, Result};
use crossterm::event::{Event, KeyCode, KeyEventKind, KeyModifiers};
use unicode_segmentation::UnicodeSegmentation;
use unicode_width::UnicodeWidthStr;
use zess_ipc::WakeSignal;
use zess_platform::{Cancellation, CancellationToken};
use zess_protocol::{SessionId, SessionStatus};
use zess_ui::{Frame, FrameRow, KeyLabel, Span};

use crate::terminal_frame::wrapped_error_rows;
use crate::{clip_to_width, sanitize};

#[cfg(test)]
mod tests;

const CANCELLATION_POLL_INTERVAL: Duration = Duration::from_millis(20);

pub struct ByteProgress {
    pub completed: u64,
    pub total: Option<u64>,
}

pub struct ConnectionProgress {
    pub message: String,
    pub bytes: Option<ByteProgress>,
}

pub struct SessionCandidate {
    pub id: SessionId,
    pub display: String,
    pub workspace: String,
}

pub enum AuthenticationKind {
    Secret,
    Visible,
    Confirmation,
    Information,
}

pub struct AuthenticationPrompt {
    pub message: String,
    pub kind: AuthenticationKind,
}

struct ActiveRequest<'a> {
    active: Arc<AtomicBool>,
    wake: &'a WakeSignal,
}

impl Drop for ActiveRequest<'_> {
    fn drop(&mut self) {
        self.active.store(false, Ordering::Release);
        self.wake.signal();
    }
}

struct ConnectionNotification {
    message: String,
    active: Arc<AtomicBool>,
}

enum AuthenticationInputKind {
    Secret,
    Visible,
    Confirmation,
}

enum Interaction {
    Sessions {
        sessions: Vec<SessionCandidate>,
        selected: usize,
        reply: Sender<Option<SessionId>>,
        active: Arc<AtomicBool>,
    },
    Confirmation {
        message: String,
        reply: Sender<bool>,
        active: Arc<AtomicBool>,
    },
    Authentication {
        message: String,
        kind: AuthenticationInputKind,
        input: String,
        reply: Sender<Option<String>>,
        active: Arc<AtomicBool>,
    },
}

impl Interaction {
    fn active(&self) -> bool {
        let active = match self {
            Self::Sessions { active, .. }
            | Self::Confirmation { active, .. }
            | Self::Authentication { active, .. } => active,
        };
        active.load(Ordering::Acquire)
    }

    fn append_panel(&self, lines: &mut Vec<String>, height: u16) -> String {
        let cancel = format!("{}/{} cancel", KeyLabel("Esc"), KeyLabel("Ctrl-c"));
        match self {
            Self::Sessions {
                sessions, selected, ..
            } => {
                lines.push("Choose a session".into());
                let visible = usize::from(height.saturating_sub(9)).max(1);
                let start = selected.saturating_sub(visible.saturating_sub(1));
                for (index, session) in sessions.iter().enumerate().skip(start).take(visible) {
                    lines.push(format!(
                        "{} {}  {}",
                        if index == *selected { ">" } else { " " },
                        session.display,
                        session.workspace
                    ));
                }
                format!(
                    "{}/{} select · {} connect · {cancel}",
                    KeyLabel("Up"),
                    KeyLabel("Down"),
                    KeyLabel("Enter")
                )
            }
            Self::Confirmation { message, .. } => {
                lines.push(message.clone());
                format!("{}/{} · {cancel}", KeyLabel("Y"), KeyLabel("N"))
            }
            Self::Authentication {
                message,
                kind,
                input,
                ..
            } => {
                lines.push(message.clone());
                lines.push(match kind {
                    AuthenticationInputKind::Secret => "*".repeat(input.graphemes(true).count()),
                    _ => input.clone(),
                });
                if matches!(kind, AuthenticationInputKind::Confirmation) {
                    format!("Type yes or no · {} submit · {cancel}", KeyLabel("Enter"))
                } else {
                    format!("{} submit · {cancel}", KeyLabel("Enter"))
                }
            }
        }
    }
}

/// Reports connection work and requests input without taking ownership of the terminal.
#[derive(Clone)]
pub struct ConnectionContext {
    session_id: Option<SessionId>,
    cancellation: CancellationToken,
    progress: Arc<Mutex<Option<ConnectionProgress>>>,
    requests: Sender<Interaction>,
    notifications: Sender<ConnectionNotification>,
    wake: Arc<WakeSignal>,
}

impl ConnectionContext {
    /// Identifies the session after the terminal has completed its first attachment.
    pub const fn session_id(&self) -> Option<&SessionId> {
        self.session_id.as_ref()
    }

    pub const fn cancellation(&self) -> &CancellationToken {
        &self.cancellation
    }

    pub fn progress(&self, progress: ConnectionProgress) {
        *self.progress.lock().unwrap() = Some(progress);
        self.wake.signal();
    }

    pub fn choose_session(&self, sessions: Vec<SessionCandidate>) -> Result<Option<SessionId>> {
        let (reply, receive) = mpsc::channel();
        let active = Arc::new(AtomicBool::new(true));
        let _request = ActiveRequest {
            active: active.clone(),
            wake: &self.wake,
        };
        self.requests.send(Interaction::Sessions {
            sessions,
            selected: 0,
            reply,
            active,
        })?;
        self.wake.signal();
        self.receive_reply(&receive, &self.cancellation)
    }

    /// Asks the user to confirm with Y or decline with N.
    pub fn confirm(&self, message: String) -> Result<bool> {
        let (reply, receive) = mpsc::channel();
        let active = Arc::new(AtomicBool::new(true));
        let _request = ActiveRequest {
            active: active.clone(),
            wake: &self.wake,
        };
        self.requests.send(Interaction::Confirmation {
            message,
            reply,
            active,
        })?;
        self.wake.signal();
        self.receive_reply(&receive, &self.cancellation)
    }

    pub fn authenticate(&self, prompt: AuthenticationPrompt) -> Result<Option<String>> {
        self.authenticate_with_cancellation(prompt, &self.cancellation)
    }

    /// An authentication broker can also cancel its own outstanding prompt on shutdown.
    pub fn authenticate_with_cancellation(
        &self,
        AuthenticationPrompt { message, kind }: AuthenticationPrompt,
        cancellation: &dyn Cancellation,
    ) -> Result<Option<String>> {
        let active = Arc::new(AtomicBool::new(true));
        let _request = ActiveRequest {
            active: active.clone(),
            wake: &self.wake,
        };
        let kind = match kind {
            AuthenticationKind::Information => {
                self.notifications
                    .send(ConnectionNotification { message, active })?;
                self.wake.signal();
                loop {
                    self.cancellation.check()?;
                    cancellation.check()?;
                    thread::sleep(CANCELLATION_POLL_INTERVAL);
                }
            }
            AuthenticationKind::Secret => AuthenticationInputKind::Secret,
            AuthenticationKind::Visible => AuthenticationInputKind::Visible,
            AuthenticationKind::Confirmation => AuthenticationInputKind::Confirmation,
        };
        let (reply, receive) = mpsc::channel();
        self.requests.send(Interaction::Authentication {
            message,
            kind,
            input: String::new(),
            reply,
            active,
        })?;
        self.wake.signal();
        self.receive_reply(&receive, cancellation)
    }

    fn receive_reply<T>(&self, reply: &Receiver<T>, cancellation: &dyn Cancellation) -> Result<T> {
        loop {
            self.cancellation.check()?;
            cancellation.check()?;
            match reply.recv_timeout(CANCELLATION_POLL_INTERVAL) {
                Ok(value) => return Ok(value),
                Err(RecvTimeoutError::Timeout) => {}
                Err(RecvTimeoutError::Disconnected) => anyhow::bail!("connection input was closed"),
            }
        }
    }
}

/// Runs work that can request input without owning the terminal.
pub struct ConnectionTask<T> {
    worker: Option<JoinHandle<()>>,
    result: Receiver<T>,
    context: ConnectionContext,
    requests: Receiver<Interaction>,
    notifications: Receiver<ConnectionNotification>,
}

impl<T: Send + 'static> ConnectionTask<T> {
    pub fn start(
        session_id: Option<SessionId>,
        wake: Arc<WakeSignal>,
        work: impl FnOnce(&ConnectionContext) -> T + Send + 'static,
    ) -> Result<Self> {
        let (send, requests) = mpsc::channel();
        let (notify, notifications) = mpsc::channel();
        let (send_result, result) = mpsc::channel();
        let context = ConnectionContext {
            session_id,
            cancellation: CancellationToken::new(),
            progress: Arc::new(Mutex::new(None)),
            requests: send,
            notifications: notify,
            wake,
        };
        let worker_context = context.clone();
        let worker = thread::Builder::new()
            .name("zess-connect".into())
            .spawn(move || {
                let _ = send_result.send(work(&worker_context));
                worker_context.wake.signal();
            })
            .context("start connection worker")?;
        Ok(Self {
            worker: Some(worker),
            result,
            context,
            requests,
            notifications,
        })
    }

    pub fn update(&self, page: &mut ConnectionPage) {
        let progress = self.context.progress.lock().unwrap().take();
        if let Some(progress) = progress {
            page.progress = progress;
        }
        page.notifications.extend(self.notifications.try_iter());
        page.notifications
            .retain(|notification| !page.cancelling && notification.active.load(Ordering::Acquire));
        if page
            .interaction
            .as_ref()
            .is_some_and(|input| !input.active())
        {
            page.interaction = None;
        }
        while page.interaction.is_none() {
            let Ok(request) = self.requests.try_recv() else {
                break;
            };
            if request.active() && !page.cancelling {
                page.interaction = Some(request);
                page.scroll = 0;
            }
        }
    }

    pub fn cancel(&self) {
        self.context.cancellation.cancel();
    }

    pub fn finish(&mut self) -> Option<Result<T>> {
        let result = match self.result.try_recv() {
            Ok(result) => Ok(result),
            Err(TryRecvError::Empty) => return None,
            Err(TryRecvError::Disconnected) => Err(anyhow::anyhow!("connection worker panicked")),
        };
        let worker = self.worker.take()?;
        let _ = worker.join();
        Some(result)
    }
}

impl<T> Drop for ConnectionTask<T> {
    fn drop(&mut self) {
        if let Some(worker) = self.worker.take() {
            self.context.cancellation.cancel();
            let _ = worker.join();
        }
    }
}

pub struct ConnectionPage {
    pub(crate) target: String,
    pub(crate) progress: ConnectionProgress,
    pub(crate) failed: bool,
    pub(crate) cancelling: bool,
    interaction: Option<Interaction>,
    notifications: Vec<ConnectionNotification>,
    animation: usize,
    scroll: usize,
}

impl ConnectionPage {
    pub const fn new(target: String) -> Self {
        Self {
            target,
            progress: ConnectionProgress {
                message: String::new(),
                bytes: None,
            },
            failed: false,
            cancelling: false,
            interaction: None,
            notifications: Vec::new(),
            animation: 0,
            scroll: 0,
        }
    }

    pub const fn awaiting_input(&self) -> bool {
        self.interaction.is_some()
    }

    pub(crate) const fn needs_attention(&self) -> bool {
        self.awaiting_input() || !self.notifications.is_empty()
    }

    pub(crate) fn reset(&mut self) {
        self.progress = ConnectionProgress {
            message: String::new(),
            bytes: None,
        };
        self.failed = false;
        self.cancelling = false;
        self.interaction = None;
        self.notifications.clear();
        self.scroll = 0;
    }

    pub fn cancel(&mut self) {
        self.cancelling = true;
        self.interaction = None;
        self.notifications.clear();
    }

    pub fn event(&mut self, event: &Event) -> bool {
        if let Event::Key(key) = event
            && key.kind != KeyEventKind::Release
        {
            match key.code {
                KeyCode::PageUp => {
                    self.scroll = self.scroll.saturating_sub(5);
                    return true;
                }
                KeyCode::PageDown => {
                    self.scroll = self.scroll.saturating_add(5);
                    return true;
                }
                _ => {}
            }
        }
        let Some(interaction) = &mut self.interaction else {
            return false;
        };
        if let Event::Paste(text) = event {
            if let Interaction::Authentication { input, .. } = interaction {
                input.extend(text.chars().filter(|c| !c.is_control()));
            }
            return true;
        }
        let Event::Key(key) = event else { return false };
        if key.kind == KeyEventKind::Release {
            return true;
        }
        let finished = match interaction {
            Interaction::Sessions {
                sessions,
                selected,
                reply,
                ..
            } => {
                match key.code {
                    KeyCode::Up | KeyCode::Char('k') => *selected = selected.saturating_sub(1),
                    KeyCode::Down | KeyCode::Char('j') => {
                        *selected = (*selected + 1).min(sessions.len().saturating_sub(1));
                    }
                    KeyCode::Enter => {
                        let _ =
                            reply.send(sessions.get(*selected).map(|session| session.id.clone()));
                        self.interaction = None;
                        return true;
                    }
                    _ => {}
                }
                false
            }
            Interaction::Confirmation { reply, .. } => {
                if key.kind != KeyEventKind::Press
                    || !(key.modifiers - KeyModifiers::SHIFT).is_empty()
                {
                    return true;
                }
                let confirmed = match key.code {
                    KeyCode::Char('y' | 'Y') => true,
                    KeyCode::Char('n' | 'N') => false,
                    _ => return true,
                };
                let _ = reply.send(confirmed);
                true
            }
            Interaction::Authentication {
                kind, input, reply, ..
            } => match key.code {
                KeyCode::Enter => {
                    if matches!(kind, AuthenticationInputKind::Confirmation)
                        && input != "yes"
                        && input != "no"
                    {
                        return true;
                    }
                    let _ = reply.send(Some(std::mem::take(input)));
                    true
                }
                KeyCode::Backspace => {
                    if let Some((at, _)) = input.grapheme_indices(true).next_back() {
                        input.truncate(at);
                    }
                    false
                }
                KeyCode::Char(character)
                    if !key
                        .modifiers
                        .intersects(KeyModifiers::CONTROL | KeyModifiers::ALT) =>
                {
                    input.push(character);
                    false
                }
                _ => false,
            },
        };
        if finished {
            self.interaction = None;
        }
        true
    }

    fn append_progress(&self, lines: &mut Vec<String>, width: u16, notice: Option<&SessionStatus>) {
        if self.cancelling {
            lines.push("Cancelling; cleaning up connection…".into());
            return;
        }

        let bytes = if let Some(status) = notice {
            if !status.message.is_empty() {
                lines.push(status.message.clone());
            }
            lines.extend(wrapped_error_rows(&status.errors, usize::from(width), None));
            None
        } else {
            if !self.progress.message.is_empty() {
                lines.push(self.progress.message.clone());
            }
            self.progress.bytes.as_ref()
        };
        if let Some(bytes) = bytes {
            if let Some(total) = bytes.total.filter(|total| *total > 0) {
                let cells = usize::from(width.saturating_sub(2)).min(40);
                let filled = ((u128::from(bytes.completed.min(total)) * cells as u128)
                    / u128::from(total)) as usize;
                lines.push(format!(
                    "[{}{}]",
                    "=".repeat(filled),
                    " ".repeat(cells - filled)
                ));
                lines.push(format!("{} / {} bytes", bytes.completed, total));
            } else {
                lines.push(format!(
                    "{} {} bytes",
                    ["|", "/", "-", "\\"][self.animation / 8 % 4],
                    bytes.completed
                ));
            }
        } else if !self.failed {
            lines.push(format!(
                "[{}]",
                ["   =", "  = ", " =  ", "=   "][self.animation / 8 % 4]
            ));
        }
    }

    fn failure_hints(width: usize) -> String {
        let retry = format!("{} retry", KeyLabel("r"));
        let full = format!("{retry} · {}/{} exit", KeyLabel("Esc"), KeyLabel("Ctrl-c"));
        if full.width() <= width {
            return full;
        }
        let compact = format!("{retry} · {} exit", KeyLabel("Esc"));
        if compact.width() <= width {
            compact
        } else {
            retry
        }
    }

    pub fn frame(&mut self, width: u16, height: u16, previous: Option<&Frame>) -> Frame {
        self.frame_with_notice(width, height, previous, None)
    }

    pub(super) fn frame_with_notice(
        &mut self,
        width: u16,
        height: u16,
        previous: Option<&Frame>,
        notice: Option<&SessionStatus>,
    ) -> Frame {
        self.animation = self.animation.wrapping_add(1);
        let mut lines = vec![format!("Connecting to {}", self.target), String::new()];
        self.append_progress(&mut lines, width, notice);
        let status = if self.cancelling {
            String::new()
        } else if let Some(interaction) = &self.interaction {
            lines.push(String::new());
            interaction.append_panel(&mut lines, height)
        } else if self.failed {
            Self::failure_hints(usize::from(width))
        } else {
            format!("{}/{} cancel", KeyLabel("Esc"), KeyLabel("Ctrl-c"))
        };
        if !self.notifications.is_empty() {
            lines.push(String::new());
            lines.extend(
                self.notifications
                    .iter()
                    .map(|notice| notice.message.clone()),
            );
        }
        let mut frame = previous.cloned().unwrap_or_default();
        frame.width = width;
        frame.height = height;
        frame.cursor = None;
        frame.prompt.clear();
        frame.status = status;
        let mut rows = Vec::new();
        for line in lines {
            for line in line.split('\n') {
                let text = sanitize(line);
                let mut remaining = text.as_ref();
                loop {
                    let (visible, _) = clip_to_width(remaining, usize::from(width));
                    rows.push(FrameRow {
                        spans: vec![Span {
                            base_style: None,
                            text: visible.into(),
                            style: String::new(),
                        }],
                    });
                    if width == 0 || visible.len() == remaining.len() {
                        break;
                    }
                    let consumed = if visible.is_empty() {
                        remaining.graphemes(true).next().unwrap().len()
                    } else {
                        visible.len()
                    };
                    remaining = &remaining[consumed..];
                }
            }
        }
        let body_height = usize::from(height.saturating_sub(1));
        let scroll_limit = rows.len().saturating_sub(body_height);
        self.scroll = self.scroll.min(scroll_limit);
        if scroll_limit > 0 {
            let scroll = format!("{}/{} scroll", KeyLabel("PgUp"), KeyLabel("PgDn"));
            if frame.status.is_empty() {
                frame.status = scroll;
            } else if scroll.width() + " · ".width() + frame.status.width() <= usize::from(width) {
                frame.status = format!("{scroll} · {}", frame.status);
            }
        }
        let rows = rows
            .into_iter()
            .skip(self.scroll)
            .take(body_height)
            .collect::<Vec<_>>();
        // During reconnect keep the previous editor frame below the connection panel.
        if previous.is_some() {
            let replace = rows.len().min(frame.rows.len());
            frame.rows.splice(..replace, rows);
        } else {
            frame.rows = rows;
        }
        frame
    }
}
