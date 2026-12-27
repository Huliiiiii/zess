use std::path::PathBuf;

use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
use zess_ipc::SocketPath;
use zess_platform::{NativePlatform, Platform};
use zess_protocol::{RestartPlan, SessionId};
use zess_terminal::{
    ConnectionFactory, RestartLauncher, resume_with_session_menu, run_with_session_menu,
};

use crate::{
    LocalSessionTarget, SessionConnectionFactory,
    remote::RemoteSelection,
    server::SessionManager,
    session_manager::{Launcher, RemoteRoute},
};

#[cfg(all(test, unix))]
mod tests;

pub(super) const COMMAND: &str = "--resume-terminal";
pub(super) const SESSION_STOPPED: &str =
    "The previous session stopped, but Zess could not start its replacement";

#[derive(Clone, Serialize, Deserialize)]
pub(super) enum ReturnTo {
    Shell,
    SessionManager,
}

#[derive(Clone, Serialize, Deserialize)]
pub(super) struct Entry {
    pub(super) workspace: PathBuf,
    pub(super) config: Option<PathBuf>,
    pub(super) return_to: ReturnTo,
}

#[derive(Serialize, Deserialize)]
pub(super) enum Route {
    Local {
        endpoint: PathBuf,
    },
    Remote {
        route: RemoteRoute,
        config: Option<String>,
    },
}

impl Route {
    pub(super) fn prepare(
        self,
        entry: &Entry,
        session: &SessionId,
        client_id: &str,
    ) -> Result<RestartLauncher> {
        let program = NativePlatform.installed_executable()?;
        NativePlatform
            .check_executable(&program)
            .with_context(|| format!("cannot run {}", program.display()))?;
        let request = Request {
            entry: entry.clone(),
            route: self,
            session: session.clone(),
            client_id: client_id.to_owned(),
        };
        // Serialize all local paths before asking the server to stop.
        let encoded =
            serde_json::to_string(&request).context("Cannot restart with a non-UTF-8 path")?;
        Ok(Box::new(move |plan| {
            let failure = || {
                let location = match &request.route {
                    Self::Local { endpoint } => endpoint.display().to_string(),
                    Self::Remote { route, .. } => route.host.clone(),
                };
                match &plan {
                    RestartPlan::Client => format!(
                        "Could not start {} to resume session {} at {location}",
                        program.display(),
                        request.session.0
                    ),
                    RestartPlan::Session { workspace, .. } => format!(
                        "Session {} at {location} stopped. Could not start {} for {}",
                        request.session.0,
                        program.display(),
                        workspace.display()
                    ),
                }
            };
            let encoded_plan = serde_json::to_string(&plan).with_context(failure)?;
            NativePlatform
                .replace_process(&program, &[COMMAND, &encoded, &encoded_plan])
                .with_context(failure)
        }))
    }
}

#[derive(Serialize, Deserialize)]
struct Request {
    entry: Entry,
    route: Route,
    session: SessionId,
    client_id: String,
}

pub(super) fn resume(encoded: &str, plan: &str) -> Result<()> {
    let Request {
        entry,
        route,
        session,
        client_id,
    } = serde_json::from_str(encoded).context("read terminal restart request")?;
    let plan = serde_json::from_str(plan).context("read session restart plan")?;
    if let Some(config) = &entry.config {
        zess_text::HelixSyntaxProvider::initialize_shared(config)?;
    }
    let manager = SessionManager::native();
    let launcher = Launcher::local(manager.clone(), entry);
    let resume_client = matches!(plan, RestartPlan::Client);
    let factory = restart_factory(route, &session, plan, manager, &launcher);
    let result = if resume_client {
        factory
            .and_then(|factory| resume_with_session_menu(factory, &session, &client_id, &launcher))
    } else {
        factory
            .context(SESSION_STOPPED)
            .and_then(|factory| run_with_session_menu(factory, &[], &launcher))
    };
    match launcher.entry.return_to {
        ReturnTo::Shell => result,
        ReturnTo::SessionManager => crate::session_manager::run(&launcher, result.err()),
    }
}

fn restart_factory(
    route: Route,
    session: &SessionId,
    plan: RestartPlan,
    manager: SessionManager,
    launcher: &Launcher,
) -> Result<Box<dyn ConnectionFactory>> {
    match route {
        Route::Local { endpoint } => {
            let endpoint = SocketPath::from(endpoint);
            let target = match plan {
                RestartPlan::Client => LocalSessionTarget::Resume {
                    endpoint,
                    id: session.clone(),
                },
                RestartPlan::Session {
                    workspace,
                    name,
                    config,
                } => LocalSessionTarget::Create {
                    endpoint,
                    workspace,
                    name,
                    config,
                },
            };
            Ok(Box::new(SessionConnectionFactory {
                manager,
                target,
                entry: launcher.entry.clone(),
            }))
        }
        Route::Remote { route, config } => {
            let selection = match plan {
                RestartPlan::Client => RemoteSelection::Resume {
                    id: session.clone(),
                    config,
                },
                RestartPlan::Session {
                    workspace,
                    name,
                    config,
                } => RemoteSelection::Recreate {
                    workspace: crate::remote::path_string(&workspace)?,
                    name,
                    config: config
                        .as_deref()
                        .map(crate::remote::path_string)
                        .transpose()?,
                },
            };
            Ok(Box::new(crate::remote_session(
                crate::remote_options(route.into_target())?,
                selection,
                launcher,
            )?))
        }
    }
}
