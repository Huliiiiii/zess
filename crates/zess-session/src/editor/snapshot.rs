use super::*;
use zess_protocol::{
    CommandAction, CommandOutcome, CommandTarget,
    editor_events::{EditorEvent, EventSource},
};

enum TargetedCommand<'a> {
    Registered(
        &'a str,
        &'a Value,
        Option<&'a zess_protocol::document::ScriptDocument>,
    ),
    Request(&'a HostRequest),
}

fn session_handles_command_request(request: &HostRequest) -> bool {
    match request {
        HostRequest::BufferEvent { .. } | HostRequest::Message { .. } | HostRequest::Session(_) => {
            true
        }
        HostRequest::Action { name, .. } => name == "git",
        _ => false,
    }
}

impl Session {
    pub fn cancel_clipboard_operations(&mut self, reason: &str) {
        self.cancel_clipboard_read(reason);
    }

    pub(super) fn complete_operations(
        &mut self,
        completions: Vec<zess_plugin::OperationCompletion>,
    ) {
        for completion in completions {
            let outcome = match completion.result {
                zess_plugin::OperationResult::Completed
                | zess_plugin::OperationResult::DocumentOpened => CommandOutcome::Applied,
                zess_plugin::OperationResult::GitUpdated { scan } => {
                    CommandOutcome::GitUpdated { scan }
                }
                zess_plugin::OperationResult::Yanked { values, register } => {
                    CommandOutcome::Yanked { values, register }
                }
                zess_plugin::OperationResult::Failed { error } => CommandOutcome::Failed { error },
                zess_plugin::OperationResult::Cancelled => CommandOutcome::Failed {
                    error: zess_error::ErrorReport::message("operation cancelled"),
                },
            };
            self.finish_operation(completion.operation_id, outcome);
        }
    }

    pub(super) fn fail_completed_operations(
        &mut self,
        completions: Vec<zess_plugin::OperationCompletion>,
        error: &anyhow::Error,
    ) {
        for completion in completions {
            self.finish_operation(
                completion.operation_id,
                CommandOutcome::Failed {
                    error: zess_error::ErrorReport::capture(error),
                },
            );
        }
    }

    pub(super) fn finish_operation(&mut self, operation_id: String, outcome: CommandOutcome) {
        self.client_state.pending_operations.remove(&operation_id);
        if self.client_state.current_operation.as_deref() == Some(operation_id.as_str()) {
            self.client_state.operation_outcome = Some(outcome);
        } else {
            self.client_state
                .operation_completions
                .push((operation_id, outcome));
        }
    }

    pub fn begin_operation(
        &mut self,
        operation_id: &str,
        action: &CommandAction,
    ) -> Option<CommandOutcome> {
        self.begin_client_operation(operation_id, action, self.on_client_exit())
    }

    pub(crate) fn begin_client_operation(
        &mut self,
        operation_id: &str,
        action: &CommandAction,
        exit_policy: zess_plugin::OnClientExit,
    ) -> Option<CommandOutcome> {
        self.client_state.current_operation = Some(operation_id.to_owned());
        self.client_state.operation_outcome = None;
        if !matches!(
            action,
            CommandAction::Invoke { .. }
                | CommandAction::Request { .. }
                | CommandAction::StopSession { .. }
                | CommandAction::SetTheme { .. }
                | CommandAction::Observe { .. }
        ) {
            self.cancel_clipboard_read("clipboard read cancelled by a later command");
        }
        let outcome = self.operation(action, exit_policy);
        self.client_state.current_operation = None;
        if self.client_state.pending_operations.contains(operation_id) {
            None
        } else {
            Some(
                if matches!(
                    outcome,
                    CommandOutcome::Applied | CommandOutcome::Message { .. }
                ) {
                    self.client_state
                        .operation_outcome
                        .take()
                        .unwrap_or(outcome)
                } else {
                    outcome
                },
            )
        }
    }

    pub fn take_operation_completions(&mut self) -> Vec<(String, CommandOutcome)> {
        std::mem::take(&mut self.client_state.operation_completions)
    }

