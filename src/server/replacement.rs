use std::sync::atomic::{AtomicUsize, Ordering};

use zess_protocol::{
    ClientExitDisposition, CommandAction, CommandTarget, MAX_MESSAGE_BYTES, RequestId,
    bindings::HostRequest,
};

use super::*;

pub(crate) struct SelectedConnection {
    pub(crate) stream: Stream,
    pub(crate) info: SessionInfo,
    pub(crate) process: Box<dyn ProcessStop>,
    pub(crate) replaced_protocol: Option<u32>,
}

enum LegacyExit {
    ExclusiveAttach,
    ClientExit,
}

impl LegacyExit {
    const fn for_protocol(protocol: u32) -> Option<Self> {
        match protocol {
            4..=6 => Some(Self::ExclusiveAttach),
            // These builds allow multiple terminals but support ClientExit.
            7..=10 => Some(Self::ClientExit),
            _ => None,
        }
    }
}

enum ReplacementMethod {
    Managed,
    Legacy {
        exit: LegacyExit,
        version: VersionInfo,
    },
}

impl ReplacementMethod {
    fn for_session(info: &SessionInfo, build_id: String) -> Option<Self> {
        if info.management.stop_for_replacement {
            return Some(Self::Managed);
        }

        let protocol_version = info.version.protocol_version;
        Some(Self::Legacy {
            exit: LegacyExit::for_protocol(protocol_version)?,
            version: VersionInfo {
                protocol_version,
                build_id,
            },
        })
    }
}

// Decode only the parts of the historical terminal messages needed to quit
// through the old server's StopIfUnused policy.
#[derive(Deserialize)]
struct LegacyView {
    view_id: u64,
    buffer_id: u64,
}

#[derive(Deserialize)]
struct LegacySnapshot {
    focused_view: Option<u64>,
    views: Vec<LegacyView>,
}

#[derive(Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
enum LegacyActionKind {
    Close {
        buffer_id: u64,
        force: bool,
    },
    #[serde(other)]
    Other,
}

#[derive(Deserialize)]
struct LegacyAction {
    id: u64,
    kind: LegacyActionKind,
}

#[derive(Deserialize)]
struct LegacyDelta {
    client_actions: Vec<LegacyAction>,
}

#[derive(Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
enum LegacyOutcome {
    Applied,
    #[serde(other)]
    Other,
}

#[derive(Deserialize)]
#[serde(tag = "status", rename_all = "snake_case")]
enum LegacyResult {
    Completed {
        outcome: LegacyOutcome,
    },
    #[serde(other)]
    Other,
}

#[derive(Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
enum LegacyMessage {
    Attached {
        server_instance: ServerInstanceId,
    },
    Snapshot {
        session_id: SessionId,
        server_instance: ServerInstanceId,
        state: LegacySnapshot,
    },
    Delta {
        delta: LegacyDelta,
    },
    CommandResult {
        request_id: RequestId,
        result: LegacyResult,
    },
    Detached {
        disposition: ClientExitDisposition,
    },
    Rejected {
        reason: String,
    },
    Chunk {
        json: String,
        last: bool,
    },
    #[serde(other)]
    Other,
}

struct LegacyTerminal {
    stream: Stream,
    decoder: framing::Decoder,
}

impl LegacyTerminal {
    fn receive(&mut self, manager: &SessionManager, deadline: Instant) -> Result<LegacyMessage> {
        let mut assembled = String::new();
        loop {
            let message = manager.read_response(
                &mut self.stream,
                &mut self.decoder,
                deadline,
                MAX_MESSAGE_BYTES + 4096,
            )?;
            match message {
                LegacyMessage::Chunk { json, last } => {
                    ensure!(
                        assembled.len() + json.len() <= MAX_MESSAGE_BYTES,
                        "legacy terminal message exceeds the size limit"
                    );
                    assembled.push_str(&json);
                    if last {
                        return Ok(serde_json::from_str(&assembled)?);
                    }
                }
                LegacyMessage::Rejected { reason } => bail!("{reason}"),
                message => {
                    ensure!(assembled.is_empty(), "incomplete legacy terminal message");
                    return Ok(message);
                }
            }
        }
    }

