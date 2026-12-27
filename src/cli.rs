use std::path::{Path, PathBuf};

use anyhow::{Context, Result, bail};
use zess_ipc::SocketPath;
use zess_remote::{ProxyMode, SshTarget};
use zess_session::SessionLifetime;

use crate::remote;

#[cfg(test)]
mod plugin_call_tests;
#[cfg(test)]
mod ssh_cli_tests;

#[derive(Default)]
pub(super) struct SshOptions {
    port: Option<u16>,
    user: Option<String>,
    identity: Option<PathBuf>,
    config: Option<PathBuf>,
    jump: Option<String>,
}

impl SshOptions {
    fn parse(
        &mut self,
        option: &str,
        arguments: &mut impl Iterator<Item = String>,
    ) -> Result<bool> {
        match option {
            "--ssh-port" => {
                self.port = Some(
                    arguments
                        .next()
                        .context("--ssh-port needs a port")?
                        .parse()
                        .context("invalid SSH port")?,
                );
            }
            "--ssh-user" => self.user = Some(arguments.next().context("--ssh-user needs a user")?),
            "--ssh-identity" => {
                self.identity = Some(PathBuf::from(
                    arguments.next().context("--ssh-identity needs a path")?,
                ));
            }
            "--ssh-config" => {
                self.config = Some(PathBuf::from(
                    arguments.next().context("--ssh-config needs a path")?,
                ));
            }
            "--ssh-jump" => self.jump = Some(arguments.next().context("--ssh-jump needs a host")?),
            _ => return Ok(false),
        }
        Ok(true)
    }

    pub(super) const fn is_empty(&self) -> bool {
        self.port.is_none()
            && self.user.is_none()
            && self.identity.is_none()
            && self.config.is_none()
            && self.jump.is_none()
    }

    pub(super) fn target(self, host: String) -> SshTarget {
        let mut target = SshTarget::new(host);
        target.port = self.port;
        target.user = self.user;
        target.identity_file = self.identity;
        target.config_file = self.config;
        target.jump_host = self.jump;
        target
    }
}

pub(super) const SSH_USAGE: &str = "zess ssh [OPTIONS] [USER@]HOST [DIR] [-- PATH...]\n       zess ssh [OPTIONS] [USER@]HOST --session NAME|ID [-- PATH...]\n       zess ssh [OPTIONS] [USER@]HOST --new NAME [DIR] [-- PATH...]";

pub(super) struct SshCommand {
    pub(super) target: SshTarget,
    pub(super) selection: remote::RemoteSelection,
    pub(super) files: Vec<PathBuf>,
}

fn ssh_target(mut options: SshOptions, destination: &str) -> Result<SshTarget> {
    let host = if let Some((user, host)) = destination.split_once('@') {
        if user.is_empty() || user.contains(':') {
            bail!("SSH destination needs a user name before @");
        }
        if options
            .user
            .as_deref()
            .is_some_and(|explicit| explicit != user)
        {
            bail!("SSH destination user conflicts with --ssh-user");
        }
        options.user = Some(user.to_owned());
        host
    } else {
        destination
    };
    let host = host
        .strip_prefix('[')
        .and_then(|host| host.strip_suffix(']'))
        .unwrap_or(host);
    if host.is_empty()
        || host.starts_with('-')
        || host.contains(['@', '/', '\0'])
        || host.chars().any(char::is_whitespace)
    {
        bail!("SSH destination needs a host name or SSH config alias");
    }

    Ok(options.target(host.to_owned()))
}

