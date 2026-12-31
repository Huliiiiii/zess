use std::{
    collections::{HashMap, VecDeque},
    ops::Range,
    path::{Path, PathBuf},
    sync::{Arc, mpsc::TryRecvError},
    time::{Duration, Instant},
};

use anyhow::{Context, Result, bail};
use helix_core::{Rope, line_ending::line_end_char_index};
use helix_lsp_types::{
    CodeActionProviderCapability, Diagnostic, GotoDefinitionResponse, Location, OneOf, Position,
    PositionEncodingKind, PublishDiagnosticsParams, ServerCapabilities, TextDocumentSyncCapability,
    TextDocumentSyncKind, TextDocumentSyncSaveOptions, Url,
};
use serde_json::{Value, json};
use zess_platform::{ProcessRunner, ProcessSpec};
use zess_protocol::resource::{PositionEncoding, ReferenceLocation};
use zess_text::TextBuffer;

use super::{
    Feature, PendingRequest, Request, Response, ServerInstance,
    transport::{DocumentText, Event, Transport},
};

#[derive(Clone, Copy)]
pub(super) struct Encoding(pub(super) PositionEncoding);

impl Encoding {
    pub(super) const UTF16: Self = Self(PositionEncoding::Utf16);

    fn negotiated(capabilities: &ServerCapabilities) -> Self {
        match &capabilities.position_encoding {
            Some(encoding) if *encoding == PositionEncodingKind::UTF8 => {
                Self(PositionEncoding::Utf8)
            }
            Some(encoding) if *encoding == PositionEncodingKind::UTF32 => {
                Self(PositionEncoding::Utf32)
            }
            _ => Self::UTF16,
        }
    }

    const fn width(self, character: char) -> usize {
        match self.0 {
            PositionEncoding::Utf8 => character.len_utf8(),
            PositionEncoding::Utf16 => character.len_utf16(),
            PositionEncoding::Utf32 => 1,
        }
    }

    pub(super) fn position(self, rope: &Rope, row: usize, column: usize) -> Result<Position> {
        anyhow::ensure!(row < rope.len_lines(), "source line no longer exists");
        let line = rope.line(row);
        anyhow::ensure!(column <= line.len_chars(), "source column no longer exists");
        let character = line
            .chars()
            .take(column)
            .map(|ch| self.width(ch))
            .sum::<usize>();
        Ok(Position::new(row.try_into()?, character.try_into()?))
    }

    pub(super) fn at(self, rope: &Rope, offset: usize) -> Result<Position> {
        anyhow::ensure!(
            offset <= rope.len_chars(),
            "source position no longer exists"
        );
        let row = rope.char_to_line(offset);
        let end = line_end_char_index(&rope.slice(..), row);
        self.position(rope, row, offset.min(end) - rope.line_to_char(row))
    }

    pub(super) fn strict_offset(self, rope: &Rope, position: Position) -> Option<usize> {
        let row = position.line as usize;
        if row >= rope.len_lines() {
            return None;
        }
        let start = rope.line_to_char(row);
        let end = line_end_char_index(&rope.slice(..), row);
        let mut units = position.character as usize;
        for (index, character) in rope.slice(start..end).chars().enumerate() {
            if units == 0 {
                return Some(start + index);
            }
            units = units.checked_sub(self.width(character))?;
        }
        (units == 0).then_some(end)
    }

    pub(super) fn offset(self, rope: &Rope, position: Position) -> Option<usize> {
        let row = position.line as usize;
        let slice = rope.slice(..);
        if row >= slice.len_lines() {
            return None;
        }
        let start = slice.line_to_char(row);
        let end = line_end_char_index(&slice, row);
        let mut units = position.character as usize;
        for (index, character) in slice.slice(start..end).chars().enumerate() {
            if units == 0 {
                return Some(start + index);
            }
            units = units.saturating_sub(self.width(character));
        }
        Some(end)
    }
}

struct OpenDocument {
    version: u64,
    synchronized: bool,
    text: Rope,
    diagnostics: Vec<(Range<usize>, Diagnostic)>,
    refresh_actions: bool,
}