    fn command(
        &mut self,
        manager: &SessionManager,
        info: &SessionInfo,
        request_id: RequestId,
        action: CommandAction,
    ) -> Result<()> {
        manager.send_request(
            &mut self.stream,
            &ClientMessage::Command {
                request_id,
                server_instance: info.server_instance.clone(),
                action,
            },
        )
    }
}

impl SessionManager {
    fn stop_exclusive_legacy_session(
        &self,
        endpoint: &SocketPath,
        mut guard: Stream,
        info: &SessionInfo,
        process: &dyn ProcessStop,
        version: &VersionInfo,
    ) -> Result<()> {
        let mut stop = self.reconnect_peer(endpoint, process, "replace")?;
        self.handshake_as(&mut stop, version)?;
        self.handshake_as(&mut guard, version)?;
        // Legacy Stop checks for unsaved buffers but permits stopping an attached
        // client. Hold its exclusive attachment until Stop has entered shutdown.
        match self.request_on(
            &mut guard,
            &ClientMessage::Attach {
                expected_session: Some(info.session_id.clone()),
                client_id: format!("zess-ssh-replacement-{}", self.host.process_id()),
                width: 80,
                height: 24,
                files: Vec::new(),
                initial_documents: false,
            },
        )? {
            ServerMessage::Attached {
                server_instance, ..
            } if server_instance == info.server_instance => {}
            ServerMessage::Rejected { reason } => bail!("{reason}"),
            _ => bail!("unexpected attachment response from {}", endpoint.display()),
        }
        match self.request_on(&mut stop, &ClientMessage::Stop { force: false })? {
            ServerMessage::Exited => {}
            ServerMessage::Rejected { .. } => {
                bail!(
                    "the session has unsaved changes. Save them with a protocol {} client, detach, and retry",
                    version.protocol_version
                )
            }
            _ => bail!("unexpected management response from {}", endpoint.display()),
        }
        Ok(())
    }

    fn attach_legacy_terminal(
        &self,
        mut stream: Stream,
        info: &SessionInfo,
        version: &VersionInfo,
    ) -> Result<(LegacyTerminal, LegacyView)> {
        static REPLACEMENT_CLIENT: AtomicUsize = AtomicUsize::new(0);

        self.handshake_as(&mut stream, version)?;
        let attempt = REPLACEMENT_CLIENT.fetch_add(1, Ordering::Relaxed);
        self.send_request(
            &mut stream,
            &ClientMessage::Attach {
                expected_session: Some(info.session_id.clone()),
                client_id: format!("zess-ssh-replacement-{}-{attempt}", self.host.process_id()),
                width: 80,
                height: 24,
                files: Vec::new(),
                initial_documents: false,
            },
        )?;
        let mut terminal = LegacyTerminal {
            stream,
            decoder: framing::Decoder::default(),
        };
        let deadline = Instant::now() + Duration::from_secs(2);
        ensure!(
            matches!(
                terminal.receive(self, deadline)?,
                LegacyMessage::Attached { server_instance } if server_instance == info.server_instance
            ),
            "legacy server did not attach the selected session"
        );
        let LegacyMessage::Snapshot {
            session_id,
            server_instance,
            state,
        } = terminal.receive(self, deadline)?
        else {
            bail!("legacy server did not send its initial snapshot");
        };
        ensure!(
            session_id == info.session_id && server_instance == info.server_instance,
            "legacy session changed before quitting"
        );
        let view = state
            .views
            .into_iter()
            .find(|view| Some(view.view_id) == state.focused_view)
            .context("legacy session has no focused view to quit")?;
        Ok((terminal, view))
    }