fn parse_ssh_command(mut arguments: impl Iterator<Item = String>) -> Result<SshCommand> {
    let mut options = SshOptions::default();
    let mut destination = None;
    let mut workspace = None;
    let mut session = None;
    let mut new_session = None;
    let mut config = None;
    let mut selectors = arguments.by_ref().take_while(|argument| argument != "--");
    while let Some(argument) = selectors.next() {
        match argument.as_str() {
            "--session" => {
                let selector = selectors.next().context("--session needs a name or ID")?;
                if session.replace(selector).is_some() {
                    bail!("select a session once");
                }
            }
            "--new" => {
                let name = selectors
                    .next()
                    .filter(|name| !name.is_empty() && !name.starts_with("--"))
                    .context("--new needs a session name")?;
                if new_session.replace(name).is_some() {
                    bail!("specify --new once");
                }
            }
            "--config" => config = Some(selectors.next().context("--config needs a file")?),
            option if options.parse(option, &mut selectors)? => {}
            _ if argument.starts_with('-') => bail!("unknown SSH option {argument}"),
            _ if destination.is_none() => destination = Some(argument),
            _ if workspace.is_none() => workspace = Some(argument),
            _ => bail!("specify one remote workspace directory and put file paths after --"),
        }
    }

    let destination = destination.with_context(|| format!("usage: {SSH_USAGE}"))?;
    let target = ssh_target(options, &destination)?;

    let selection = if let Some(session) = session {
        if new_session.is_some() {
            bail!("--new cannot be used with --session");
        }
        if workspace.is_some() {
            bail!("select a remote workspace directory or use --session");
        }
        if config.is_some() {
            bail!("--config cannot be used with --session");
        }
        remote::RemoteSelection::Session(session)
    } else if let Some(name) = new_session {
        remote::RemoteSelection::NewSession {
            name,
            workspace: workspace.unwrap_or_else(|| ".".to_owned()),
            config,
        }
    } else {
        remote::RemoteSelection::Workspace {
            workspace: workspace.unwrap_or_else(|| ".".to_owned()),
            config,
            attach_only: false,
        }
    };
    Ok(SshCommand {
        target,
        selection,
        files: arguments.map(PathBuf::from).collect(),
    })
}

#[derive(PartialEq)]
pub(super) enum GrammarAction {
    Fetch,
    Build,
}

#[derive(PartialEq)]
pub(super) enum Mode {
    Edit,
    Attach,
    Server,
    List,
    Stop,
    Restart,
    New,
    Manager,
    Grammar(GrammarAction),
}

pub(super) struct EditorArgs {
    pub(super) mode: Mode,
    pub(super) workspace: Option<PathBuf>,
    pub(super) socket: Option<SocketPath>,
    pub(super) config: Option<PathBuf>,
    pub(super) files: Vec<PathBuf>,
    pub(super) force: bool,
    pub(super) json: bool,
    pub(super) session_id: Option<String>,
    pub(super) session_name: Option<String>,
    pub(super) session_lifetime: SessionLifetime,
    pub(super) ssh_host: Option<String>,
    pub(super) ssh_options: SshOptions,
    pub(super) remote_workspace: Option<String>,
}

pub(super) enum Command {
    Clipboard(String),
    Proxy(ProxyMode),
    Ssh(SshCommand),
    Help,
    SshHelp,
    Version,
    SessionCall {
        session_id: zess_protocol::SessionId,
        target: Option<SshTarget>,
        json: bool,
        stdin: bool,
        namespace: String,
        args: Vec<String>,
    },
    SessionManager {
        workspace: Option<PathBuf>,
        config: Option<PathBuf>,
    },
    Editor(EditorArgs),
}

fn parse_session_call(mut arguments: impl Iterator<Item = String>) -> Result<Command> {
    let mut session_id = None;
    let mut destination = None;
    let mut options = SshOptions::default();
    let mut json = false;
    let mut stdin = false;
    let namespace = loop {
        let token = arguments
            .next()
            .context("session call needs a plugin namespace")?;
        match token.as_str() {
            "-h" | "--help" => return Ok(Command::Help),
            "--session" => {
                let id = arguments
                    .next()
                    .filter(|id| !id.is_empty() && !id.starts_with('-'))
                    .context("--session needs an ID")?;
                if session_id.replace(zess_protocol::SessionId(id)).is_some() {
                    bail!("select a session once");
                }
            }
            "--ssh" => {
                let host = arguments
                    .next()
                    .context("--ssh needs a host or SSH alias")?;
                if destination.replace(host).is_some() {
                    bail!("select an SSH destination once");
                }
            }
            "--json" => json = true,
            "--stdin" => stdin = true,
            option if options.parse(option, &mut arguments)? => {}
            _ if token.starts_with('-') => bail!("unknown session call option {token}"),
            "" => bail!("session call needs a plugin namespace"),
            _ => break token,
        }
    };
    let target = match destination {
        Some(host) => Some(ssh_target(options, &host)?),
        None if options.is_empty() => None,
        None => bail!("SSH options require --ssh"),
    };
    Ok(Command::SessionCall {
        session_id: session_id.context("session call requires --session ID")?,
        target,
        json,
        stdin,
        namespace,
        args: arguments.collect(),
    })
}