#[expect(
    clippy::large_enum_variant,
    reason = "Each server has one phase. The ready phase stores its negotiated capabilities inline until shutdown starts."
)]
enum Phase {
    Initializing(Instant),
    Ready(ServerCapabilities),
    ShuttingDown(Instant),
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) struct CommandId(u64);

// applyEdit carries no parent request ID. A cancelled command still owns the
// connection's command slot until its final response, but cannot edit anything.
#[derive(Default)]
enum CommandState {
    #[default]
    Idle,
    Executing(RunningCommand),
    Cancelling(CommandId),
}

struct RunningCommand {
    id: CommandId,
    owner: Option<String>,
    operation: String,
    deadline: Instant,
    edits: VecDeque<EditRequest>,
}

impl RunningCommand {
    fn response(self, result: Result<Value>, encoding: Encoding) -> Response {
        Response {
            pending: PendingRequest {
                owner: self.owner,
                target: Request::Execute(self.operation),
            },
            result,
            encoding,
        }
    }
}

enum EditRequest {
    Queued { id: Value, edit: Value },
    Preparing { id: Value },
}

impl EditRequest {
    const fn id(&self) -> &Value {
        match self {
            Self::Queued { id, .. } | Self::Preparing { id } => id,
        }
    }
}

pub(super) struct Server {
    transport: Transport,
    phase: Phase,
    root: PathBuf,
    settings: Option<Value>,
    timeout: Duration,
    documents: HashMap<Url, OpenDocument>,
    diagnostics_changed: bool,
    requests: HashMap<u64, (PendingRequest, Instant)>,
    command: CommandState,
    pub(super) instance: ServerInstance,
    pub(super) refresh_hints: bool,
    next_id: u64,
}

impl Server {
    pub(super) fn start(
        runner: Arc<dyn ProcessRunner>,
        root: &Path,
        config: &helix_core::syntax::config::LanguageServerConfiguration,
        instance: ServerInstance,
    ) -> Result<Self> {
        let uri = Url::from_file_path(root)
            .ok()
            .context("invalid language server workspace URI")?;
        let mut spec = ProcessSpec::new(&config.command);
        spec.args(&config.args).current_dir(root);
        for (key, value) in &config.environment {
            spec.env(key, value);
        }
        let transport = Transport::start(runner, spec)?;
        transport.send(
            json!({
                "jsonrpc": "2.0", "id": 0, "method": "initialize",
                "params": {
                    "processId": std::process::id(),
                    "rootPath": root.to_str(),
                    "rootUri": uri,
                    "workspaceFolders": [{
                        "uri": uri,
                        "name": root.file_name().unwrap_or(root.as_os_str()).to_string_lossy(),
                    }],
                    "initializationOptions": config.config,
                    "capabilities": {
                        "general": { "positionEncodings": ["utf-8", "utf-16", "utf-32"] },
                        "textDocument": {
                            "definition": { "linkSupport": true },
                            "references": {},
                            "formatting": {},
                            "publishDiagnostics": { "versionSupport": true, "dataSupport": true },
                            "codeAction": {
                                "codeActionLiteralSupport": { "codeActionKind": { "valueSet": [
                                    "", "quickfix", "refactor", "refactor.extract", "refactor.inline",
                                    "refactor.rewrite", "source", "source.organizeImports", "source.fixAll"
                                ] } },
                                "isPreferredSupport": true, "disabledSupport": true, "dataSupport": true,
                                "resolveSupport": { "properties": ["edit", "command"] }
                            },
                            "inlayHint": {},
                        },
                        "workspace": {
                            "configuration": true, "workspaceFolders": true, "applyEdit": true,
                            "workspaceEdit": { "documentChanges": true, "failureHandling": "transactional" },
                            "executeCommand": { "dynamicRegistration": false },
                            "inlayHint": { "refreshSupport": true }
                        },
                    },
                },
            }),
            None,
        )?;
        let timeout = Duration::from_secs(config.timeout);
        Ok(Self {
            transport,
            phase: Phase::Initializing(Instant::now() + timeout),
            root: root.to_owned(),
            settings: config.config.clone(),
            timeout,
            documents: HashMap::new(),
            diagnostics_changed: false,
            requests: HashMap::new(),
            command: CommandState::Idle,
            next_id: 2,
            instance,
            refresh_hints: false,
        })
    }