    fn validate_command_target(&self, target: &CommandTarget) -> Result<()> {
        match target {
            CommandTarget::View { view_id, buffer_id } => anyhow::ensure!(
                self.client_state
                    .views
                    .get(view_id)
                    .is_some_and(|view| view.location.buffer == *buffer_id),
                "command target no longer displays buffer {buffer_id}"
            ),
            CommandTarget::Page {
                subscription_id, ..
            } => anyhow::ensure!(
                self.has_page_subscription(*subscription_id),
                "page subscription no longer exists"
            ),
            CommandTarget::Document { buffer_id } => anyhow::ensure!(
                self.document_visible_to_client(*buffer_id) && self.document(*buffer_id).is_some(),
                "document {buffer_id} is no longer available"
            ),
        }
        Ok(())
    }

    fn cancel_view_clipboard_read(&mut self, view_id: ViewId) {
        if self
            .client_state
            .clipboard_read
            .as_ref()
            .is_some_and(|read| read.view == view_id)
        {
            self.cancel_clipboard_read("clipboard read cancelled by a later command");
        }
    }

    fn validate_command_buffer(&self, target: &CommandTarget, name: &str) -> Result<()> {
        let scripts = self
            .scripts
            .as_ref()
            .context("plugin runtime unavailable")?;
        let buffer_kind = match target {
            CommandTarget::View { view_id, .. } => self.command_buffer_kind(*view_id),
            CommandTarget::Page {
                subscription_id, ..
            } => self.page_buffer_kind(*subscription_id),
            CommandTarget::Document { .. } => None,
        };
        scripts.with_commands(|catalog| {
            let command = catalog
                .resolve(name)
                .with_context(|| format!("unknown command: {name}"))?;
            command.require_buffer(buffer_kind, name)
        })
    }

    fn target_command(
        &mut self,
        target: &CommandTarget,
        invocation: &TargetedCommand<'_>,
    ) -> Result<CommandOutcome> {
        self.validate_command_target(target)?;
        if let TargetedCommand::Registered(name, ..) = invocation {
            self.validate_command_buffer(target, name)?;
        }
        let request = match invocation {
            TargetedCommand::Request(request) => (*request).clone(),
            TargetedCommand::Registered(name, argument, document) => {
                match self.resolve_command(name, argument, Some((target, *document)))? {
                    CommandOutput::Native { name, argument } => {
                        HostRequest::Action { name, argument }
                    }
                    CommandOutput::Request(request) => {
                        if !session_handles_command_request(&request) {
                            return Ok(CommandOutcome::ClientRequest { request });
                        }
                        request
                    }
                    CommandOutput::Value(value) if value.is_null() => {
                        return Ok(CommandOutcome::Applied);
                    }
                    CommandOutput::Value(value) => {
                        return Ok(CommandOutcome::Message {
                            message: value.to_string(),
                        });
                    }
                }
            }
        };
        if matches!(invocation, TargetedCommand::Registered(..))
            && let HostRequest::Action { name, .. } = &request
            && matches!(
                name.as_str(),
                zess_protocol::CODE_ACTION_COMMAND
                    | zess_protocol::FORMAT_COMMAND
                    | zess_protocol::TOGGLE_INLAY_HINTS_COMMAND
            )
        {
            return Ok(CommandOutcome::ClientRequest { request });
        }
        if let HostRequest::Session(request) = request {
            self.session_request(request)?;
            return Ok(CommandOutcome::Applied);
        }
        if let HostRequest::OpenSource(lines) = request {
            return self.start_source_jump(lines);
        }
        if let HostRequest::Message { text } = request {
            return Ok(CommandOutcome::Message { message: text });
        }
        if !matches!(target, CommandTarget::View { .. })
            && let HostRequest::Action { name, argument } = &request
            && let action @ NativeAction::Editor(
                commands::EditorCommand::Open
                | commands::EditorCommand::New
                | commands::EditorCommand::Exit
                | commands::EditorCommand::ConfigReload
                | commands::EditorCommand::Buffers
                | commands::EditorCommand::Git
                | commands::EditorCommand::Theme,
            ) = NativeAction::resolve(name)?
        {
            let previous = std::mem::take(&mut self.client_state.status);
            let result = self.native_command(self.first_layout_view(), action, argument);
            let status = std::mem::replace(&mut self.client_state.status, previous);
            result?;
            return Ok(CommandOutcome::from_status(status));
        }
        match target {
            CommandTarget::View { view_id, .. } => {
                let view_id = *view_id;
                self.cancel_view_clipboard_read(view_id);
                let previous = std::mem::take(&mut self.client_state.status);
                let result =
                    self.execute_view_command(view_id, Ok(CommandOutput::Request(request)));
                let status = std::mem::replace(&mut self.client_state.status, previous);
                result?;
                Ok(CommandOutcome::from_status(status))
            }
            CommandTarget::Page {
                subscription_id,
                input,
            } => {
                if let HostRequest::Action { name, .. } = &request
                    && !matches!(
                        NativeAction::resolve(name)?,
                        NativeAction::Editor(
                            commands::EditorCommand::Write | commands::EditorCommand::WriteQuit
                        )
                    )
                {
                    bail!("command {name} requires an editor view");
                }
                self.page_request(*subscription_id, input, request)?;
                Ok(CommandOutcome::Applied)
            }
            CommandTarget::Document { buffer_id } => self.document_command(*buffer_id, request),
        }
    }