fn merge_ssh_address(
    address: &str,
    workspace: Option<&Path>,
    ssh_host: &mut Option<String>,
    ssh_options: &mut SshOptions,
    remote_workspace: &mut Option<String>,
) -> Result<()> {
    let address = remote::SshAddress::parse(address)?;
    if ssh_host.as_deref().is_some_and(|host| host != address.host)
        || ssh_options
            .user
            .as_deref()
            .zip(address.user)
            .is_some_and(|(explicit, parsed)| explicit != parsed)
        || ssh_options
            .port
            .zip(address.port)
            .is_some_and(|(explicit, parsed)| explicit != parsed)
    {
        bail!("SSH address conflicts with explicit SSH options");
    }
    if remote_workspace
        .as_deref()
        .is_some_and(|path| path != address.workspace)
        || workspace.is_some_and(|path| path.to_str() != Some(address.workspace))
    {
        bail!("SSH address conflicts with the specified workspace");
    }
    *ssh_host = Some(address.host.to_owned());
    if ssh_options.user.is_none() {
        ssh_options.user = address.user.map(str::to_owned);
    }
    ssh_options.port = ssh_options.port.or(address.port);
    *remote_workspace = Some(address.workspace.to_owned());
    Ok(())
}

#[expect(
    clippy::too_many_lines,
    reason = "The parser consumes mode switches and their arguments from one token stream before validating the options for the resulting command."
)]
pub(super) fn parse(initial: Vec<String>) -> Result<Command> {
    match initial.first().map(String::as_str) {
        Some(zess_terminal::CLIPBOARD_HELPER_ARG) => {
            let operation = initial
                .into_iter()
                .nth(1)
                .context("clipboard operation missing")?;
            return Ok(Command::Clipboard(operation));
        }
        Some("remote-proxy") => {
            let mode = if initial.get(1).is_some_and(|arg| arg == "--multiplex") {
                ProxyMode::Multiplexed
            } else {
                ProxyMode::Single
            };
            return Ok(Command::Proxy(mode));
        }
        Some("ssh") => {
            return match initial.get(1).map(String::as_str) {
                Some("--help" | "-h") => Ok(Command::SshHelp),
                Some("--version" | "-V") => Ok(Command::Version),
                _ => parse_ssh_command(initial.into_iter().skip(1)).map(Command::Ssh),
            };
        }
        _ => {}
    }

    let mut mode = Mode::Edit;
    let mut workspace = None;
    let mut socket = None;
    let mut config = None;
    let mut files = Vec::new();
    let mut force = false;
    let mut json = false;
    let mut session_id = None;
    let mut session_name = None;
    let mut session_lifetime = SessionLifetime::Retained;
    let mut connect_by_id = false;
    let mut ssh_host = None;
    let mut ssh_options = SshOptions::default();
    let mut remote_workspace = None;
    let mut ssh_address = None;
    let mut arguments = initial.into_iter().peekable();
    if arguments
        .peek()
        .is_some_and(|arg| matches!(arg.as_str(), "server" | "attach" | "session"))
    {
        mode = match arguments.next().as_deref() {
            Some("server") => Mode::Server,
            Some("attach") => Mode::Attach,
            Some("session") => match arguments.next().as_deref() {
                Some("list") => Mode::List,
                Some("call") => return parse_session_call(arguments),
                Some("manager") => Mode::Manager,
                Some("new") => Mode::New,
                Some("attach") => {
                    connect_by_id = true;
                    Mode::Attach
                }
                Some("stop") => Mode::Stop,
                Some("restart") => Mode::Restart,
                _ => {
                    bail!("usage: zess session manager|list|call|new|attach|stop|restart [OPTIONS]")
                }
            },
            _ => unreachable!(),
        };
    }
    if mode == Mode::Server
        && arguments
            .peek()
            .is_some_and(|arg| matches!(arg.as_str(), "start" | "list" | "stop" | "restart"))
    {
        bail!("use zess session new|list|stop|restart");
    }
    while let Some(argument) = arguments.next() {
        match argument.as_str() {
            "--help" | "-h" => return Ok(Command::Help),
            "--version" | "-V" => return Ok(Command::Version),
            "--json" => json = true,
            "--session" => {
                if session_id
                    .replace(arguments.next().context("--session needs an ID")?)
                    .is_some()
                {
                    bail!("select a session once, by ID or --session");
                }
            }
            "--ssh" => {
                ssh_host = Some(
                    arguments
                        .next()
                        .context("--ssh needs a host or SSH alias")?,
                );
            }
            option if ssh_options.parse(option, &mut arguments)? => {}
            "--remote-workspace" => {
                let path = arguments
                    .next()
                    .context("--remote-workspace needs a path")?;
                if remote_workspace.replace(path).is_some() {
                    bail!("select a remote workspace once");
                }
            }
            "--pending-attach" if mode == Mode::Server => {
                session_lifetime = SessionLifetime::Pending;
            }
            "--session-name" if mode == Mode::Server => {
                session_name = Some(arguments.next().context("--session-name needs a name")?);
            }
            "--workspace" => {
                if workspace.is_some() {
                    bail!("select a workspace once");
                }
                workspace = Some(PathBuf::from(
                    arguments.next().context("--workspace needs a directory")?,
                ));
            }
            "--socket" => {
                let path = arguments.next().context("--socket needs a path")?;
                if socket
                    .replace(SocketPath::from(PathBuf::from(path)))
                    .is_some()
                {
                    bail!("select a socket once");
                }
            }
            "--config" => {
                config = Some(PathBuf::from(
                    arguments.next().context("--config needs a file")?,
                ));
            }
            "--grammar" => {
                if mode != Mode::Edit {
                    bail!("--grammar cannot be combined with another mode");
                }
                let action = match arguments.next().as_deref() {
                    Some("fetch") => GrammarAction::Fetch,
                    Some("build") => GrammarAction::Build,
                    _ => bail!("usage: zess --grammar fetch|build [GRAMMARS...]"),
                };
                mode = Mode::Grammar(action);
            }
            "--force" if matches!(mode, Mode::Stop | Mode::Restart) => force = true,
            "--" => {
                files.extend(arguments.map(PathBuf::from));
                break;
            }
            _ if argument.starts_with("ssh://") => {
                if ssh_address.replace(argument).is_some() {
                    bail!("only one SSH address may be specified");
                }
            }
            _ if argument.starts_with('-') => bail!("unknown option {argument}"),
            _ => files.push(PathBuf::from(argument)),
        }
    }
    if mode == Mode::Manager {
        if json
            || !files.is_empty()
            || socket.is_some()
            || session_id.is_some()
            || ssh_address.is_some()
            || ssh_host.is_some()
            || !ssh_options.is_empty()
            || remote_workspace.is_some()
        {
            bail!("usage: zess session manager [--workspace DIR] [--config FILE]");
        }
        return Ok(Command::SessionManager { workspace, config });
    }

    if let Some(address) = ssh_address.as_deref() {
        merge_ssh_address(
            address,
            workspace.as_deref(),
            &mut ssh_host,
            &mut ssh_options,
            &mut remote_workspace,
        )?;
    }
    if connect_by_id && session_id.is_none() && !files.is_empty() {
        session_id = Some(remote::path_string(&files.remove(0))?);
    }
    if mode == Mode::Edit && session_id.is_some() {
        mode = Mode::Attach;
    }
    Ok(Command::Editor(EditorArgs {
        mode,
        workspace,
        socket,
        config,
        files,
        force,
        json,
        session_id,
        session_name,
        session_lifetime,
        ssh_host,
        ssh_options,
        remote_workspace,
    }))
}
