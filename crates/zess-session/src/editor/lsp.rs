mod actions;
mod formatting;
mod hints;
mod server;
mod symbol;
mod transport;
mod workspace_edit;

use helix_core::syntax::config::{
    FormatterConfiguration, LanguageConfiguration, LanguageServerFeature as Feature,
};
use helix_lsp_types::{Position, Url};
use zess_platform::{FileSystem, ProcessRunner};
use zess_protocol::{
    CodeActionMenuId, CommandOutcome, DocumentDiagnostics, InlayHintRequest, ServerMessage,
    resource::ReferenceLocation,
};
use zess_text::DiagnosticDirection;

use super::*;
pub(super) use actions::ClientRequests;
use server::{Encoding, Server};

pub(super) fn reference_range(
    rope: &helix_core::Rope,
    location: &ReferenceLocation,
) -> Option<std::ops::Range<usize>> {
    let encoding = Encoding(location.encoding);
    let offset = |(line, column)| encoding.strict_offset(rope, Position::new(line, column));
    let start = offset(location.start)?;
    let end = offset(location.end)?;
    (start <= end).then_some(start..end)
}

#[derive(Clone, Copy, PartialEq, Eq)]
struct ServerInstance(u64);

#[derive(Clone, Eq, Hash, PartialEq)]
struct ServerKey {
    name: String,
    root: PathBuf,
}

type Features = SmallVec<[Feature; 6]>;

struct DocumentServer {
    key: ServerKey,
    configured: Features,
    active: Option<ActiveProvider>,
}

#[derive(PartialEq, Eq)]
struct ActiveProvider {
    instance: ServerInstance,
    features: Features,
}

impl ActiveProvider {
    fn instance_for(&self, feature: Feature) -> Option<ServerInstance> {
        self.features.contains(&feature).then_some(self.instance)
    }
}

impl DocumentServer {
    fn refresh_actions(
        &self,
        active: Option<&ActiveProvider>,
        state: &mut ServerState,
        uri: &Url,
    ) -> bool {
        let actions = |provider: &ActiveProvider| provider.instance_for(Feature::CodeAction);
        let previous = self.active.as_ref().and_then(actions);
        let current = active.and_then(actions);
        let diagnostics_changed = match state {
            ServerState::Running(server) if current.is_some() => server.take_action_refresh(uri),
            _ => false,
        };
        previous != current || diagnostics_changed
    }

    fn synchronize(
        &self,
        state: &mut ServerState,
        uri: &Url,
        language: &str,
        text: &TextBuffer,
    ) -> Option<ActiveProvider> {
        let ServerState::Running(server) = state else {
            return None;
        };
        let mut features: Features = self
            .configured
            .iter()
            .copied()
            .filter(|&feature| server.supports(feature))
            .collect();
        if features.is_empty() {
            return None;
        }
        server.sync(uri, language, text).ok()?;
        // A server can accept didOpen without supporting subsequent changes.
        if !server.synchronized(uri, text.document_version()) {
            features.retain(|feature| !matches!(feature, Feature::CodeAction | Feature::Format));
            if features.is_empty() {
                return None;
            }
        }
        Some(ActiveProvider {
            instance: server.instance,
            features,
        })
    }
}

struct Document {
    path: PathBuf,
    language: String,
    language_id: String,
    uri: Url,
    formatter: Option<FormatterConfiguration>,
    servers: Vec<DocumentServer>,
}

impl Document {
    fn providers(&self, feature: Feature) -> impl Iterator<Item = (&ServerKey, ServerInstance)> {
        self.servers.iter().filter_map(move |route| {
            let instance = route.active.as_ref()?.instance_for(feature)?;
            Some((&route.key, instance))
        })
    }