    fn notify(&self, method: &str, params: &Value, text: Option<DocumentText>) -> Result<()> {
        self.transport.send(
            json!({
                "jsonrpc": "2.0", "method": method, "params": params,
            }),
            text,
        )
    }

    const fn capabilities(&self) -> Option<&ServerCapabilities> {
        match &self.phase {
            Phase::Ready(capabilities) => Some(capabilities),
            Phase::Initializing(_) | Phase::ShuttingDown(_) => None,
        }
    }

    pub(super) fn encoding(&self) -> Encoding {
        Encoding::negotiated(
            self.capabilities()
                .expect("only initialized servers handle document requests"),
        )
    }

    pub(super) fn supports(&self, feature: Feature) -> bool {
        self.capabilities().is_some_and(|caps| match feature {
            Feature::GotoDefinition => matches!(
                caps.definition_provider,
                Some(OneOf::Left(true) | OneOf::Right(_))
            ),
            Feature::GotoReference => matches!(
                caps.references_provider,
                Some(OneOf::Left(true) | OneOf::Right(_))
            ),
            Feature::Format => matches!(
                caps.document_formatting_provider,
                Some(OneOf::Left(true) | OneOf::Right(_))
            ),
            Feature::CodeAction => matches!(
                caps.code_action_provider,
                Some(
                    CodeActionProviderCapability::Simple(true)
                        | CodeActionProviderCapability::Options(_)
                )
            ),
            Feature::InlayHints => matches!(
                caps.inlay_hint_provider,
                Some(OneOf::Left(true) | OneOf::Right(_))
            ),
            Feature::Diagnostics => true,
            _ => false,
        })
    }

    pub(super) fn can_resolve(&self) -> bool {
        matches!(self.capabilities().and_then(|caps| caps.code_action_provider.as_ref()),
            Some(CodeActionProviderCapability::Options(options)) if options.resolve_provider == Some(true))
    }

    pub(super) fn validate_command(&self, name: &str) -> Result<()> {
        anyhow::ensure!(
            self.capabilities()
                .and_then(|caps| caps.execute_command_provider.as_ref())
                .is_some_and(|provider| provider.commands.iter().any(|command| command == name)),
            "the language server does not support command {name}"
        );
        anyhow::ensure!(
            matches!(self.command, CommandState::Idle),
            "the language server is already executing a command"
        );
        Ok(())
    }

    fn open_close(&self) -> bool {
        match self
            .capabilities()
            .and_then(|caps| caps.text_document_sync.as_ref())
        {
            Some(TextDocumentSyncCapability::Kind(kind)) => *kind != TextDocumentSyncKind::NONE,
            Some(TextDocumentSyncCapability::Options(options)) => options.open_close == Some(true),
            None => false,
        }
    }

    pub(super) fn synchronized(&self, uri: &Url, version: u64) -> bool {
        self.documents
            .get(uri)
            .is_some_and(|document| document.synchronized && document.version == version)
    }

