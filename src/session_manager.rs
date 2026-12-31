use std::{
    collections::BTreeMap,
    fs::{self, File},
    hash::{DefaultHasher, Hash, Hasher},
    io::{BufReader, IsTerminal, stdin, stdout},
    path::{Path, PathBuf},
    sync::{Arc, Mutex},
};

use anyhow::{Context, Result, ensure};
use serde::{Deserialize, Serialize};
use zess_ipc::{LocalIpc, NativeLocalIpc, SocketPath, WakeSignal};
use zess_platform::{NativePlatform, Platform};
use zess_protocol::SessionId;
use zess_remote::SshTarget;
use zess_terminal::{
    ConnectionContext, ConnectionFactory, ConnectionPage, ConnectionTask, CrosstermTerminal,
    SessionMenu, SessionMenuAction, SessionMenuCommand, SessionMenuEntries, SessionMenuEntry,
    SessionMenuEntryState, SessionMenuLauncher, TerminalIo, run_session_manager,
};

use crate::{
    LocalSessionTarget, SessionConnectionFactory,
    remote::RemoteOptions,
    restart::Entry,
    server::{SessionInfo, SessionManager, SessionTarget},
};

const LOCAL: &str = "local";

#[derive(Hash, Serialize, Deserialize)]
pub(crate) struct RemoteRoute {
    pub(crate) host: String,
    user: Option<String>,
    port: Option<u16>,
    identity_file: Option<PathBuf>,
    config_file: Option<PathBuf>,
    jump_host: Option<String>,
}

impl From<&SshTarget> for RemoteRoute {
    fn from(target: &SshTarget) -> Self {
        Self {
            host: target.host.clone(),
            user: target.user.clone(),
            port: target.port,
            identity_file: target.identity_file.clone(),
            config_file: target.config_file.clone(),
            jump_host: target.jump_host.clone(),
        }
    }
}

impl RemoteRoute {
    fn source(&self) -> String {
        let mut hash = DefaultHasher::new();
        self.hash(&mut hash);
        format!("ssh-{:016x}", hash.finish())
    }

    pub(crate) fn into_target(self) -> SshTarget {
        let mut target = SshTarget::new(self.host);
        target.user = self.user;
        target.port = self.port;
        target.identity_file = self.identity_file;
        target.config_file = self.config_file;
        target.jump_host = self.jump_host;
        target
    }
}

#[derive(Serialize, Deserialize)]
struct RemoteHistory {
    route: RemoteRoute,
    sessions: Vec<SessionInfo>,
}

fn history_directory() -> Option<PathBuf> {
    Some(
        NativePlatform
            .user_dirs()
            .ok()?
            .cache
            .join("zess/session-manager"),
    )
}

pub(crate) fn remote_source(target: &SshTarget) -> String {
    RemoteRoute::from(target).source()
}

pub(crate) fn remember_remote(target: &SshTarget, sessions: Vec<SessionInfo>) {
    let Some(directory) = history_directory() else {
        return;
    };
    let result = (|| -> Result<()> {
        let route = RemoteRoute::from(target);
        let destination = directory.join(format!("{}.json", route.source()));
        fs::create_dir_all(&directory)?;
        let mut file = tempfile::NamedTempFile::new_in(directory)?;
        serde_json::to_writer(file.as_file_mut(), &RemoteHistory { route, sessions })?;
        file.persist(destination)?;
        Ok(())
    })();
    // History is a best-effort cache. The live connection can be used independently.
    let _ = result;
}

#[expect(
    clippy::large_enum_variant,
    reason = "Each session-manager source owns one target and passes its remote options directly to discovery and attachment."
)]
#[derive(Clone)]
enum Target {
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
    fn name(&self) -> String {
        match self {
            Self::Local { .. } => "Local".to_owned(),
            Self::Remote { options, .. } => {
                let target = &options.target;
                let host = if target.port.is_some() && target.host.contains(':') {
                    format!("[{}]", target.host)
                } else {
                    target.host.clone()
                };
                let address = match &target.user {
                    Some(user) => format!("{user}@{host}"),
                    None => host,
                };
                match target.port {
                    Some(port) => format!("{address}:{port}"),
                    None => address,
                }
            }
        }
    }

    fn attach(&self, session: &SessionInfo, entry: Entry) -> Box<dyn ConnectionFactory> {
        match self {
            Self::Local { manager, .. } => Box::new(SessionConnectionFactory {
                entry,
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
                entry,
            )),
        }
    }
}