    fn for_text(
        text: &TextBuffer,
        workspace: &Path,
        syntax: &dyn SyntaxProvider,
        filesystem: &dyn FileSystem,
    ) -> Option<Self> {
        let path = text.path().filter(|path| path.starts_with(workspace))?;
        let language = text.language_id()?;
        let id = syntax.language_for_name(language)?;
        let uri = Url::from_file_path(path).ok()?;
        let config = syntax.config(id);
        let mut servers: Vec<DocumentServer> = Vec::new();
        let mut root = None;
        for features in &config.language_servers {
            let enabled: Features = [
                Feature::GotoDefinition,
                Feature::GotoReference,
                Feature::Diagnostics,
                Feature::CodeAction,
                Feature::Format,
                Feature::InlayHints,
            ]
            .into_iter()
            .filter(|&feature| {
                features.has_feature(feature)
                    && (feature != Feature::Format || config.formatter.is_none())
            })
            .collect();
            if enabled.is_empty() {
                continue;
            }
            if let Some(route) = servers
                .iter_mut()
                .find(|route| route.key.name == features.name)
            {
                for feature in enabled {
                    if !route.configured.contains(&feature) {
                        route.configured.push(feature);
                    }
                }
                continue;
            }
            let Some(server) = syntax.language_server(&features.name) else {
                continue;
            };
            let root =
                root.get_or_insert_with(|| language_root(workspace, path, config, filesystem));
            if let Some(patterns) = &server.required_root_patterns
                && !filesystem.read_dir(root).is_ok_and(|entries| {
                    entries
                        .into_iter()
                        .any(|entry| patterns.is_match(entry.file_name()))
                })
            {
                continue;
            }
            let key = ServerKey {
                name: features.name.clone(),
                root: root.clone(),
            };
            servers.push(DocumentServer {
                key,
                configured: enabled,
                active: None,
            });
        }
        Some(Self {
            path: path.to_owned(),
            language: language.to_owned(),
            language_id: config
                .language_server_language_id
                .as_deref()
                .unwrap_or(language)
                .to_owned(),
            uri,
            formatter: config.formatter.clone(),
            servers,
        })
    }
}

#[derive(Clone, Copy)]
pub(super) enum NavigationQuery {
    Definition,
    References,
}

enum NavigationTarget {
    Client {
        operation: String,
        query: NavigationQuery,
    },
    View {
        view: ViewId,
        cursor: (usize, usize),
    },
}

struct Source {
    buffer: BufferId,
    path: PathBuf,
    language: String,
    version: u64,
}

impl Source {
    fn capture(buffer: BufferId, text: &TextBuffer, document: &Document) -> Result<Self> {
        anyhow::ensure!(
            text.path() == Some(&document.path) && text.language_id() == Some(&document.language),
            "the document's language server is changing"
        );
        Ok(Self {
            buffer,
            path: document.path.clone(),
            language: document.language.clone(),
            version: text.document_version(),
        })
    }

    fn current<'a>(&self, session: &'a Session) -> Result<&'a TextBuffer> {
        let text = session
            .document(self.buffer)
            .context("language server source was closed")?;
        anyhow::ensure!(
            text.path() == Some(&self.path)
                && text.language_id() == Some(&self.language)
                && text.document_version() == self.version,
            "language server source changed"
        );
        Ok(text)
    }
}

struct PendingRequest {
    owner: Option<String>,
    target: Request,
}

enum Request {
    Navigation(Source, NavigationTarget),
    SymbolName(Source, symbol::SymbolCopy),
    Actions(CodeActionMenuId, usize),
    Resolve {
        operation: String,
        original: Box<helix_lsp_types::CodeAction>,
    },
    Execute(String),
    Format(String),
    Hints {
        view_id: ViewId,
        source: Source,
        request: InlayHintRequest,
    },
}

struct Response {
    pending: PendingRequest,
    result: Result<Value>,
    encoding: Encoding,
}