    pub(super) fn sync(&mut self, uri: &Url, language: &str, text: &TextBuffer) -> Result<()> {
        let Some(capabilities) = self.capabilities() else {
            return Ok(());
        };
        let version = text.document_version();
        let synchronized = if let Some(previous) = self.documents.get(uri) {
            if previous.version == version {
                return Ok(());
            }
            let change = match capabilities.text_document_sync.as_ref() {
                Some(TextDocumentSyncCapability::Kind(kind)) => Some(*kind),
                Some(TextDocumentSyncCapability::Options(options)) => options.change,
                None => None,
            };
            let contents = match change {
                Some(TextDocumentSyncKind::FULL) => Some(json!({})),
                Some(TextDocumentSyncKind::INCREMENTAL) => {
                    let old = &previous.text;
                    let row = old.len_lines() - 1;
                    let end = Encoding::negotiated(capabilities).position(
                        old,
                        row,
                        old.line(row).len_chars(),
                    )?;
                    Some(json!({
                        "range": { "start": Position::new(0, 0), "end": end },
                    }))
                }
                _ => None,
            };
            let Some(contents) = contents else {
                return Ok(());
            };
            self.notify(
                "textDocument/didChange",
                &json!({
                    "textDocument": { "uri": uri, "version": version },
                    "contentChanges": [contents],
                }),
                Some(DocumentText::Change(text.rope().clone())),
            )?;
            self.diagnostics_changed |= !previous.diagnostics.is_empty();
            previous.synchronized || change == Some(TextDocumentSyncKind::FULL)
        } else if self.open_close() {
            self.notify(
                "textDocument/didOpen",
                &json!({
                    "textDocument": {
                        "uri": uri, "languageId": language, "version": version,
                    },
                }),
                Some(DocumentText::Open(text.rope().clone())),
            )?;
            true
        } else {
            false
        };
        self.documents.insert(
            uri.clone(),
            OpenDocument {
                version,
                synchronized,
                text: text.rope().clone(),
                diagnostics: Vec::new(),
                refresh_actions: false,
            },
        );
        Ok(())
    }

    pub(super) fn save(&self, uri: &Url, text: &TextBuffer) -> Result<()> {
        let Some(TextDocumentSyncCapability::Options(options)) = self
            .capabilities()
            .and_then(|caps| caps.text_document_sync.as_ref())
        else {
            return Ok(());
        };
        let include_text = match &options.save {
            Some(TextDocumentSyncSaveOptions::Supported(true)) => false,
            Some(TextDocumentSyncSaveOptions::SaveOptions(options)) => {
                options.include_text == Some(true)
            }
            _ => return Ok(()),
        };
        self.notify(
            "textDocument/didSave",
            &json!({ "textDocument": { "uri": uri } }),
            include_text.then(|| DocumentText::Save(text.rope().clone())),
        )
    }

    pub(super) fn close(&mut self, uri: &Url) {
        if let Some(document) = self.documents.remove(uri) {
            self.diagnostics_changed |= !document.diagnostics.is_empty();
            if self.open_close() {
                let _ = self.notify(
                    "textDocument/didClose",
                    &json!({ "textDocument": { "uri": uri } }),
                    None,
                );
            }
        }
    }

    fn send_request(&mut self, method: &str, params: Value) -> Result<u64> {
        let id = self.next_id;
        self.next_id += 1;
        let mut request = json!({"jsonrpc":"2.0", "id":id, "method":method});
        request["params"] = params;
        self.transport.send(request, None)?;
        Ok(id)
    }

    pub(super) fn request(
        &mut self,
        method: &str,
        params: Value,
        pending: PendingRequest,
    ) -> Result<()> {
        let id = self.send_request(method, params)?;
        let timeout = if matches!(pending.target, Request::SymbolName(..)) {
            self.timeout.min(Duration::from_millis(750))
        } else {
            self.timeout
        };
        self.requests
            .insert(id, (pending, Instant::now() + timeout));
        Ok(())
    }

    pub(super) fn cancel(&mut self, matches: impl Fn(&PendingRequest) -> bool) {
        let ids = self
            .requests
            .iter()
            .filter_map(|(&id, (pending, _))| matches(pending).then_some(id))
            .collect::<Vec<_>>();
        for id in ids {
            self.cancel_request(id);
        }
    }

    fn cancel_request(&mut self, id: u64) -> PendingRequest {
        let (pending, _) = self
            .requests
            .remove(&id)
            .expect("only outstanding requests can be cancelled");
        let _ = self.notify("$/cancelRequest", &json!({"id":id}), None);
        pending
    }

    pub(super) fn execute(
        &mut self,
        owner: Option<String>,
        operation: &str,
        command: &helix_lsp_types::Command,
    ) -> Result<CommandId> {
        self.validate_command(&command.command)?;
        let id = CommandId(self.send_request(
            "workspace/executeCommand",
            json!({
                "command": command.command,
                "arguments": command.arguments.as_deref().unwrap_or_default(),
            }),
        )?);
        self.command = CommandState::Executing(RunningCommand {
            id,
            owner,
            operation: operation.to_owned(),
            deadline: Instant::now() + self.timeout,
            edits: VecDeque::new(),
        });
        Ok(id)
    }