    fn document_command(
        &mut self,
        buffer_id: BufferId,
        request: HostRequest,
    ) -> Result<CommandOutcome> {
        let HostRequest::Action { name, argument } = &request else {
            return match request {
                request @ (HostRequest::OpenFile { .. }
                | HostRequest::OpenWorktreeSource { .. }
                | HostRequest::OpenSnapshot { .. }
                | HostRequest::FileLayer { .. }) => {
                    self.request(self.first_layout_view(), request)?;
                    Ok(CommandOutcome::Applied)
                }
                _ => bail!("request needs a workspace view"),
            };
        };
        let native = NativeAction::resolve(name)?;
        let argument = argument
            .get("argument")
            .and_then(Value::as_str)
            .unwrap_or("")
            .trim();
        match native {
            NativeAction::Editor(commands::EditorCommand::SetLanguage) if argument.is_empty() => {
                Ok(CommandOutcome::Message {
                    message: self
                        .document(buffer_id)
                        .unwrap()
                        .language_id()
                        .unwrap_or("text")
                        .into(),
                })
            }
            NativeAction::Editor(commands::EditorCommand::SetLanguage) => {
                self.set_document_language(buffer_id, argument)?;
                Ok(CommandOutcome::Applied)
            }
            NativeAction::Editor(commands::EditorCommand::Write) => {
                anyhow::ensure!(
                    !self.drafts.contains(buffer_id),
                    "saving a draft requires its document version"
                );
                let version = self.document(buffer_id).unwrap().document_version();
                let version = self.save_document(
                    buffer_id,
                    version,
                    (!argument.is_empty()).then_some(argument),
                )?;
                Ok(CommandOutcome::Saved { buffer_id, version })
            }
            NativeAction::Editor(
                commands::EditorCommand::Quit | commands::EditorCommand::QuitForce,
            ) => {
                self.request_workspace_close(
                    buffer_id,
                    matches!(
                        native,
                        NativeAction::Editor(commands::EditorCommand::QuitForce)
                    ),
                )?;
                Ok(CommandOutcome::Applied)
            }
            _ => bail!("command {name} requires a view"),
        }
    }

    fn target_session_command(
        &mut self,
        target: &CommandTarget,
        execute: impl FnOnce(&mut Self) -> Result<()>,
    ) -> Result<CommandOutcome> {
        self.validate_command_target(target)?;
        let previous = std::mem::take(&mut self.client_state.status);
        let result = match target {
            CommandTarget::View { view_id, .. } => {
                let view_id = *view_id;
                self.cancel_view_clipboard_read(view_id);
                self.with_view_command(view_id, |session| {
                    session.cancel_text_command(view_id);
                    execute(session)?;
                    Ok(false)
                })
            }
            CommandTarget::Document { .. } | CommandTarget::Page { .. } => execute(self),
        };
        let status = std::mem::replace(&mut self.client_state.status, previous);
        result?;
        Ok(CommandOutcome::from_status(status))
    }