fn language_root(
    workspace: &Path,
    path: &Path,
    language: &LanguageConfiguration,
    filesystem: &dyn FileSystem,
) -> PathBuf {
    let mut root = None;
    for directory in path
        .ancestors()
        .skip(1)
        .take_while(|path| path.starts_with(workspace))
    {
        if filesystem.read_dir(directory).is_ok_and(|entries| {
            entries
                .into_iter()
                .any(|entry| language.roots.is_match(entry.file_name()))
        }) {
            root = Some(directory);
        }
        if language.workspace_lsp_roots.as_ref().is_some_and(|roots| {
            roots
                .iter()
                .any(|configured| workspace.join(configured) == directory)
        }) {
            return root.unwrap_or(directory).to_owned();
        }
    }
    root.unwrap_or(workspace).to_owned()
}

#[expect(
    clippy::large_enum_variant,
    reason = "Each language-server key has one map entry, which owns the running server without a separate allocation."
)]
enum ServerState {
    Running(Server),
    Failed,
}

#[derive(Default)]
pub(super) struct LanguageServers {
    documents: HashMap<BufferId, Document>,
    servers: HashMap<ServerKey, ServerState>,
    next_server: u64,
    refresh_hints: HashSet<BufferId>,
    refresh_actions: HashSet<BufferId>,
    responses: Vec<Response>,
}

impl LanguageServers {
    fn cancel(&mut self, matches: impl Fn(&PendingRequest) -> bool) {
        for state in self.servers.values_mut() {
            if let ServerState::Running(server) = state {
                server.cancel(&matches);
            }
        }
        self.responses
            .retain(|response| !matches(&response.pending));
    }

    fn poll(&mut self, now: Instant) -> bool {
        let mut diagnostics_changed = false;
        self.servers.retain(|_, state| {
            let ServerState::Running(server) = state else {
                return true;
            };
            match server.poll(now, &mut self.responses) {
                Ok(changed) => diagnostics_changed |= changed,
                Err(_) if server.shutting_down() => return false,
                Err(_) => {
                    *state = ServerState::Failed;
                    diagnostics_changed = true;
                }
            }
            true
        });
        diagnostics_changed
    }

    fn refresh(
        &mut self,
        buffers: &BTreeMap<BufferId, Buffer>,
        eligible: impl Fn(BufferId) -> bool,
        workspace: &Path,
        syntax: &dyn SyntaxProvider,
        filesystem: &dyn FileSystem,
        processes: &Arc<dyn ProcessRunner>,
    ) -> bool {
        let now = Instant::now();
        let mut changed = false;
        let mut released = Vec::new();
        self.documents.retain(|&buffer, document| {
            let retain = eligible(buffer)
                && matches!(buffers.get(&buffer), Some(Buffer::Text(text))
                    if text.path() == Some(&document.path) && text.language_id() == Some(&document.language));
            if !retain {
                if document.providers(Feature::CodeAction).next().is_some() {
                    self.refresh_actions.insert(buffer);
                }
                released.push((document.uri.clone(), document.servers.iter().map(|server| server.key.clone()).collect::<Vec<_>>()));
                changed = true;
            }
            retain
        });
        for (uri, servers) in released {
            for key in servers {
                if let Some(ServerState::Running(server)) = self.servers.get_mut(&key) {
                    server.close(&uri);
                }
            }
        }
        for (&buffer, contents) in buffers {
            let Buffer::Text(text) = contents else {
                continue;
            };
            if self.documents.contains_key(&buffer) || !eligible(buffer) {
                continue;
            }
            let Some(document) = Document::for_text(text, workspace, syntax, filesystem) else {
                continue;
            };
            for route in &document.servers {
                if matches!(self.servers.get(&route.key), Some(ServerState::Failed)) {
                    self.servers.remove(&route.key);
                }
            }
            changed |= document.formatter.is_some();
            self.documents.insert(buffer, document);
        }

        let mut referenced = HashSet::new();
        for (&buffer, document) in &mut self.documents {
            let Buffer::Text(text) = &buffers[&buffer] else {
                unreachable!("only editable text documents attach to language servers");
            };
            let previous_hints = document
                .providers(Feature::InlayHints)
                .next()
                .map(|(_, instance)| instance);
            for route in &mut document.servers {
                let key = &route.key;
                let state = self.servers.entry(key.clone()).or_insert_with(|| {
                    let config = syntax.language_server(&key.name).unwrap();
                    self.next_server += 1;
                    Server::start(
                        processes.clone(),
                        &key.root,
                        config,
                        ServerInstance(self.next_server),
                    )
                    .map_or(ServerState::Failed, ServerState::Running)
                });
                let active = route.synchronize(state, &document.uri, &document.language_id, text);
                if route.refresh_actions(active.as_ref(), state, &document.uri) {
                    self.refresh_actions.insert(buffer);
                }
                changed |= route.active != active;
                route.active = active;
            }
            referenced.extend(document.servers.iter().map(|route| &route.key));
            if let Some((key, instance)) = document.providers(Feature::InlayHints).next()
                && (previous_hints.is_some_and(|old| old != instance)
                    || matches!(self.servers.get(key), Some(ServerState::Running(server)) if server.refresh_hints))
            {
                self.refresh_hints.insert(buffer);
            }
        }
        self.servers.retain(|key, state| {
            if referenced.contains(key) {
                return true;
            }
            match state {
                ServerState::Running(server) => server.stop(now),
                ServerState::Failed => false,
            }
        });
        changed
    }