    fn queue_edit(&mut self, id: &Value, edit: &Value) -> Result<()> {
        let CommandState::Executing(command) = &mut self.command else {
            return self.edit_reply(id, Some("No selected code action is executing"));
        };
        command.edits.push_back(EditRequest::Queued {
            id: id.clone(),
            edit: edit.clone(),
        });
        Ok(())
    }

    pub(super) fn take_edit(&mut self, command_id: CommandId) -> Option<Value> {
        let CommandState::Executing(command) = &mut self.command else {
            return None;
        };
        if command.id != command_id {
            return None;
        }
        let request = command.edits.front_mut()?;
        let EditRequest::Queued { id, edit } = request else {
            return None;
        };
        let edit = edit.take();
        *request = EditRequest::Preparing { id: id.take() };
        Some(edit)
    }

    pub(super) fn edit_applied(&mut self, command_id: CommandId) -> Result<()> {
        let CommandState::Executing(command) = &mut self.command else {
            bail!("the language server command ended before its edit completed");
        };
        anyhow::ensure!(
            command.id == command_id,
            "the executing language server command changed"
        );
        let Some(EditRequest::Preparing { id }) = command.edits.pop_front() else {
            unreachable!("only a prepared workspace edit can be applied")
        };
        self.edit_reply(&id, None)
    }

    pub(super) fn cancel_command(&mut self, id: CommandId, reason: &str) {
        self.cancel_execution(id, reason);
    }

    fn cancel_execution(&mut self, id: CommandId, reason: &str) -> Option<RunningCommand> {
        if !matches!(&self.command, CommandState::Executing(command) if command.id == id) {
            return None;
        }
        let CommandState::Executing(command) =
            std::mem::replace(&mut self.command, CommandState::Cancelling(id))
        else {
            unreachable!()
        };
        for edit in &command.edits {
            let _ = self.edit_reply(edit.id(), Some(reason));
        }
        let _ = self.notify("$/cancelRequest", &json!({"id":id.0}), None);
        Some(command)
    }

    fn edit_reply(&self, id: &Value, failure: Option<&str>) -> Result<()> {
        let mut result = json!({"applied": failure.is_none()});
        if let Some(reason) = failure {
            result["failureReason"] = json!(reason);
        }
        self.transport
            .send(json!({"jsonrpc":"2.0", "id":id, "result":result}), None)
    }

    fn settings_at(&self, section: Option<&str>) -> Value {
        let mut settings = self.settings.as_ref().unwrap_or(&Value::Null);
        if let Some(section) = section {
            for key in section.split('.') {
                settings = &settings[key];
            }
        }
        settings.clone()
    }

    fn server_request(&mut self, id: &Value, method: &str, params: &Value) -> Result<()> {
        let reply = match method {
            "workspace/inlayHint/refresh" => {
                self.refresh_hints = true;
                json!({"result":null})
            }
            "workspace/applyEdit" => return self.queue_edit(id, &params["edit"]),
            "workspace/configuration" => json!({
                "result": params["items"].as_array().into_iter().flatten()
                    .map(|item| self.settings_at(item["section"].as_str()))
                    .collect::<Vec<_>>(),
            }),
            "workspace/workspaceFolders" => json!({
                "result": [{
                    "uri": Url::from_file_path(&self.root).ok(),
                    "name": self.root.file_name().unwrap_or(self.root.as_os_str()).to_string_lossy(),
                }],
            }),
            _ => json!({ "error": { "code": -32601, "message": "Method not supported" } }),
        };
        let mut reply = reply;
        reply["jsonrpc"] = json!("2.0");
        reply["id"] = id.clone();
        self.transport.send(reply, None)
    }