#[derive(Clone)]
struct Source {
    target: Target,
    sessions: Vec<SessionInfo>,
    stale: bool,
}

impl Source {
    const fn new(target: Target) -> Self {
        Self {
            target,
            sessions: Vec::new(),
            stale: true,
        }
    }
}

fn remote_history() -> BTreeMap<String, Source> {
    let Some(entries) = history_directory().and_then(|directory| fs::read_dir(directory).ok())
    else {
        return BTreeMap::new();
    };
    let Ok(program) = NativePlatform.current_exe() else {
        return BTreeMap::new();
    };
    let mut sources = BTreeMap::new();
    for entry in entries.flatten() {
        let path = entry.path();
        if path.extension().is_none_or(|extension| extension != "json") {
            continue;
        }
        let Ok(file) = File::open(path) else {
            continue;
        };
        let Ok(RemoteHistory { route, sessions }) = serde_json::from_reader(BufReader::new(file))
        else {
            continue;
        };
        let source = route.source();
        let Ok(options) = crate::remote_options(route.into_target()) else {
            continue;
        };
        sources.insert(
            source,
            Source {
                target: Target::Remote {
                    options,
                    config: None,
                    ipc: Arc::new(NativeLocalIpc),
                    program: program.clone(),
                },
                sessions,
                stale: true,
            },
        );
    }
    sources
}

fn row_id(source: &str, session: &SessionId) -> String {
    format!("{source}:{}", session.0)
}

#[derive(Clone, Copy)]
enum SessionChange {
    Stop,
    Restart,
}

enum Operation {
    Open {
        current_source: String,
    },
    Refresh {
        source: String,
    },
    Create {
        source: String,
        workspace: PathBuf,
        name: String,
    },
    Change {
        source: String,
        action: SessionChange,
        session: SessionInfo,
    },
}

impl Operation {
    fn source(&self) -> &str {
        match self {
            Self::Open { .. } => LOCAL,
            Self::Refresh { source }
            | Self::Create { source, .. }
            | Self::Change { source, .. } => source,
        }
    }