    fn supports(&self, buffer: BufferId, feature: Feature) -> bool {
        self.documents
            .get(&buffer)
            .is_some_and(|document| document.providers(feature).next().is_some())
    }

    pub(super) fn supports_definition(&self, buffer: BufferId) -> bool {
        self.supports(buffer, Feature::GotoDefinition)
    }

    pub(super) fn supports_references(&self, buffer: BufferId) -> bool {
        self.supports(buffer, Feature::GotoReference)
    }

    pub(super) fn supports_code_action(&self, buffer: BufferId) -> bool {
        self.supports(buffer, Feature::CodeAction)
    }

    pub(super) fn supports_format(&self, buffer: BufferId) -> bool {
        self.documents.get(&buffer).is_some_and(|document| {
            document.formatter.is_some() || document.providers(Feature::Format).next().is_some()
        })
    }

    pub(super) fn supports_inlay_hints(&self, buffer: BufferId) -> bool {
        self.supports(buffer, Feature::InlayHints)
    }

    pub(super) fn key_scopes(&self, buffer: BufferId) -> impl Iterator<Item = &'static str> {
        [
            self.supports_definition(buffer)
                .then_some(zess_protocol::DEFINITION_KEY_SCOPE),
            self.supports_references(buffer)
                .then_some(zess_protocol::REFERENCES_KEY_SCOPE),
            self.supports_code_action(buffer)
                .then_some(zess_protocol::CODE_ACTION_KEY_SCOPE),
            self.supports_format(buffer)
                .then_some(zess_protocol::FORMAT_KEY_SCOPE),
            self.supports_inlay_hints(buffer)
                .then_some(zess_protocol::INLAY_HINTS_KEY_SCOPE),
        ]
        .into_iter()
        .flatten()
    }

    pub(super) fn diagnostics(
        &self,
        buffer: BufferId,
        text: &TextBuffer,
    ) -> Option<DocumentDiagnostics> {
        let document = self.documents.get(&buffer)?;
        if text.path() != Some(&document.path) || text.language_id() != Some(&document.language) {
            return None;
        }
        let version = text.document_version();
        let mut ranges = Vec::new();
        for (key, _) in document.providers(Feature::Diagnostics) {
            if let Some(ServerState::Running(server)) = self.servers.get(key) {
                ranges.extend(
                    server
                        .diagnostics(&document.uri, version)
                        .iter()
                        .map(|(range, _)| range.clone()),
                );
            }
        }
        ranges.sort_unstable_by_key(|range| (range.start, range.end));
        ranges.dedup();
        (!ranges.is_empty()).then_some(DocumentDiagnostics { version, ranges })
    }

    fn synchronized_servers(
        &self,
        buffer: BufferId,
        version: u64,
    ) -> impl Iterator<Item = ServerInstance> {
        self.documents
            .get(&buffer)
            .into_iter()
            .flat_map(move |document| {
                document.servers.iter().filter_map(move |route| {
                    let ServerState::Running(server) = self.servers.get(&route.key)? else {
                        return None;
                    };
                    server
                        .synchronized(&document.uri, version)
                        .then_some(server.instance)
                })
            })
    }

    fn first_provider(
        &mut self,
        buffer: BufferId,
        feature: Feature,
    ) -> Option<(&Document, &mut Server)> {
        let document = self.documents.get(&buffer)?;
        let (key, _) = document.providers(feature).next()?;
        let ServerState::Running(server) = self.servers.get_mut(key)? else {
            unreachable!("an active provider has a running server")
        };
        Some((document, server))
    }

    fn request(
        &mut self,
        owner: Option<String>,
        buffer: BufferId,
        text: &TextBuffer,
        cursor: (usize, usize),
        target: NavigationTarget,
    ) -> Result<()> {
        let query = match &target {
            NavigationTarget::Client { query, .. } => *query,
            NavigationTarget::View { .. } => NavigationQuery::Definition,
        };
        let feature = match query {
            NavigationQuery::Definition => Feature::GotoDefinition,
            NavigationQuery::References => Feature::GotoReference,
        };
        let (document, server) = self
            .first_provider(buffer, feature)
            .context("no language server supports this navigation request")?;
        let source = Source::capture(buffer, text, document)?;
        server.sync(&document.uri, &document.language_id, text)?;
        let position = server
            .encoding()
            .position(text.rope(), cursor.0, cursor.1)?;
        let mut params = json!({"textDocument":{"uri":document.uri}, "position":position});
        let method = match query {
            NavigationQuery::Definition => "textDocument/definition",
            NavigationQuery::References => {
                params["context"] = json!({"includeDeclaration": true});
                "textDocument/references"
            }
        };
        server.request(
            method,
            params,
            PendingRequest {
                owner,
                target: Request::Navigation(source, target),
            },
        )
    }

    fn saved(&mut self, buffer: BufferId, text: &TextBuffer) {
        let Some(document) = self.documents.get(&buffer) else {
            return;
        };
        if text.path() != Some(&document.path) || text.language_id() != Some(&document.language) {
            return;
        }
        for route in &document.servers {
            if let Some(ServerState::Running(server)) = self.servers.get_mut(&route.key)
                && route.active.is_some()
                && server
                    .sync(&document.uri, &document.language_id, text)
                    .is_ok()
            {
                let _ = server.save(&document.uri, text);
            }
        }
    }
}