    pub(super) fn definition(value: Value) -> Result<(PathBuf, Position)> {
        let response = serde_json::from_value::<Option<GotoDefinitionResponse>>(value)?;
        let locations = match response {
            Some(GotoDefinitionResponse::Scalar(location)) => {
                vec![(location.uri, location.range.start)]
            }
            Some(GotoDefinitionResponse::Array(locations)) => locations
                .into_iter()
                .map(|location| (location.uri, location.range.start))
                .collect(),
            Some(GotoDefinitionResponse::Link(links)) => links
                .into_iter()
                .map(|link| (link.target_uri, link.target_selection_range.start))
                .collect(),
            None => Vec::new(),
        };
        locations
            .into_iter()
            .find_map(|(uri, position)| Some((uri.to_file_path().ok()?, position)))
            .context("No definition found")
    }

    pub(super) fn references(value: Value, encoding: Encoding) -> Result<Vec<ReferenceLocation>> {
        let response = serde_json::from_value::<Option<Vec<Location>>>(value)?;
        let mut locations = response
            .unwrap_or_default()
            .into_iter()
            .filter_map(|location| {
                let path = location.uri.to_file_path().ok()?;
                let range = location.range;
                Some(ReferenceLocation {
                    path,
                    start: (range.start.line, range.start.character),
                    end: (range.end.line, range.end.character),
                    encoding: encoding.0,
                })
            })
            .collect::<Vec<_>>();
        locations
            .sort_unstable_by(|a, b| (&a.path, a.start, a.end).cmp(&(&b.path, b.start, b.end)));
        locations.dedup();
        Ok(locations)
    }

    pub(super) fn diagnostics(&self, uri: &Url, version: u64) -> &[(Range<usize>, Diagnostic)] {
        self.documents
            .get(uri)
            .filter(|document| document.version == version)
            .map_or(&[], |document| document.diagnostics.as_slice())
    }

    pub(super) fn take_action_refresh(&mut self, uri: &Url) -> bool {
        self.documents
            .get_mut(uri)
            .is_some_and(|document| std::mem::take(&mut document.refresh_actions))
    }

    fn publish_diagnostics(&mut self, params: PublishDiagnosticsParams) {
        let Some(capabilities) = self.capabilities() else {
            return;
        };
        let encoding = Encoding::negotiated(capabilities);
        let Some(document) = self.documents.get_mut(&params.uri) else {
            return;
        };
        if params
            .version
            .is_some_and(|version| u64::try_from(version) != Ok(document.version))
        {
            return;
        }
        let ranges = params
            .diagnostics
            .into_iter()
            .filter_map(|diagnostic| {
                let start = encoding.offset(&document.text, diagnostic.range.start)?;
                let end = encoding.offset(&document.text, diagnostic.range.end)?;
                (start <= end).then_some((start..end, diagnostic))
            })
            .collect::<Vec<_>>();
        if document.diagnostics != ranges {
            document.diagnostics = ranges;
            document.refresh_actions = true;
            self.diagnostics_changed = true;
        }
    }

    fn response_result(message: &Value) -> Result<Value> {
        if let Some(error) = message.get("error") {
            bail!(
                "{}",
                error["message"]
                    .as_str()
                    .unwrap_or("language server request failed")
            );
        }
        message
            .get("result")
            .cloned()
            .context("language server response has no result")
    }