    fn quit_legacy_session(
        &self,
        stream: Stream,
        info: &SessionInfo,
        version: &VersionInfo,
    ) -> Result<ClientExitDisposition> {
        let (mut terminal, view) = self.attach_legacy_terminal(stream, info, version)?;
        let quit = RequestId(1);
        terminal.command(
            self,
            info,
            quit,
            CommandAction::Request {
                target: CommandTarget::View {
                    view_id: view.view_id,
                    buffer_id: view.buffer_id,
                },
                request: HostRequest::Action {
                    name: "quit".into(),
                    argument: serde_json::Value::Null,
                },
            },
        )?;
        let mut close = None;
        let deadline = Instant::now() + Duration::from_secs(2);
        loop {
            match terminal.receive(self, deadline)? {
                LegacyMessage::Delta { delta } => {
                    close = delta
                        .client_actions
                        .into_iter()
                        .find_map(|action| match action.kind {
                            LegacyActionKind::Close {
                                buffer_id,
                                force: false,
                            } if buffer_id == view.buffer_id => Some(action.id),
                            _ => None,
                        });
                }
                LegacyMessage::CommandResult { request_id, result } if request_id == quit => {
                    if !matches!(
                        result,
                        LegacyResult::Completed {
                            outcome: LegacyOutcome::Applied
                        }
                    ) {
                        return Ok(ClientExitDisposition::Retained);
                    }
                    break;
                }
                _ => {}
            }
        }
        let Some(action_id) = close else {
            return Ok(ClientExitDisposition::Retained);
        };

        let exit = RequestId(2);
        terminal.command(
            self,
            info,
            exit,
            CommandAction::ClientExit {
                action_id,
                buffer_id: view.buffer_id,
            },
        )?;
        // ClientExit atomically checks for other terminals and unsaved buffers.
        // The server can also retain the session according to its configuration.
        let deadline = Instant::now() + Duration::from_secs(2);
        loop {
            match terminal.receive(self, deadline)? {
                LegacyMessage::Detached { disposition } => return Ok(disposition),
                LegacyMessage::CommandResult { request_id, result }
                    if request_id == exit
                        && !matches!(
                            result,
                            LegacyResult::Completed {
                                outcome: LegacyOutcome::Applied
                            }
                        ) =>
                {
                    return Ok(ClientExitDisposition::Retained);
                }
                _ => {}
            }
        }
    }

    pub(super) fn stop_for_replacement(
        &self,
        mut stream: Stream,
        info: &SessionInfo,
        force: bool,
    ) -> Result<()> {
        match self.request_on(
            &mut stream,
            &ClientMessage::StopForReplacement {
                expected_session: info.session_id.clone(),
                expected_instance: info.server_instance.clone(),
                force,
            },
        )? {
            ServerMessage::Exited => Ok(()),
            ServerMessage::Rejected { reason } => bail!("{reason}"),
            _ => bail!("unexpected session replacement response"),
        }
    }

    fn force_stop_legacy_session(
        &self,
        endpoint: &SocketPath,
        info: &SessionInfo,
        process: &dyn ProcessStop,
        version: &VersionInfo,
    ) -> Result<()> {
        let status = self.reconnect_peer(endpoint, process, "confirm replacement")?;
        let current = self.status_on(endpoint, status)?;
        ensure!(
            current.session_id == info.session_id
                && current.server_instance == info.server_instance,
            "session {} changed while awaiting confirmation",
            info.session_id.0
        );
        let mut stop = self.reconnect_peer(endpoint, process, "replace")?;
        self.handshake_as(&mut stop, version)?;
        match self.request_on(&mut stop, &ClientMessage::Stop { force: true })? {
            ServerMessage::Exited => Ok(()),
            ServerMessage::Rejected { reason } => bail!("{reason}"),
            _ => bail!("unexpected management response from {}", endpoint.display()),
        }
    }