    fn observe(&mut self, source: &EventSource, event: &EditorEvent) -> Result<CommandOutcome> {
        let name = match event {
            EditorEvent::Input { .. } => "input",
            EditorEvent::SelectionChanged { .. } => "selection-changed",
        };
        let Some(runtime) = &self.scripts else {
            return Ok(CommandOutcome::Applied);
        };
        if !runtime.has_event(name) {
            return Ok(CommandOutcome::Applied);
        }
        let (view, buffer, slot) = match source {
            EventSource::View { view_id, buffer_id } => (*view_id, *buffer_id, None),
            EventSource::Page {
                subscription_id,
                slot_id,
            } => {
                let Some((view, buffer)) = self.page_event_source(*subscription_id) else {
                    return Ok(CommandOutcome::Applied);
                };
                (view, buffer, slot_id.as_ref())
            }
        };
        let mut argument = match event {
            EditorEvent::Input { key } => json!({"key": key}),
            EditorEvent::SelectionChanged { selection } => serde_json::to_value(selection)?,
        };
        argument["view_id"] = view.into();
        argument["buffer_id"] = buffer.into();
        if let Some(slot) = slot {
            argument["slot_id"] = json!(slot);
        }
        let effect = self
            .scripts
            .as_mut()
            .unwrap()
            .event_effect(name, &argument)?
            .filter(|request| !self.blocks_script_confirmation(request));
        Ok(match effect {
            Some(HostRequest::Message { text }) => CommandOutcome::Message { message: text },
            Some(HostRequest::Session(request)) => {
                self.session_request(request)?;
                CommandOutcome::Applied
            }
            Some(request) => CommandOutcome::ClientRequest { request },
            None => CommandOutcome::Applied,
        })
    }