    fn message(&mut self, message: &Value, responses: &mut Vec<Response>) -> Result<()> {
        let Some(id) = message.get("id") else {
            if message["method"] == "textDocument/publishDiagnostics"
                && let Ok(params) = serde_json::from_value(message["params"].clone())
            {
                self.publish_diagnostics(params);
            }
            return Ok(());
        };
        if let Some(method) = message["method"].as_str() {
            return self.server_request(id, method, &message["params"]);
        }
        match id.as_u64() {
            Some(0) if matches!(self.phase, Phase::Initializing(_)) => {
                if let Some(error) = message.get("error") {
                    bail!(
                        "{}",
                        error["message"]
                            .as_str()
                            .unwrap_or("language server initialization failed")
                    );
                }
                let capabilities =
                    serde_json::from_value(message["result"]["capabilities"].clone())?;
                self.notify("initialized", &json!({}), None)?;
                self.phase = Phase::Ready(capabilities);
            }
            Some(1) if matches!(self.phase, Phase::ShuttingDown(_)) => {
                self.notify("exit", &Value::Null, None)?;
            }
            Some(id) => {
                if matches!(&self.command, CommandState::Cancelling(cancelled) if cancelled.0 == id)
                {
                    self.command = CommandState::Idle;
                } else if matches!(&self.command, CommandState::Executing(command) if command.id.0 == id)
                {
                    let CommandState::Executing(command) = std::mem::take(&mut self.command) else {
                        unreachable!()
                    };
                    let result = if command.edits.is_empty() {
                        Self::response_result(message)
                    } else {
                        let reason = "language server ended the command before its edit completed";
                        for edit in &command.edits {
                            let _ = self.edit_reply(edit.id(), Some(reason));
                        }
                        Err(anyhow::anyhow!(reason))
                    };
                    responses.push(command.response(result, self.encoding()));
                } else if let Some((pending, _)) = self.requests.remove(&id) {
                    responses.push(Response {
                        pending,
                        encoding: self.encoding(),
                        result: Self::response_result(message),
                    });
                }
            }
            None => {}
        }
        Ok(())
    }

    fn receive(&mut self, now: Instant, responses: &mut Vec<Response>) -> Result<()> {
        loop {
            match self.transport.messages.try_recv() {
                Ok(Event::Started(process)) => self.transport.process = Some(process),
                Ok(Event::Message(message)) => self.message(&message, responses)?,
                Ok(Event::Failed(error)) => return Err(error),
                Err(TryRecvError::Empty) => break,
                Err(TryRecvError::Disconnected) => bail!("language server closed its transport"),
            }
        }
        if let Phase::Initializing(deadline) | Phase::ShuttingDown(deadline) = self.phase
            && now >= deadline
        {
            bail!("language server did not respond");
        }
        Ok(())
    }

    pub(super) fn poll(&mut self, now: Instant, responses: &mut Vec<Response>) -> Result<bool> {
        self.refresh_hints = false;
        if let Err(error) = self.receive(now, responses) {
            let error = zess_error::SharedError::from(error);
            let encoding = self
                .capabilities()
                .map_or(Encoding::UTF16, Encoding::negotiated);
            if let CommandState::Executing(command) = std::mem::take(&mut self.command) {
                responses.push(command.response(Err(error.clone().into()), encoding));
            }
            for (_, (pending, _)) in self.requests.drain() {
                responses.push(Response {
                    pending,
                    result: Err(error.clone().into()),
                    encoding,
                });
            }
            return Err(error.into());
        }
        if let CommandState::Executing(command) = &self.command
            && now >= command.deadline
        {
            let reason = "language server command timed out";
            let command = self
                .cancel_execution(command.id, reason)
                .expect("the expired command is executing");
            responses.push(command.response(Err(anyhow::anyhow!(reason)), self.encoding()));
        }
        let expired = self
            .requests
            .iter()
            .filter_map(|(&id, (_, deadline))| (now >= *deadline).then_some(id))
            .collect::<Vec<_>>();
        for id in expired {
            let pending = self.cancel_request(id);
            responses.push(Response {
                pending,
                encoding: self.encoding(),
                result: Err(anyhow::anyhow!("language server request timed out")),
            });
        }
        Ok(std::mem::take(&mut self.diagnostics_changed))
    }

    pub(super) const fn shutting_down(&self) -> bool {
        matches!(self.phase, Phase::ShuttingDown(_))
    }

    pub(super) fn stop(&mut self, now: Instant) -> bool {
        if self.shutting_down()
            || !self.requests.is_empty()
            || matches!(self.command, CommandState::Executing(_))
        {
            return true;
        }
        if !matches!(self.phase, Phase::Ready(_))
            || self
                .transport
                .send(
                    json!({ "jsonrpc": "2.0", "id": 1, "method": "shutdown" }),
                    None,
                )
                .is_err()
        {
            return false;
        }
        self.phase = Phase::ShuttingDown(now + Duration::from_secs(1));
        true
    }
}