    pub(crate) fn connect_or_replace_selected(
        &self,
        target: &SessionTarget,
        config: Option<&Path>,
        confirm: impl FnOnce(&SessionInfo) -> Result<bool, ConnectionError>,
    ) -> Result<SelectedConnection, ConnectionError> {
        let (stream, info, process) = self.connect_selected(target)?;
        let local = VersionInfo::new(self.build_id().map_err(ConnectionError::retryable)?);
        let selected = SelectedConnection {
            stream,
            info,
            process,
            replaced_protocol: None,
        };
        let info = &selected.info;
        let Err(mismatch) = local.check_compatible(&info.version) else {
            return Ok(selected);
        };
        let protocol = info.version.protocol_version;
        let replacement = if info.management.prepare_restart {
            drop(selected.stream);
            let force = info.attached || info.modified;
            if force && !confirm(info)? {
                let label = info.name.as_deref().unwrap_or(&info.id);
                return Err(ConnectionError::non_retryable(anyhow!(
                    "Restart of session {label} cancelled"
                )));
            }
            self.restart_with_restore(
                target.endpoint(),
                selected.process.as_ref(),
                info,
                config,
                force,
            )
            .map_err(ConnectionError::non_retryable)?
        } else {
            let Some(method) = ReplacementMethod::for_session(info, local.build_id) else {
                let label = info.name.as_deref().unwrap_or(&info.id);
                return Err(ConnectionError::from(mismatch).context(format!(
                    "Cannot automatically replace session {label}. Use a matching client to attach or stop it on the server host"
                )));
            };
            self.replace_without_restore(target.endpoint(), selected, &method, config, confirm)?
        };
        let (stream, info, process) =
            self.connect_selected(&SessionTarget::instance(replacement))?;
        self.check_protocol(&info.version)?;
        Ok(SelectedConnection {
            stream,
            info,
            process,
            replaced_protocol: Some(protocol),
        })
    }

    fn replace_without_restore(
        &self,
        endpoint: &SocketPath,
        selected: SelectedConnection,
        method: &ReplacementMethod,
        config: Option<&Path>,
        confirm: impl FnOnce(&SessionInfo) -> Result<bool, ConnectionError>,
    ) -> Result<SessionInfo, ConnectionError> {
        let SelectedConnection {
            stream,
            mut info,
            process,
            ..
        } = selected;
        let process = process.as_ref();
        let protocol = info.version.protocol_version;
        let label = info.name.as_deref().unwrap_or(&info.id).to_owned();
        let workspace = self
            .filesystem
            .canonicalize(Path::new(&info.workspace))
            .context("open server workspace")
            .map_err(ConnectionError::non_retryable)?;
        let protected = info.attached || info.modified;
        let automatic = if protected {
            drop(stream);
            Ok(false)
        } else {
            match method {
                ReplacementMethod::Managed => self
                    .stop_for_replacement(stream, &info, false)
                    .map(|()| true),
                ReplacementMethod::Legacy { exit, version } => match exit {
                    LegacyExit::ExclusiveAttach => self
                        .stop_exclusive_legacy_session(endpoint, stream, &info, process, version)
                        .map(|()| true),
                    LegacyExit::ClientExit => self
                        .quit_legacy_session(stream, &info, version)
                        .map(|disposition| disposition == ClientExitDisposition::Stopping),
                },
            }
        };
        let replacement_error = |error: anyhow::Error| {
            ConnectionError::non_retryable(error.context(format!(
                "Could not replace session {label} using protocol {protocol}"
            )))
        };
        if !matches!(automatic, Ok(true)) {
            if !protected {
                // The attempt may have overlapped another attachment or edit.
                let current = (|| -> Result<SessionInfo> {
                    let status = self.reconnect_peer(endpoint, process, "inspect replacement")?;
                    let current = self.status_on(endpoint, status)?;
                    ensure!(
                        current.session_id == info.session_id
                            && current.server_instance == info.server_instance,
                        "session {} changed before replacement",
                        info.session_id.0
                    );
                    Ok(current)
                })();
                info =
                    current.map_err(|error| replacement_error(automatic.err().unwrap_or(error)))?;
            }
            if !confirm(&info)? {
                return Err(ConnectionError::non_retryable(anyhow!(
                    "Restart of session {label} cancelled"
                )));
            }
            match method {
                ReplacementMethod::Managed => {
                    let stream = self
                        .reconnect_peer(endpoint, process, "replace")
                        .map_err(replacement_error)?;
                    self.stop_for_replacement(stream, &info, true)
                        .map_err(replacement_error)?;
                }
                ReplacementMethod::Legacy { version, .. } => {
                    self.force_stop_legacy_session(endpoint, &info, process, version)
                        .map_err(replacement_error)?;
                }
            }
        }
        self.wait_for_stop(process).map_err(replacement_error)?;
        self.start_named(&workspace, endpoint, config, &[], info.name.as_deref())
            .with_context(|| format!("Session {label} stopped. Could not start its replacement"))
            .map_err(ConnectionError::non_retryable)
    }
}