    fn perform_local(
        &self,
        manager: &SessionManager,
        config: Option<&Path>,
    ) -> Result<Option<SessionId>> {
        match self {
            Self::Open { .. } | Self::Refresh { .. } => Ok(None),
            Self::Create {
                workspace, name, ..
            } => {
                let name = (!name.is_empty()).then_some(name.as_str());
                let session = manager.create(workspace, config, &[], name)?;
                Ok(Some(session.session_id))
            }
            Self::Change {
                action, session, ..
            } => {
                let target = SessionTarget::Instance {
                    endpoint: SocketPath::from(PathBuf::from(&session.endpoint)),
                    id: session.session_id.clone(),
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
        &self,
        options: &RemoteOptions,
        config: Option<String>,
    ) -> Result<Option<SessionId>> {
        match self {
            Self::Open { .. } | Self::Refresh { .. } => Ok(None),
            Self::Create {
                workspace, name, ..
            } => {
                let session = options.create(
                    crate::remote::path_string(workspace)?,
                    config,
                    Vec::new(),
                    (!name.is_empty()).then(|| name.clone()),
                )?;
                Ok(Some(session.session_id))
            }
            Self::Change {
                action, session, ..
            } => match action {
                SessionChange::Stop => {
                    options.stop_instance(session)?;
                    Ok(None)
                }
                SessionChange::Restart => {
                    Ok(Some(options.restart_instance(session, config)?.session_id))
                }
            },
        }
    }

    fn perform(
        self,
        mut sources: BTreeMap<String, Source>,
        context: &ConnectionContext,
    ) -> Completion {
        if matches!(self, Self::Open { .. }) {
            for (key, cached) in remote_history() {
                let source = sources
                    .entry(key)
                    .or_insert_with(|| Source::new(cached.target));
                source.sessions = cached.sessions;
            }
        }

        let mut preferred = None;
        let mut errors = Vec::new();
        for (key, source) in &mut sources {
            let selected = key == self.source();
            let refresh = match &source.target {
                Target::Local { manager, config } => {
                    let manager = manager
                        .clone()
                        .with_cancellation(context.cancellation().clone());
                    if selected {
                        match self.perform_local(&manager, config.as_deref()) {
                            Ok(id) => preferred = id.map(|id| row_id(key, &id)),
                            Err(error) => errors.push(format!("{error:#}")),
                        }
                    }
                    manager.entries()
                }
                Target::Remote {
                    options,
                    config,
                    ipc,
                    program,
                } if selected => {
                    match options.with_connection_context(ipc.as_ref(), program.clone(), context) {
                        Ok((options, _broker)) => {
                            match self.perform_remote(&options, config.clone()) {
                                Ok(id) => preferred = id.map(|id| row_id(key, &id)),
                                Err(error) => errors.push(format!("{error:#}")),
                            }
                            options.sessions()
                        }
                        Err(error) => Err(error.into()),
                    }
                }
                Target::Remote {
                    options,
                    ipc,
                    program,
                    ..
                } if matches!(&self, Self::Open { current_source } if key == current_source) => {
                    let mut options = options.clone();
                    options.target.cancellation = Some(context.cancellation().clone());
                    options.existing_sessions(ipc.clone(), program)
                }
                Target::Remote { .. } => continue,
            };
            match refresh {
                Ok(sessions) => {
                    source.sessions = sessions;
                    source.stale = false;
                }
                Err(error) => {
                    source.stale = true;
                    if selected || key == LOCAL {
                        let name = source.target.name();
                        errors.push(format!("Could not refresh {name}: {error:#}"));
                    }
                }
            }
        }
        Completion {
            sources,
            preferred,
            errors,
        }
    }
}

struct Completion {
    sources: BTreeMap<String, Source>,
    preferred: Option<String>,
    errors: Vec<String>,
}

enum State {
    Browsing,
    Working {
        label: &'static str,
        task: ConnectionTask<Completion>,
        page: Box<ConnectionPage>,
    },
    Workspace {
        source: String,
        default: PathBuf,
    },
    Name {
        source: String,
        workspace: PathBuf,
    },
    Confirm(Operation),
}

struct SessionList {
    targets: Arc<Mutex<BTreeMap<String, Target>>>,
    sources: BTreeMap<String, Source>,
    entry: Entry,
    workspace: PathBuf,
    current: Option<(String, SessionId)>,
    current_source: String,
    wake: Arc<WakeSignal>,
    status: String,
    state: State,
}

impl SessionList {
    fn new(
        targets: Arc<Mutex<BTreeMap<String, Target>>>,
        entry: Entry,
        workspace: PathBuf,
        session: Option<&SessionId>,
        current_source: String,
        wake: Arc<WakeSignal>,
    ) -> Result<Self> {
        let sources = targets
            .lock()
            .unwrap()
            .iter()
            .map(|(key, target)| (key.clone(), Source::new(target.clone())))
            .collect();
        let operation = Operation::Open {
            current_source: current_source.clone(),
        };
        let mut list = Self {
            targets,
            sources,
            entry,
            workspace,
            current: session.map(|session| (current_source.clone(), session.clone())),
            current_source,
            wake,
            status: String::new(),
            state: State::Browsing,
        };
        list.request(operation)?;
        Ok(list)
    }

    fn request(&mut self, operation: Operation) -> Result<()> {
        let label = match &operation {
            Operation::Open { .. } | Operation::Refresh { .. } => "Reading sessions…",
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
        let target_name = self
            .sources
            .get(operation.source())
            .context("Session host is no longer available")?
            .target
            .name();
        let sources = self.sources.clone();
        let task = ConnectionTask::start(None, self.wake.clone(), move |context| {
            operation.perform(sources, context)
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

    fn is_current(&self, source: &str, id: &SessionId) -> bool {
        self.current
            .as_ref()
            .is_some_and(|(current_source, current_id)| {
                current_source == source && current_id == id
            })
    }

    fn selected(&self, id: &str) -> Option<(&str, &Source, &SessionInfo)> {
        let (key, id) = id.split_once(':')?;
        let (key, source) = self.sources.get_key_value(key)?;
        let session = source
            .sessions
            .iter()
            .find(|session| session.session_id.0 == id)?;
        Some((key, source, session))
    }

    fn selected_source(&self, selected: Option<&str>) -> &str {
        selected
            .and_then(|id| self.selected(id))
            .map_or(&self.current_source, |(key, _, _)| key)
    }

    fn submit_create(&mut self, input: &str) -> Result<SessionMenuAction> {
        match std::mem::replace(&mut self.state, State::Browsing) {
            State::Workspace { source, default } => {
                let workspace = if input.is_empty() {
                    default
                } else {
                    PathBuf::from(input)
                };
                self.state = State::Name { source, workspace };
                return Ok(SessionMenuAction::Prompt {
                    label: "Name".into(),
                    text: String::new(),
                });
            }
            State::Name { source, workspace } => self.request(Operation::Create {
                source,
                workspace,
                name: input.to_owned(),
            })?,
            _ => {}
        }
        Ok(SessionMenuAction::Continue)
    }

    fn publish(&mut self, completion: Completion) -> SessionMenuEntries {
        let Completion {
            sources,
            preferred,
            errors,
        } = completion;
        if !errors.is_empty() {
            self.status = errors.join(" · ");
        }
        {
            let mut targets = self.targets.lock().unwrap();
            for (key, source) in &sources {
                targets
                    .entry(key.clone())
                    .or_insert_with(|| source.target.clone());
            }
        }
        let preferred = preferred.or_else(|| {
            if self
                .sources
                .values()
                .any(|source| !source.sessions.is_empty())
            {
                return None;
            }
            self.current.as_ref().map(|(key, id)| row_id(key, id))
        });
        self.sources = sources;
        SessionMenuEntries {
            rows: self.rows(),
            preferred,
        }
    }

    fn rows(&self) -> Vec<SessionMenuEntry> {
        self.sources
            .iter()
            .flat_map(|(key, source)| {
                let host = source.target.name();
                source
                    .sessions
                    .iter()
                    .map(move |session| (key, source.stale, host.clone(), session))
            })
            .map(|(key, stale, host, session)| SessionMenuEntry {
                id: row_id(key, &session.session_id),
                name: session.name.clone(),
                workspace: session.workspace.clone(),
                host,
                state: match (stale, self.is_current(key, &session.session_id)) {
                    (true, current) => SessionMenuEntryState::Cached { current },
                    (false, true) => SessionMenuEntryState::Current {
                        dirty: session.modified,
                    },
                    (false, false) => SessionMenuEntryState::Other {
                        dirty: session.modified,
                        attached: session.attached,
                    },
                },
            })
            .collect()
    }
}

impl SessionMenu for SessionList {
    fn poll(&mut self) -> Option<SessionMenuEntries> {
        let State::Working { task, page, .. } = &mut self.state else {
            return None;
        };
        task.update(page);
        let completion = task.finish()?;
        self.state = State::Browsing;
        match completion {
            Ok(completion) => Some(self.publish(completion)),
            Err(error) => {
                self.status = format!("{error:#}");
                None
            }
        }
    }

    fn status(&self) -> &str {
        match &self.state {
            State::Working { label, .. } if self.status.is_empty() => label,
            _ => &self.status,
        }
    }

    fn update(&mut self, command: SessionMenuCommand<'_>) -> Result<SessionMenuAction> {
        if matches!(self.state, State::Working { .. }) {
            return Ok(SessionMenuAction::Continue);
        }
        match command {
            SessionMenuCommand::Submit(input) => return self.submit_create(input),
            SessionMenuCommand::Confirm => {
                if let State::Confirm(operation) =
                    std::mem::replace(&mut self.state, State::Browsing)
                {
                    self.request(operation)?;
                }
            }
            SessionMenuCommand::Cancel => self.state = State::Browsing,
            SessionMenuCommand::Create(selected) => {
                let source = self.selected_source(selected);
                let default = if source == self.current_source {
                    self.workspace.clone()
                } else if source == LOCAL {
                    self.entry.workspace.clone()
                } else {
                    PathBuf::from(".")
                };
                let Some(target) = self.sources.get(source) else {
                    self.status = "Session host is no longer available".into();
                    return Ok(SessionMenuAction::Continue);
                };
                let host = target.target.name();
                let label = format!("Workspace on {host} [{}]", default.display());
                self.state = State::Workspace {
                    source: source.to_owned(),
                    default,
                };
                return Ok(SessionMenuAction::Prompt {
                    label,
                    text: String::new(),
                });
            }
            SessionMenuCommand::Refresh(selected) => {
                let source = self.selected_source(selected);
                self.request(Operation::Refresh {
                    source: source.to_owned(),
                })?;
            }
            SessionMenuCommand::Attach(id) => {
                if let Some((key, source, session)) = self.selected(id)
                    && !self.is_current(key, &session.session_id)
                {
                    return Ok(SessionMenuAction::Switch(
                        source.target.attach(session, self.entry.clone()),
                    ));
                }
            }
            command @ (SessionMenuCommand::Stop(id) | SessionMenuCommand::Restart(id)) => {
                let Some((key, source, session)) = self.selected(id) else {
                    return Ok(SessionMenuAction::Continue);
                };
                if self.is_current(key, &session.session_id) {
                    self.status =
                        "Switch sessions before stopping or restarting the current session".into();
                    return Ok(SessionMenuAction::Continue);
                }
                if source.stale {
                    self.status =
                        "Refresh this host before stopping or restarting a session".into();
                    return Ok(SessionMenuAction::Continue);
                }
                let (action, question, warning) = if matches!(command, SessionMenuCommand::Stop(_))
                {
                    (SessionChange::Stop, "Stop selected session?", None)
                } else {
                    (
                        SessionChange::Restart,
                        "Restart selected session?",
                        Some(
                            "Restart restores documents and layout when supported; undo history is lost.".into(),
                        ),
                    )
                };
                self.state = State::Confirm(Operation::Change {
                    source: key.to_owned(),
                    action,
                    session: session.clone(),
                });
                return Ok(SessionMenuAction::Confirm {
                    question: question.into(),
                    warning,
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

pub(crate) struct Launcher {
    targets: Arc<Mutex<BTreeMap<String, Target>>>,
    pub(crate) entry: Entry,
}

impl Launcher {
    pub(crate) fn local(manager: SessionManager, entry: Entry) -> Self {
        let local = Target::Local {
            manager,
            config: entry.config.clone(),
        };
        Self {
            targets: Arc::new(Mutex::new(BTreeMap::from([(LOCAL.to_owned(), local)]))),
            entry,
        }
    }

    pub(crate) fn add_remote(
        &self,
        options: RemoteOptions,
        config: Option<String>,
        ipc: Arc<dyn LocalIpc>,
        program: PathBuf,
    ) {
        let key = remote_source(&options.target);
        let target = Target::Remote {
            options,
            config,
            ipc,
            program,
        };
        self.targets.lock().unwrap().insert(key, target);
    }

    fn list(
        &self,
        session: Option<&SessionId>,
        workspace: PathBuf,
        source: Option<&str>,
        wake: Arc<WakeSignal>,
    ) -> Result<SessionList> {
        SessionList::new(
            self.targets.clone(),
            self.entry.clone(),
            workspace,
            session,
            source.unwrap_or(LOCAL).to_owned(),
            wake,
        )
    }
}

impl SessionMenuLauncher for Launcher {
    fn open(
        &self,
        session: &SessionId,
        workspace: &str,
        source: Option<&str>,
        wake: Arc<WakeSignal>,
    ) -> Result<Box<dyn SessionMenu>> {
        Ok(Box::new(self.list(
            Some(session),
            PathBuf::from(workspace),
            source,
            wake,
        )?))
    }
}

pub(crate) fn run(launcher: &Launcher, mut attach_error: Option<anyhow::Error>) -> Result<()> {
    let workspace = &launcher.entry.workspace;
    ensure!(
        stdin().is_terminal() && stdout().is_terminal(),
        "session manager requires an interactive terminal"
    );
    let (catalog, styles, editor_options) = {
        let mut session = zess_session::Session::new(
            workspace.to_path_buf(),
            &[],
            launcher.entry.config.clone(),
        )?;
        let state = session.snapshot();
        (
            session.binding_catalog(),
            state.styles,
            state.editor_options,
        )
    };
    loop {
        let mut terminal = CrosstermTerminal::enter()?;
        let mut list =
            launcher.list(None, workspace.to_path_buf(), None, terminal.wake_signal())?;
        if let Some(error) = attach_error.take() {
            list.status = format!("Could not attach: {error:#}");
        }
        let SessionMenuAction::Switch(factory) = run_session_manager(
            Box::new(list),
            &mut terminal,
            catalog.clone(),
            &styles,
            editor_options.mouse,
            editor_options.scroll_lines,
        )?
        else {
            return Ok(());
        };
        drop(terminal);
        attach_error = zess_terminal::run_with_session_menu(factory, &[], launcher).err();
    }
}