impl Session {
    pub(super) fn poll_language_servers(&mut self) -> bool {
        let changed = self.language_servers.poll(Instant::now());
        changed | self.sync_language_servers()
    }

    fn sync_language_servers(&mut self) -> bool {
        let services = self.services.borrow();
        let client = &self.client_state;
        let parked = &self.parked_clients;
        let eligible = |buffer| {
            !private_buffer(&client.views, &client.resources, buffer)
                && !parked
                    .values()
                    .any(|client| private_buffer(&client.views, &client.resources, buffer))
        };
        let changed = self.language_servers.refresh(
            &self.buffers,
            eligible,
            &self.workspace,
            self.syntax_provider.as_ref(),
            services.file_system().as_ref(),
            &services.process_runner(),
        );
        for buffer_id in std::mem::take(&mut self.language_servers.refresh_actions) {
            for client in
                std::iter::once(&mut self.client_state).chain(self.parked_clients.values_mut())
            {
                client
                    .lsp
                    .refresh_code_actions(&mut self.language_servers, buffer_id);
            }
        }
        for buffer_id in self.language_servers.refresh_hints.drain() {
            for client in
                std::iter::once(&mut self.client_state).chain(self.parked_clients.values_mut())
            {
                client
                    .lsp
                    .messages
                    .push(ServerMessage::RefreshInlayHints { buffer_id });
            }
        }
        changed
    }