    #[expect(
        clippy::too_many_lines,
        reason = "The protocol dispatch keeps each action beside its target and maps the result to the outcome recorded for that operation."
    )]
    fn operation(
        &mut self,
        action: &CommandAction,
        exit_policy: zess_plugin::OnClientExit,
    ) -> CommandOutcome {
        let result = match action {
            CommandAction::PublishReview { drafts } => self
                .publish_review(drafts)
                .map(|()| CommandOutcome::Applied),
            CommandAction::OpenReviewSource { thread } => self.start_review_jump(*thread),
            CommandAction::Observe { source, event } => self.observe(source, event),
            CommandAction::ClosePageDocument { buffer_id, force } => self
                .finish_file_layer(*buffer_id, *force)
                .map(|()| CommandOutcome::PageDocumentClosed {
                    buffer_id: *buffer_id,
                }),
            CommandAction::DiscardDocument { buffer_id } => self.discard_document(*buffer_id),
            CommandAction::SavePage { model } => {
                self.save_page(*model).map(|()| CommandOutcome::Applied)
            }
            CommandAction::ApplyPagePatch {
                subscription_id,
                request,
            } => self
                .apply_page_patch(*subscription_id, request)
                .map(|()| CommandOutcome::Applied),
            CommandAction::ApplyProjectChanges {
                subscription_id,
                changes,
            } => self
                .apply_project_changes(*subscription_id, changes)
                .map(|()| CommandOutcome::Applied),
            CommandAction::StageWorktreeDeletion {
                subscription_id,
                path,
                index,
                selection,
            } => self
                .apply_project_changes(
                    *subscription_id,
                    &[zess_protocol::resource::ProjectChange::StageDeletion {
                        path: path.clone(),
                        index: index.clone(),
                        selection: selection.clone(),
                    }],
                )
                .map(|()| CommandOutcome::Applied),
            CommandAction::RestoreWorktreeDeletion {
                subscription_id,
                path,
                index,
                selection,
            } => self
                .restore_worktree_deletion(*subscription_id, path, index.clone(), selection.clone())
                .map(|()| CommandOutcome::Applied),
            CommandAction::PagePrompt {
                subscription_id,
                input,
                purpose,
                confirmation,
                text,
                cancelled,
            } => self
                .submit_page_prompt(
                    *subscription_id,
                    input,
                    purpose,
                    confirmation.as_deref(),
                    text,
                    *cancelled,
                )
                .map(|()| CommandOutcome::Applied),
            CommandAction::AcknowledgeClientAction { action_id } => (|| {
                let index = self
                    .client_state
                    .client_actions
                    .iter()
                    .position(|action| {
                        action.id == *action_id
                            && !matches!(action.kind, zess_protocol::ClientActionKind::Close { .. })
                    })
                    .context("workspace action is no longer pending")?;
                let action = self.client_state.client_actions.remove(index);
                self.client_state.client_workspace.apply(&action.kind);
                Ok(CommandOutcome::Applied)
            })(),
            CommandAction::CloseBuffer {
                action_id,
                buffer_id,
                replacement,
                force,
            } => self
                .close_client_buffer(*action_id, *buffer_id, *replacement, *force)
                .map(|replacement| CommandOutcome::BufferClosed {
                    buffer_id: *buffer_id,
                    replacement,
                }),
            CommandAction::ClientExit {
                action_id,
                buffer_id,
            } => self
                .client_exit(*action_id, *buffer_id, exit_policy)
                .map(|()| CommandOutcome::Applied),
            CommandAction::ForceClientExit { buffers, models } => self
                .force_client_exit(buffers, models)
                .map(|()| CommandOutcome::Applied),
            CommandAction::StopSession { target } => {
                self.target_session_command(target, |session| session.request_stop(false))
            }
            CommandAction::SetTheme { target, name } => {
                self.target_session_command(target, |session| session.set_theme(name))
            }
            CommandAction::Invoke {
                target,
                name,
                argument,
                document,
            } => self.target_command(
                target,
                &TargetedCommand::Registered(name, argument, document.as_ref()),
            ),
            CommandAction::Request { target, request } => {
                self.target_command(target, &TargetedCommand::Request(request))
            }
            CommandAction::OpenDocument { path } => self
                .open_workspace_document(path.as_deref().map(Path::new))
                .map(|buffer_id| CommandOutcome::DocumentOpened { buffer_id }),
            CommandAction::OpenComparisonSource {
                source_buffer_id,
                path,
                line,
            } => self
                .open_comparison_source(*source_buffer_id, path, *line)
                .map(
                    |(buffer_id, position, version)| CommandOutcome::DocumentLocationOpened {
                        buffer_id,
                        position: Some(position),
                        version,
                    },
                ),
            CommandAction::OpenFileReferences {
                source_path,
                references,
            } => self
                .open_file_references(source_path.as_deref().map(Path::new), references)
                .map(
                    |(buffer_id, position, version)| CommandOutcome::DocumentLocationOpened {
                        buffer_id,
                        position,
                        version,
                    },
                ),
            CommandAction::ProjectHistory {
                transaction,
                direction,
            } => self.apply_project_history(*transaction, *direction),
            CommandAction::ApplyCodeAction { menu, index } => self.apply_code_action(*menu, *index),
            CommandAction::FormatDocument { buffer_id, version } => {
                self.format_document(*buffer_id, *version)
            }
            CommandAction::GotoDefinition {
                buffer_id,
                row,
                column,
            } => self.request_client_navigation(
                lsp::NavigationQuery::Definition,
                *buffer_id,
                (*row, *column),
            ),
            CommandAction::GotoReferences {
                buffer_id,
                row,
                column,
            } => self.request_client_navigation(
                lsp::NavigationQuery::References,
                *buffer_id,
                (*row, *column),
            ),
            CommandAction::DiscardScratch {
                buffer_id,
                replacement,
            } => self.discard_scratch(*buffer_id, *replacement).map(|()| {
                CommandOutcome::ScratchDiscarded {
                    buffer_id: *buffer_id,
                    replacement: *replacement,
                }
            }),
            CommandAction::ReloadDocument {
                buffer_id,
                path,
                version,
            } => self
                .reload_document(*buffer_id, Path::new(path), *version)
                .map(|(version, status)| CommandOutcome::DocumentReloaded {
                    buffer_id: *buffer_id,
                    version,
                    status,
                }),
        };
        match result {
            Ok(outcome) => outcome,
            Err(error) => CommandOutcome::Failed {
                error: zess_error::ErrorReport::capture(&error),
            },
        }
    }
}
