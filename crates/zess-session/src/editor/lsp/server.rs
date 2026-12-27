use std::{
    collections::HashMap,
    ops::Range,
    path::{Path, PathBuf},
    sync::{Arc, mpsc::TryRecvError},
    time::{Duration, Instant},
};

use anyhow::{Context, Result, bail};
use helix_core::{Rope, line_ending::line_end_char_index};
use helix_lsp_types::{
    GotoDefinitionResponse, OneOf, Position, PositionEncodingKind, PublishDiagnosticsParams,
    ServerCapabilities, TextDocumentSyncCapability, TextDocumentSyncKind,
    TextDocumentSyncSaveOptions, Url,
};
use serde_json::{Value, json};
use zess_platform::{ProcessRunner, ProcessSpec};
use zess_text::TextBuffer;

use super::{
    Definition, DefinitionResult, Feature, PendingRequest, Response, ServerInstance,
    transport::{DocumentText, Event, Transport},
};

#[derive(Clone, Copy)]
pub(super) enum Encoding {
    Utf8,
    Utf16,
    Utf32,
}

impl Encoding {
    fn negotiated(capabilities: &ServerCapabilities) -> Self {
        match &capabilities.position_encoding {
            Some(encoding) if *encoding == PositionEncodingKind::UTF8 => Self::Utf8,
            Some(encoding) if *encoding == PositionEncodingKind::UTF32 => Self::Utf32,
            _ => Self::Utf16,
        }
    }

    const fn width(self, character: char) -> usize {
        match self {
            Self::Utf8 => character.len_utf8(),
            Self::Utf16 => character.len_utf16(),
            Self::Utf32 => 1,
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
    text: Rope,
    diagnostics: Vec<Range<usize>>,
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

pub(super) struct Server {
    transport: Transport,
    phase: Phase,
    root: PathBuf,
    settings: Option<Value>,
    timeout: Duration,
    documents: HashMap<Url, OpenDocument>,
    diagnostics_changed: bool,
    requests: HashMap<u64, (PendingRequest, Instant)>,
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
                            "publishDiagnostics": { "versionSupport": true },
                            "inlayHint": {},
                        },
                        "workspace": {
                            "configuration": true, "workspaceFolders": true,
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
            Feature::InlayHints => matches!(
                caps.inlay_hint_provider,
                Some(OneOf::Left(true) | OneOf::Right(_))
            ),
            Feature::Diagnostics => true,
            _ => false,
        })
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

    pub(super) fn sync(&mut self, uri: &Url, language: &str, text: &TextBuffer) -> Result<()> {
        let Some(capabilities) = self.capabilities() else {
            return Ok(());
        };
        let version = text.document_version();
        if let Some(previous) = self.documents.get(uri) {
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
        }
        self.documents.insert(
            uri.clone(),
            OpenDocument {
                version,
                text: text.rope().clone(),
                diagnostics: Vec::new(),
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
        self.requests
            .insert(id, (pending, Instant::now() + self.timeout));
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

    pub(super) fn definition(value: Value, encoding: Encoding) -> Result<DefinitionResult> {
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
        Ok(locations.into_iter().find_map(|(uri, position)| {
            Some(Definition {
                path: uri.to_file_path().ok()?,
                position,
                encoding,
            })
        }))
    }

    pub(super) fn diagnostics(&self, uri: &Url, version: u64) -> &[Range<usize>] {
        self.documents
            .get(uri)
            .filter(|document| document.version == version)
            .map_or(&[], |document| document.diagnostics.as_slice())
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
        let mut ranges = params
            .diagnostics
            .into_iter()
            .filter_map(|diagnostic| {
                let start = encoding.offset(&document.text, diagnostic.range.start)?;
                let end = encoding.offset(&document.text, diagnostic.range.end)?;
                (start <= end).then_some(start..end)
            })
            .collect::<Vec<_>>();
        ranges.sort_unstable_by_key(|range| (range.start, range.end));
        ranges.dedup();
        if document.diagnostics != ranges {
            document.diagnostics = ranges;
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
                if let Some((pending, _)) = self.requests.remove(&id) {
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
                .map_or(Encoding::Utf16, Encoding::negotiated);
            for (_, (pending, _)) in self.requests.drain() {
                responses.push(Response {
                    pending,
                    result: Err(error.clone().into()),
                    encoding,
                });
            }
            return Err(error.into());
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
        if self.shutting_down() || !self.requests.is_empty() {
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