    pub(super) fn language_server_saved(&mut self, buffer: BufferId) {
        if let Some(Buffer::Text(text)) = self.buffers.get(&buffer) {
            self.language_servers.saved(buffer, text);
        }
    }

    fn request_navigation(
        &mut self,
        buffer: BufferId,
        cursor: (usize, usize),
        target: NavigationTarget,
    ) -> Result<()> {
        anyhow::ensure!(
            self.document_visible_to_client(buffer),
            "document is unavailable"
        );
        let Some(Buffer::Text(text)) = self.buffers.get(&buffer) else {
            bail!("language server navigation requires an editable file buffer");
        };
        self.language_servers
            .request(self.active_client.clone(), buffer, text, cursor, target)
    }

    pub(super) fn request_client_navigation(
        &mut self,
        query: NavigationQuery,
        buffer: BufferId,
        cursor: (usize, usize),
    ) -> Result<CommandOutcome> {
        let operation = self
            .client_state
            .current_operation
            .clone()
            .context("navigation request needs an operation ID")?;
        self.request_navigation(
            buffer,
            cursor,
            NavigationTarget::Client {
                operation: operation.clone(),
                query,
            },
        )?;
        self.client_state.pending_operations.insert(operation);
        Ok(CommandOutcome::Applied)
    }

    pub(super) fn goto_diagnostic(&mut self, view: ViewId, direction: DiagnosticDirection) {
        let buffer = self.client_state.views[&view].location.buffer;
        if let Some(Buffer::Text(text)) = self.buffers.get_mut(&buffer) {
            let diagnostics = self.language_servers.diagnostics(buffer, text);
            text.goto_diagnostic(
                view,
                direction,
                diagnostics.as_ref().map_or(&[], |data| &data.ranges),
            );
        }
    }

    pub(super) fn goto_definition(&mut self, view: ViewId) -> Result<()> {
        let buffer = self.client_state.views[&view].location.buffer;
        let text = self
            .document(buffer)
            .context("definition requires a text buffer")?;
        let cursor = text.view(view).cursor();
        self.request_navigation(buffer, cursor, NavigationTarget::View { view, cursor })
    }

    fn references(
        &mut self,
        pending: &Source,
        value: Value,
        encoding: Encoding,
    ) -> Result<CommandOutcome> {
        let locations = Server::references(value, encoding)?;
        match locations.as_slice() {
            [] => Ok(CommandOutcome::Message {
                message: "No references found".into(),
            }),
            [location] => self.navigation_outcome(
                pending,
                &location.path,
                Position::new(location.start.0, location.start.1),
                encoding,
            ),
            _ => Ok(CommandOutcome::ReferencesFound {
                source_buffer_id: pending.buffer,
                source_version: pending.version,
                locations,
            }),
        }
    }

    fn navigation_outcome(
        &mut self,
        pending: &Source,
        path: &Path,
        position: Position,
        encoding: Encoding,
    ) -> Result<CommandOutcome> {
        let (buffer_id, position, version) =
            self.open_navigation_location(path, position, encoding)?;
        Ok(CommandOutcome::DefinitionFound {
            source_buffer_id: pending.buffer,
            source_version: pending.version,
            buffer_id,
            position,
            version,
        })
    }

