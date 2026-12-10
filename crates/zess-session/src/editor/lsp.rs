mod server;
mod transport;

use helix_core::syntax::config::{LanguageConfiguration, LanguageServerFeature};
use helix_lsp_types::{Position, Url};
use zess_platform::{FileSystem, ProcessRunner};
use zess_protocol::{CommandOutcome, DocumentDiagnostics};
use zess_text::DiagnosticDirection;

use super::*;
use server::{Encoding, Server};

#[derive(Clone, Eq, Hash, PartialEq)]
struct ServerKey {
    name: String,
    root: PathBuf,
}

struct DocumentServer {
    key: ServerKey,
    definition: bool,
    diagnostics: bool,
}

struct Document {
    path: PathBuf,
    language: String,
    language_id: String,
    uri: Url,
    servers: Vec<DocumentServer>,
}

impl Document {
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
        let mut servers = Vec::new();
        let mut root = None;
        for features in &config.language_servers {
            let definition = features.has_feature(LanguageServerFeature::GotoDefinition);
            let diagnostics = features.has_feature(LanguageServerFeature::Diagnostics);
            if !definition && !diagnostics {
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
                definition,
                diagnostics,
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
            servers,
        })
    }
}

enum DefinitionTarget {
    Client(String),
    View {
        view: ViewId,
        cursor: (usize, usize),
    },
}

struct PendingDefinition {
    owner: Option<String>,
    buffer: BufferId,
    path: PathBuf,
    language: String,
    version: u64,
    target: DefinitionTarget,
}

struct Definition {
    path: PathBuf,
    position: Position,
    encoding: Encoding,
}

type DefinitionResult = Option<Definition>;

struct Response {
    pending: PendingDefinition,
    result: Result<DefinitionResult>,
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
    capable: HashSet<BufferId>,
    responses: Vec<Response>,
}