    fn open_navigation_location(
        &mut self,
        path: &Path,
        position: Position,
        encoding: Encoding,
    ) -> Result<(BufferId, usize, u64)> {
        let buffer = self.open_workspace_document(Some(path))?;
        let text = self.document(buffer).unwrap();
        let position = encoding
            .offset(text.rope(), position)
            .context("navigation target is no longer available")?;
        Ok((buffer, position, text.document_version()))
    }

    pub(super) fn complete_language_requests(&mut self) -> bool {
        self.expire_code_actions();
        let mut changed = false;
        for response in std::mem::take(&mut self.language_servers.responses) {
            if response.pending.owner != self.active_client {
                self.language_servers.responses.push(response);
                continue;
            }
            let Response {
                pending,
                result,
                encoding,
            } = response;
            match pending.target {
                Request::Navigation(source, target) => {
                    changed |= self.complete_navigation(&source, target, result, encoding);
                }
                Request::SymbolName(source, copy) => {
                    self.complete_symbol_name(&source, copy, result);
                }
                Request::Hints {
                    view_id,
                    source,
                    request,
                } => self.complete_hints(view_id, &source, request, result, encoding),
                Request::Actions(menu, slot) => self.collect_code_actions(menu, slot, result),
                Request::Resolve {
                    operation,
                    original,
                } => self.resolved_code_action(&operation, *original, result),
                Request::Execute(operation) => self.executed_code_action(&operation, result),
                Request::Format(operation) => self.formatted_document(&operation, result, encoding),
            }
        }
        changed | self.poll_code_action_edit() | self.poll_formatting()
    }

    fn complete_navigation(
        &mut self,
        pending: &Source,
        target: NavigationTarget,
        result: Result<Value>,
        encoding: Encoding,
    ) -> bool {
        match target {
            NavigationTarget::Client { operation, query } => {
                let outcome = result
                    .and_then(|value| {
                        pending.current(self)?;
                        match query {
                            NavigationQuery::Definition => {
                                let (path, position) = Server::definition(value)?;
                                self.navigation_outcome(pending, &path, position, encoding)
                            }
                            NavigationQuery::References => {
                                self.references(pending, value, encoding)
                            }
                        }
                    })
                    .unwrap_or_else(|error| CommandOutcome::Failed {
                        error: zess_error::ErrorReport::capture(&error),
                    });
                self.finish_operation(operation, outcome);
            }
            NavigationTarget::View { view, cursor } => {
                let current = self.client_state.focus == view
                    && self.client_state.views[&view].location.buffer == pending.buffer
                    && self
                        .document(pending.buffer)
                        .is_some_and(|text| text.view(view).cursor() == cursor);
                if !current {
                    return false;
                }
                let result = result.and_then(|value| {
                    pending.current(self)?;
                    let (path, position) = Server::definition(value)?;
                    let (buffer, position, _) =
                        self.open_navigation_location(&path, position, encoding)?;
                    if buffer != pending.buffer {
                        self.switch_buffer(buffer)?;
                    }
                    self.buffers
                        .get_mut(&buffer)
                        .and_then(Buffer::text)
                        .unwrap()
                        .jump_to_position(view, position);
                    Ok(())
                });
                if let Err(error) = result {
                    self.client_state.status = zess_protocol::SessionStatus::from_error(&error);
                }
            }
        }
        true
    }
}

impl Session {
    pub(crate) fn take_language_server_messages(&mut self) -> Vec<ServerMessage> {
        std::mem::take(&mut self.client_state.lsp.messages)
    }

    fn cancel_language_requests(&mut self, predicate: impl Fn(&Request) -> bool) {
        self.language_servers
            .cancel(|pending| pending.owner == self.active_client && predicate(&pending.target));
    }

    pub(crate) fn detach_language_requests(&mut self) {
        self.detach_code_actions();
        self.cancel_formatting();
        self.cancel_language_requests(|target| {
            matches!(target, Request::Hints { .. } | Request::SymbolName(..))
        });
        self.client_state.lsp.messages.clear();
    }
}