impl LanguageServers {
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
        let mut released = Vec::new();
        self.documents.retain(|&buffer, document| {
            let retain = eligible(buffer)
                && matches!(buffers.get(&buffer), Some(Buffer::Text(text))
                    if text.path() == Some(&document.path) && text.language_id() == Some(&document.language));
            if !retain {
                released.push((document.uri.clone(), document.servers.iter().map(|server| server.key.clone()).collect::<Vec<_>>()));
                diagnostics_changed = true;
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
            self.documents.insert(buffer, document);
        }

        let mut referenced = HashSet::new();
        let mut capable = HashSet::new();
        for (&buffer, document) in &self.documents {
            let Buffer::Text(text) = &buffers[&buffer] else {
                unreachable!("only editable text documents attach to language servers");
            };
            for route in &document.servers {
                let key = &route.key;
                referenced.insert(key);
                let state = self.servers.entry(key.clone()).or_insert_with(|| {
                    let config = syntax.language_server(&key.name).unwrap();
                    Server::start(processes.clone(), &key.root, config)
                        .map_or(ServerState::Failed, ServerState::Running)
                });
                if let ServerState::Running(server) = state {
                    let synchronized = (route.diagnostics || server.supports_definition())
                        && server
                            .sync(&document.uri, &document.language_id, text)
                            .is_ok();
                    if route.definition && server.supports_definition() && synchronized {
                        capable.insert(buffer);
                    }
                }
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
        let changed = diagnostics_changed || self.capable != capable;
        self.capable = capable;
        changed
    }

    pub(super) fn supports_definition(&self, buffer: BufferId) -> bool {
        self.capable.contains(&buffer)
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
        for route in &document.servers {
            if route.diagnostics
                && let Some(ServerState::Running(server)) = self.servers.get(&route.key)
            {
                ranges.extend_from_slice(server.diagnostics(&document.uri, version));
            }
        }
        ranges.sort_unstable_by_key(|range| (range.start, range.end));
        ranges.dedup();
        (!ranges.is_empty()).then_some(DocumentDiagnostics { version, ranges })
    }

    fn request(
        &mut self,
        owner: Option<String>,
        buffer: BufferId,
        text: &TextBuffer,
        cursor: (usize, usize),
        target: DefinitionTarget,
    ) -> Result<()> {
        let document = self
            .documents
            .get(&buffer)
            .context("definition requires a language server")?;
        anyhow::ensure!(
            text.path() == Some(&document.path) && text.language_id() == Some(&document.language),
            "the document's language server is changing"
        );
        let key = document
            .servers
            .iter()
            .filter(|route| route.definition)
            .map(|route| &route.key)
            .find(|key| {
                matches!(self.servers.get(*key), Some(ServerState::Running(server))
                    if server.supports_definition())
            })
            .context("no language server supports definitions for this document")?;
        let ServerState::Running(server) = self.servers.get_mut(key).unwrap() else {
            unreachable!("a server with definition support is running");
        };
        server.sync(&document.uri, &document.language_id, text)?;
        server.request(
            &document.uri,
            text,
            cursor,
            PendingDefinition {
                owner,
                buffer,
                path: document.path.clone(),
                language: document.language.clone(),
                version: text.document_version(),
                target,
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
                && (route.diagnostics || server.supports_definition())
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
    pub(super) fn sync_language_servers(&mut self) -> bool {
        let services = self.services.borrow();
        let client = &self.client_state;
        let parked = &self.parked_clients;
        let eligible = |buffer| {
            !private_buffer(&client.views, &client.resources, buffer)
                && !parked
                    .values()
                    .any(|client| private_buffer(&client.views, &client.resources, buffer))
        };
        self.language_servers.refresh(
            &self.buffers,
            eligible,
            &self.workspace,
            self.syntax_provider.as_ref(),
            services.file_system().as_ref(),
            &services.process_runner(),
        )
    }

    pub(super) fn language_server_saved(&mut self, buffer: BufferId) {
        if let Some(Buffer::Text(text)) = self.buffers.get(&buffer) {
            self.language_servers.saved(buffer, text);
        }
    }

    fn request_definition(
        &mut self,
        buffer: BufferId,
        cursor: (usize, usize),
        target: DefinitionTarget,
    ) -> Result<()> {
        anyhow::ensure!(
            self.document_visible_to_client(buffer),
            "document is unavailable"
        );
        let Some(Buffer::Text(text)) = self.buffers.get(&buffer) else {
            bail!("definitions require an editable file buffer");
        };
        self.language_servers
            .request(self.active_client.clone(), buffer, text, cursor, target)
    }

    pub(super) fn request_client_definition(
        &mut self,
        buffer: BufferId,
        cursor: (usize, usize),
    ) -> Result<CommandOutcome> {
        let operation = self
            .client_state
            .current_operation
            .clone()
            .context("definition request needs an operation ID")?;
        self.request_definition(buffer, cursor, DefinitionTarget::Client(operation.clone()))?;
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
        self.request_definition(buffer, cursor, DefinitionTarget::View { view, cursor })
    }

    fn locate_definition(
        &mut self,
        pending: &PendingDefinition,
        result: Result<DefinitionResult>,
    ) -> Result<(BufferId, usize, u64)> {
        let source = self
            .document(pending.buffer)
            .context("definition source was closed")?;
        anyhow::ensure!(
            source.path() == Some(&pending.path)
                && source.language_id() == Some(&pending.language)
                && source.document_version() == pending.version,
            "definition source changed"
        );
        let definition = result?.context("No definition found")?;
        let buffer = self.open_workspace_document(Some(&definition.path))?;
        let text = self.document(buffer).unwrap();
        let position = definition
            .encoding
            .offset(text.rope(), definition.position)
            .context("definition location is no longer available")?;
        Ok((buffer, position, text.document_version()))
    }

    pub(super) fn complete_definitions(&mut self) -> bool {
        let mut changed = false;
        for Response { pending, result } in std::mem::take(&mut self.language_servers.responses) {
            if pending.owner != self.active_client {
                self.language_servers
                    .responses
                    .push(Response { pending, result });
                continue;
            }
            match &pending.target {
                DefinitionTarget::Client(operation) => {
                    let outcome = match self.locate_definition(&pending, result) {
                        Ok((buffer_id, position, version)) => CommandOutcome::DefinitionFound {
                            source_buffer_id: pending.buffer,
                            source_version: pending.version,
                            buffer_id,
                            position,
                            version,
                        },
                        Err(error) => CommandOutcome::Failed {
                            error: zess_error::ErrorReport::capture(&error),
                        },
                    };
                    self.finish_operation(operation.clone(), outcome);
                    changed = true;
                }
                DefinitionTarget::View { view, cursor } => {
                    let view = *view;
                    let current = self.client_state.focus == view
                        && self.client_state.views[&view].location.buffer == pending.buffer
                        && self
                            .document(pending.buffer)
                            .is_some_and(|text| text.view(view).cursor() == *cursor);
                    if !current {
                        continue;
                    }
                    let result = self.locate_definition(&pending, result).and_then(
                        |(buffer, position, _)| {
                            if buffer != pending.buffer {
                                self.switch_buffer(buffer)?;
                            }
                            self.buffers
                                .get_mut(&buffer)
                                .and_then(Buffer::text)
                                .unwrap()
                                .select_at(view, position, false);
                            Ok(())
                        },
                    );
                    if let Err(error) = result {
                        self.client_state.status = zess_protocol::SessionStatus::from_error(&error);
                    }
                    changed = true;
                }
            }
        }
        changed
    }
}
