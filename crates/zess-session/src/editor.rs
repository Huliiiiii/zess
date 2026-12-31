use std::{
    cell::{Cell, RefCell},
    collections::{BTreeMap, HashMap, HashSet, VecDeque},
    path::{Path, PathBuf},
    rc::Rc,
    sync::Arc,
    time::{Duration, Instant},
};

use anyhow::{Context, Result, bail};
use serde_json::{Value, json};
use smallvec::{SmallVec, smallvec};
use zess_filter::{Case, Filter, Query, QueryKind};
use zess_plugin::CommandContext;
use zess_plugin::command_menu::{
    Completion, CompletionDirection, command_prompt_selection, complete_command,
};
use zess_plugin::{
    BufferId, CommandCount, CommandInvocation, FileSnapshot, HostRequest, IdentityRegistry,
    ItemNavigation, ItemSelection, ItemSelectionSource, KeyScopeId, KeyState, ModeId, Navigation,
    PluginContext, PluginInput, PreviewArea as Rect, PreviewContent, PreviewLayout, PreviewPane,
    QueryChanges, QueryWatch, SelectionChange, SnapshotId, SnapshotPresentation, TextContext,
    ViewId,
};
use zess_plugins::builtin::BuiltinPlugins;
use zess_protocol::{
    SessionStatus,
    workspace_view::{Axis, Direction as ViewDirection},
};
use zess_script::{CommandOutput, KeyResolution, ScriptRuntime};
use zess_services::{NativeServices, Observation};
use zess_text::{
    ClipboardRead, HelixSyntaxProvider, InsertHistory, Registers, SyntaxProvider, TEXT_COMMANDS,
    TextBuffer, TextCommand, TextEffect, TextMode, TextPromptKind,
};
use zess_ui::{Display, DisplayRow, ScrollMode};

mod bindings;
mod commands;
mod configuration;
mod confirmation;
mod context;
mod diff;
mod document;
mod draft;
mod files;
mod git_command;
mod git_patch;
mod items;
mod lsp;
mod navigation;
mod pages;
mod preview;
mod project_history;
mod resources;
#[path = "restart.rs"]
mod restart;
mod review;
mod script;
mod semantic;
mod snapshot;
mod status;
#[cfg(test)]
mod tests;
mod theme;
mod ui;
use commands::{DataCommand, HelpCommand, NativeAction, PromptCommand};
use pages::{PageId, RenderTarget};
use theme::Theme;
use ui::Help;

enum Buffer {
    Text(TextBuffer),
    Data {
        kind: String,
        argument: Value,
        modified: bool,
        text_source: Option<BufferId>,
    },
    Snapshot {
        id: SnapshotId,
        text: TextBuffer,
    },
    PreviewText {
        path: String,
        snapshot: Option<SnapshotId>,
        text: TextBuffer,
    },
    PreviewDiff {
        path: String,
        diff: diff::Diff,
    },
    PreviewRows {
        kind: PreviewRowKind,
        path: String,
        display: Display,
    },
    Items {
        role: ItemsRole,
        kind: String,
        path: String,
        display: Display,
        help_context: Option<ui::HelpContext>,
    },
}

#[derive(PartialEq)]
enum ItemsRole {
    Standalone,
    Preview,
}

#[derive(PartialEq)]
enum PreviewRowKind {
    Content,
    Directory,
    Unsupported,
}

impl PreviewRowKind {
    const fn scope(&self) -> &str {
        match self {
            Self::Directory => "directory",
            Self::Content | Self::Unsupported => "preview",
        }
    }
}

impl Buffer {
    fn plugin_kind(&self) -> Option<&str> {
        match self {
            Self::Data { kind, .. } => Some(kind),
            _ => None,
        }
    }

    const fn is_preview(&self) -> bool {
        matches!(
            self,
            Self::PreviewText { .. }
                | Self::PreviewDiff { .. }
                | Self::PreviewRows { .. }
                | Self::Items {
                    role: ItemsRole::Preview,
                    ..
                }
        )
    }

    const fn text(&mut self) -> Option<&mut TextBuffer> {
        match self {
            Self::Text(text) | Self::Snapshot { text, .. } | Self::PreviewText { text, .. } => {
                Some(text)
            }
            Self::Data { .. }
            | Self::Items { .. }
            | Self::PreviewRows { .. }
            | Self::PreviewDiff { .. } => None,
        }
    }
}

enum LayerContent {
    Draft { purpose: String },
    File,
}

struct LayerAttachment {
    parent: ViewId,
    content: LayerContent,
    presentation: LayerPresentation,
}

#[derive(Clone, Copy, PartialEq)]
enum LayerPresentation {
    Inline,
    Pane,
    Fullscreen,
}

#[derive(Clone)]
enum ItemFilter {
    Text(Filter),
    Delegated(Query),
}

impl ItemFilter {
    const fn query(&self) -> &Query {
        match self {
            Self::Text(filter) => filter.query(),
            Self::Delegated(query) => query,
        }
    }

    const fn is_empty(&self) -> bool {
        self.query().text.is_empty()
    }
}

#[derive(Default)]
struct PluginViewConfiguration {
    initialized_generation: Cell<Option<u64>>,
    initializing_generation: Cell<Option<u64>>,
}

#[derive(Clone)]
struct ViewLocation {
    buffer: BufferId,
    plugin_configuration: Option<Rc<PluginViewConfiguration>>,
    mode: ModeId,
    memories: HashMap<String, Value>,
    filter: ItemFilter,
    options: Value,
    display: Display,
    columns: zess_ui::RowColumns,
    selection: ItemSelection,
    diff_selection: diff::Selection,
    scroll: usize,
    horizontal_scroll: usize,
    scroll_mode: ScrollMode,
}

impl ViewLocation {
    fn set_display(&mut self, display: Display) {
        let unchanged = display.rows_revision.is_some()
            && display.rows_revision == self.display.rows_revision
            && display.column_alignment == self.display.column_alignment;
        if !unchanged {
            self.columns = zess_ui::RowColumns::measure(&display.rows, display.column_alignment);
        }
        self.display = display;
    }

    fn new(buffer: BufferId) -> Self {
        Self {
            buffer,
            plugin_configuration: None,
            mode: ModeId::NORMAL,
            memories: HashMap::new(),
            filter: ItemFilter::Delegated(Query::default()),
            options: json!({}),
            display: Display::default(),
            columns: zess_ui::RowColumns::default(),
            selection: ItemSelection::default(),
            diff_selection: diff::Selection::default(),
            scroll: 0,
            horizontal_scroll: 0,
            scroll_mode: ScrollMode::FollowSelection,
        }
    }
}

#[derive(Default)]
enum KeySequence {
    #[default]
    Idle,
    Prefix {
        keys: Vec<String>,
        matching: KeyState,
    },
}

impl KeySequence {
    fn keys(&self) -> &[String] {
        match self {
            Self::Idle => &[],
            Self::Prefix { keys, .. } => keys,
        }
    }

    fn clear(&mut self) {
        *self = Self::Idle;
    }

    fn synchronize(&mut self, runtime: &ScriptRuntime, scopes: &[KeyScopeId], mode: ModeId) {
        if let Self::Prefix { matching, .. } = self
            && runtime.with_keymap(|keymap| keymap.synchronize_ids(matching, scopes, mode))
        {
            self.clear();
        }
    }

    fn advance(
        &mut self,
        runtime: &ScriptRuntime,
        scopes: &[KeyScopeId],
        mode: ModeId,
        key: &str,
    ) -> (KeyResolution<CommandInvocation>, Self) {
        let previous = std::mem::take(self);
        let mut matching = match &previous {
            Self::Idle => KeyState::default(),
            Self::Prefix { matching, .. } => matching.clone(),
        };
        let context = matching.clone();
        let resolution = runtime.with_keymap(|keymap| {
            keymap
                .advance_binding_ids(&mut matching, scopes, mode, key)
                .map(|binding| {
                    CommandInvocation {
                        name: binding.command,
                        argument: binding.argument,
                    }
                    .into_owned()
                })
        });
        let previous = if matching.shares_context(&context) {
            previous
        } else {
            Self::Idle
        };
        if matches!(resolution, KeyResolution::Prefix) {
            let mut keys = previous.keys().to_vec();
            keys.push(key.into());
            *self = Self::Prefix { keys, matching };
        }
        (resolution, previous)
    }
}

struct ClipboardReadRequest {
    id: u64,
    view: ViewId,
    buffer: BufferId,
    operation: ClipboardRead,
    operation_id: Option<String>,
}

enum RegisterInput {
    None,
    Selecting,
    Selected(char),
}

enum PluginArgument {
    Value(Value),
    QueryChanges(QueryChanges),
    Resource(zess_plugin::ResourceArgument),
}

impl PluginArgument {
    fn into_input(
        self,
    ) -> (
        Value,
        Option<QueryChanges>,
        Option<zess_plugin::ResourceArgument>,
    ) {
        match self {
            Self::Value(argument) => (argument, None, None),
            Self::QueryChanges(changes) => (Value::Null, Some(changes), None),
            Self::Resource(argument) => (Value::Null, None, Some(argument)),
        }
    }
}

impl From<Value> for PluginArgument {
    fn from(value: Value) -> Self {
        Self::Value(value)
    }
}

struct View {
    id: ViewId,
    location: ViewLocation,
    viewport_width: usize,
    viewport_height: usize,
    count: CommandCount,
    register: RegisterInput,
    jump: Option<zess_ui::ItemJump>,
    return_to: Option<pages::FocusTarget>,
    wake_at: Option<Instant>,
    preview_area: Option<Rect>,
    observations: Vec<(QueryWatch, Observation)>,
    context_refresh_pending: bool,
}

impl View {
    fn new(id: ViewId, buffer: BufferId) -> Self {
        Self {
            id,
            location: ViewLocation::new(buffer),
            viewport_width: 0,
            viewport_height: 0,
            count: CommandCount::default(),
            register: RegisterInput::None,
            jump: None,
            return_to: None,
            wake_at: None,
            preview_area: None,
            observations: Vec::new(),
            context_refresh_pending: false,
        }
    }

    fn replace_location(&mut self, next: ViewLocation) -> ViewLocation {
        self.wake_at = None;
        self.observations.clear();
        self.context_refresh_pending = false;
        self.count.clear();
        self.register = RegisterInput::None;
        self.jump = None;
        std::mem::replace(&mut self.location, next)
    }
}

type Layout = zess_protocol::workspace_view::layout::Layout<PageId>;

enum MiniBufferInput {
    Text,
    Query(QueryKind),
}

struct FilterCheckpoint {
    filter: ItemFilter,
    selection: ItemSelection,
    scroll: usize,
    first_item: Option<(String, usize)>,
    scroll_mode: ScrollMode,
}

impl FilterCheckpoint {
    fn capture(location: &ViewLocation) -> Self {
        let first_item = location
            .display
            .rows
            .iter()
            .skip(location.scroll)
            .enumerate()
            .find(|(_, row)| !row.id.is_empty())
            .map(|(offset, row)| (row.id.clone(), offset));
        Self {
            filter: location.filter.clone(),
            selection: location.selection.clone(),
            scroll: location.scroll,
            first_item,
            scroll_mode: location.scroll_mode,
        }
    }

    fn restore_position(&self, view: &mut View) {
        view.location.selection.clone_from(&self.selection);
        view.reconcile_selection();
        view.location.scroll = self
            .first_item
            .as_ref()
            .and_then(|(id, offset)| {
                let row = view
                    .location
                    .display
                    .rows
                    .iter()
                    .position(|row| &row.id == id)?;
                Some(row.saturating_sub(*offset))
            })
            .unwrap_or(self.scroll);
        view.location.scroll_mode = self.scroll_mode;
    }
}

#[expect(
    clippy::large_enum_variant,
    reason = "Each client has one active prompt, which can own the filter checkpoint inline until the edit is accepted or cancelled."
)]
enum PromptKind {
    Command,
    Confirm {
        command: confirmation::PendingCommand,
        operation_id: Option<String>,
    },
    WorkspaceSearch,
    Text(TextPromptKind),
    DiffSearch(diff::Search),
    Filter {
        kind: QueryKind,
        checkpoint: FilterCheckpoint,
    },
    MiniBuffer {
        purpose: String,
        confirmation: Option<String>,
        key_scope: Option<KeyScopeId>,
        input: MiniBufferInput,
    },
}

fn layer_result(purpose: &str, text: &str, cancelled: bool, confirmation: Option<&str>) -> Value {
    let mut result = json!({ "purpose": purpose, "text": text, "cancelled": cancelled });
    if let Some(confirmation) = confirmation {
        result["confirmation"] = Value::String(confirmation.into());
    }
    result
}

struct PromptTarget {
    view: ViewId,
    buffer: BufferId,
}

struct Prompt {
    kind: PromptKind,
    text: String,
    target: PromptTarget,
    completion: Option<Completion>,
    cursor: usize,
    error: Option<String>,
}

impl Prompt {
    const fn is_command_confirmation(&self) -> bool {
        matches!(self.kind, PromptKind::Confirm { .. })
    }

    const fn is_confirmation(&self) -> bool {
        matches!(
            self.kind,
            PromptKind::Confirm { .. }
                | PromptKind::MiniBuffer {
                    confirmation: Some(_),
                    ..
                }
        )
    }

    fn insert_text(&mut self, value: &str) {
        let single_line;
        let value = if value.contains(['\r', '\n']) {
            single_line = value.replace("\r\n", "\n").replace(['\r', '\n'], " ");
            &single_line
        } else {
            value
        };
        self.completion = None;
        self.error = None;
        self.text.insert_str(self.cursor, value);
        self.cursor += value.len();
    }

    fn edit(&mut self, command: PromptCommand) {
        match command {
            PromptCommand::DeleteBackward => {
                self.error = None;
                if self.cursor > 0 {
                    let start = self.text[..self.cursor]
                        .char_indices()
                        .last()
                        .map_or(0, |(index, _)| index);
                    self.text.drain(start..self.cursor);
                    self.cursor = start;
                }
                self.completion = None;
            }
            PromptCommand::Clear => {
                self.error = None;
                self.text.clear();
                self.cursor = 0;
                self.completion = None;
            }
            PromptCommand::MoveLeft => {
                self.cursor = self.text[..self.cursor]
                    .char_indices()
                    .last()
                    .map_or(0, |(index, _)| index);
            }
            PromptCommand::MoveRight => {
                self.cursor += self.text[self.cursor..]
                    .chars()
                    .next()
                    .map_or(0, char::len_utf8);
            }
            PromptCommand::MoveHome => self.cursor = 0,
            PromptCommand::MoveEnd => self.cursor = self.text.len(),
            PromptCommand::DeleteForward => {
                self.error = None;
                self.completion = None;
                let end = self.cursor
                    + self.text[self.cursor..]
                        .chars()
                        .next()
                        .map_or(0, char::len_utf8);
                self.text.drain(self.cursor..end);
            }
            PromptCommand::ToggleGlob | PromptCommand::ToggleRegex => {
                if let Some((kind, _)) = self.query() {
                    let next = match command {
                        PromptCommand::ToggleGlob => zess_filter::QueryKind::Glob,
                        _ => zess_filter::QueryKind::Regex,
                    };
                    let next = if kind == next {
                        zess_filter::QueryKind::Plain
                    } else {
                        next
                    };
                    match &mut self.kind {
                        PromptKind::Filter { kind, .. }
                        | PromptKind::MiniBuffer {
                            input: MiniBufferInput::Query(kind),
                            ..
                        } => *kind = next,
                        _ => unreachable!(),
                    }
                    self.error = None;
                    self.completion = None;
                }
            }
            _ => {}
        }
    }

    fn query(&self) -> Option<(zess_filter::QueryKind, &str)> {
        match &self.kind {
            PromptKind::Filter { kind, .. }
            | PromptKind::MiniBuffer {
                input: MiniBufferInput::Query(kind),
                ..
            } => Some((*kind, &self.text)),
            _ => None,
        }
    }
}

#[derive(Default)]
struct ClientState {
    fs_revision: u64,
    review_revision: u64,
    plugin_revision: u64,
    review_drafts: Option<review::ReviewDrafts>,
    source_jump: Option<review::PendingJump>,
    resources: resources::Subscriptions,
    client_workspace: zess_protocol::ClientWorkspace,
    stack_documents: HashSet<BufferId>,
    open_drafts: HashSet<BufferId>,
    client_actions: Vec<zess_protocol::ClientAction>,
    directory_discovery: Option<zess_services::GitDiscoveryTask>,
    views: pages::Store,
    layout: Option<Layout>,
    focus: ViewId,
    last_text: Option<BufferId>,
    git_patch: Option<git_patch::PendingPatch>,
    git_command: Option<git_command::PendingGitCommand>,
    pending_diff_source: Option<preview::PendingDiffSource>,
    prompt: Option<Prompt>,
    help: Option<Help>,
    key_sequence: KeySequence,
    clipboard_writes: Vec<String>,
    primary_clipboard_writes: Vec<String>,
    clipboard_read: Option<ClipboardReadRequest>,
    status: SessionStatus,
    width: u16,
    height: u16,
    current_operation: Option<String>,
    pending_operations: HashSet<String>,
    lsp: lsp::ClientRequests,
    operation_outcome: Option<zess_protocol::CommandOutcome>,
    operation_completions: Vec<(String, zess_protocol::CommandOutcome)>,
    client_config_generation: u64,
    client_replica: Option<u64>,
    registers: Registers,
    insert_history: InsertHistory,
}

impl ClientState {
    fn forget_buffer(
        &mut self,
        buffer: BufferId,
        replacement: BufferId,
        text_replacement: Option<BufferId>,
    ) {
        let pages: Vec<_> = self.views.pages().map(|page| page.main.id).collect();
        for page in pages {
            self.views
                .navigation_mut(page)
                .replace_buffer(buffer, replacement);
        }
        self.client_workspace.buffers.retain(|id| *id != buffer);
        self.client_actions.retain(|action| !matches!(action.kind, zess_protocol::ClientActionKind::Close { buffer_id, .. } if buffer_id == buffer));
        if self.last_text == Some(buffer) {
            self.last_text = text_replacement;
        }
    }

    fn replace_scratch(&mut self, buffer: BufferId, replacement: BufferId, text: &mut TextBuffer) {
        for (id, view) in self.views.iter_mut() {
            if view.location.buffer == buffer {
                view.replace_location(ViewLocation::new(replacement));
                text.ensure_view(id);
            }
        }
        if self.client_workspace.current == Some(buffer) {
            self.client_workspace
                .apply(&zess_protocol::ClientActionKind::Open {
                    buffer_id: replacement,
                });
            self.client_workspace.current = Some(replacement);
        }
        self.client_actions.retain(|action| !matches!(action.kind, zess_protocol::ClientActionKind::Open { buffer_id } | zess_protocol::ClientActionKind::Activate { buffer_id } if buffer_id == buffer));
    }
}

/// A session belongs to the server, independently of its terminal connections.
pub struct Session {
    syntax_provider: Arc<dyn SyntaxProvider>,
    language_servers: lsp::LanguageServers,
    project_history: project_history::ProjectHistory,
    file_watches: BTreeMap<BufferId, files::FileWatch>,
    result_documents: HashMap<BufferId, u64>,
    pub(crate) restored_view: Option<zess_protocol::workspace_view::WorkspaceView>,
    workspace: PathBuf,
    name: Option<String>,
    config: Option<PathBuf>,
    services: Rc<RefCell<NativeServices>>,
    scripts: Option<ScriptRuntime>,
    identities: IdentityRegistry,
    builtins: BuiltinPlugins,
    configured_theme: Theme,
    theme_override: Option<Theme>,
    generation: u64,
    buffers: BTreeMap<BufferId, Buffer>,
    next_id: u64,
    exiting: bool,
    client_state: ClientState,
    active_client: Option<String>,
    parked_clients: HashMap<String, ClientState>,
    detached_reviews: VecDeque<review::ReviewDrafts>,
    deferred_page_editors: VecDeque<review::DeferredPageEditor>,
    drafts: draft::Drafts,
}

fn private_buffer(
    views: &pages::Store,
    resources: &resources::Subscriptions,
    id: BufferId,
) -> bool {
    resources.fullscreen_documents.contains(&id)
        || resources.comparison_documents.contains(&id)
        || views
            .values()
            .any(|view| view.location.buffer == id && views.layer_content(view.id).is_some())
        || views.pages().any(|page| {
            page.navigation.plugin.as_ref().is_some_and(|plugin| {
                plugin.buffers.contains(&id)
                    || (plugin.origin.buffer == id
                        && matches!(views.layer_content(page.main.id), Some(LayerContent::File)))
            })
        })
}

pub(crate) struct SharedChanges {
    review_revision: u64,
    plugin_revision: u64,
    plugin_errors: Vec<zess_error::ErrorReport>,
    filesystem: u64,
    file_changed: bool,
    syntax_changed: bool,
    language_servers_changed: bool,
    watch_error: Option<anyhow::Error>,
}

impl Session {
    pub fn new(workspace: PathBuf, files: &[PathBuf], config: Option<PathBuf>) -> Result<Self> {
        let services = NativeServices::new(&workspace)?;
        Self::with_services(workspace, files, config, services)
    }

    pub fn with_services(
        workspace: PathBuf,
        files: &[PathBuf],
        config: Option<PathBuf>,
        services: NativeServices,
    ) -> Result<Self> {
        let syntax_provider = Arc::new(HelixSyntaxProvider::with_config(
            Arc::new(zess_platform::NativePlatform),
            services.file_system(),
            config.as_deref(),
        ));
        let mut session =
            Self::with_capabilities(workspace, files, config, services, syntax_provider.clone())?;
        if let Some(error) = syntax_provider.configuration_error() {
            session
                .client_state
                .status
                .errors
                .push(zess_error::ErrorReport::capture(error));
        }
        Ok(session)
    }

    #[expect(
        clippy::needless_pass_by_value,
        reason = "preserves the constructor's owned path interface while resolving it through the injected filesystem"
    )]
    pub fn with_capabilities(
        workspace: PathBuf,
        files: &[PathBuf],
        config: Option<PathBuf>,
        services: NativeServices,
        syntax_provider: Arc<dyn SyntaxProvider>,
    ) -> Result<Self> {
        let filesystem = services.file_system();
        let workspace = filesystem
            .canonicalize(&workspace)
            .context("open workspace")?;
        let services = Rc::new(RefCell::new(services));
        let mut session = Self {
            syntax_provider,
            language_servers: lsp::LanguageServers::default(),
            project_history: project_history::ProjectHistory::default(),
            file_watches: BTreeMap::new(),
            result_documents: HashMap::new(),
            restored_view: None,
            workspace,
            name: None,
            config,
            builtins: BuiltinPlugins::new(services.clone()),
            services,
            scripts: None,
            identities: IdentityRegistry::default(),
            configured_theme: Theme::default(),
            theme_override: None,
            generation: 0,
            buffers: BTreeMap::new(),
            next_id: 1,
            exiting: false,
            active_client: None,
            parked_clients: HashMap::new(),
            detached_reviews: VecDeque::new(),
            deferred_page_editors: VecDeque::new(),
            drafts: draft::Drafts::default(),
            client_state: ClientState {
                width: 80,
                height: 24,
                ..ClientState::default()
            },
        };

        if let Err(error) = session.reload() {
            match session.build_runtime(false) {
                Ok(runtime) => session.scripts = Some(runtime),
                Err(default_error) => {
                    session
                        .client_state
                        .status
                        .errors
                        .push(zess_error::ErrorReport::capture(
                            &default_error.context("defaults failed"),
                        ));
                }
            }
            session
                .client_state
                .status
                .errors
                .push(zess_error::ErrorReport::capture(&error));
        }

        let (directory, files) = match files.split_first() {
            Some((path, files))
                if filesystem
                    .metadata(&session.absolute(path))
                    .is_ok_and(|entry| entry.is_dir()) =>
            {
                (Some(path), files)
            }
            _ => (None, files),
        };
        if files.is_empty() {
            let buffer = session.add_buffer(Buffer::Text(TextBuffer::with_capabilities(
                "",
                filesystem,
                session.syntax_provider.clone(),
            )));
            session.add_initial_view(buffer);
        } else {
            for path in files {
                let buffer = session.load_file(path)?;
                if session.client_state.layout.is_none() {
                    session.add_initial_view(buffer);
                }
            }
        }
        session.client_state.client_workspace.buffers = session
            .buffers
            .iter()
            .filter_map(|(&id, buffer)| matches!(buffer, Buffer::Text(_)).then_some(id))
            .collect();
        session.client_state.client_workspace.current = Some(
            session.client_state.views[&session.client_state.focus]
                .location
                .buffer,
        );

        if let Some(path) = directory {
            session.open_directory(path)?;
        }

        Ok(session)
    }

    pub(crate) fn select_client(&mut self, client: &str, restore_buffer: Option<BufferId>) {
        if self.active_client.as_deref() == Some(client) {
            return;
        }
        let Some(previous) = self.active_client.replace(client.to_owned()) else {
            self.client_state.client_replica = Some(self.id());
            return;
        };
        let parked = self.parked_clients.remove(client);
        let new_client = parked.is_none();
        let previous_state = std::mem::replace(&mut self.client_state, parked.unwrap_or_default());
        self.parked_clients.insert(previous, previous_state);
        if new_client {
            self.client_state.client_replica = Some(self.id());
            self.client_state.width = 80;
            self.client_state.height = 24;
            self.client_state.client_config_generation = self.generation;
            self.client_state.client_workspace.buffers = self
                .buffers
                .iter()
                .filter_map(|(&id, buffer)| match buffer {
                    Buffer::Text(text)
                        if (restore_buffer == Some(id)
                            || (text.path().is_some()
                                && !self.result_documents.contains_key(&id)))
                            && self.is_switchable_buffer(id) =>
                    {
                        Some(id)
                    }
                    _ => None,
                })
                .collect();
            let buffer = restore_buffer
                .filter(|id| self.client_state.client_workspace.buffers.contains(id))
                .or_else(|| self.client_state.client_workspace.buffers.first().copied())
                .unwrap_or_else(|| {
                    let id = self.add_scratch_buffer();
                    self.client_state.client_workspace.buffers.push(id);
                    id
                });
            self.client_state.client_workspace.current = Some(buffer);
            self.add_initial_view(buffer);
        }
        for buffer in self.buffers.values_mut() {
            if let Some(text) = buffer.text() {
                text.set_registers(self.client_state.registers.clone());
                text.set_insert_history(self.client_state.insert_history.clone());
            }
        }
    }

    fn retained_by_other_client(&self, buffer: BufferId) -> bool {
        self.parked_clients.values().any(|client| {
            client.views.references_buffer(buffer)
                || client.stack_documents.contains(&buffer)
                || client.resources.holds_result_document(buffer)
                || client.client_workspace.buffers.contains(&buffer)
                || client.client_actions.iter().any(|action| {
                    matches!(
                        action.kind,
                        zess_protocol::ClientActionKind::Open { buffer_id }
                            | zess_protocol::ClientActionKind::Activate { buffer_id }
                            if buffer_id == buffer
                    )
                })
        })
    }

    pub(crate) fn document_visible_to_client(&self, buffer: BufferId) -> bool {
        if self.drafts.contains(buffer) {
            return self.client_state.open_drafts.contains(&buffer);
        }
        !self
            .parked_clients
            .values()
            .any(|client| private_buffer(&client.views, &client.resources, buffer))
    }

    pub fn resize(&mut self, width: u16, height: u16) {
        self.client_state.width = width.clamp(10, 1000);
        self.client_state.height = height.clamp(3, 500);

        if let Some(view) = self.client_state.views.get_mut(&self.client_state.focus) {
            view.jump = None;
        }
    }

    pub const fn exiting(&self) -> bool {
        self.exiting
    }

    fn request_stop(&mut self, force: bool) -> Result<()> {
        anyhow::ensure!(
            force || !self.modified(),
            "unsaved changes; save or publish them first or stop with force"
        );
        self.exiting = true;
        Ok(())
    }

    pub fn workspace(&self) -> &Path {
        &self.workspace
    }

    pub(crate) fn config_path(&self) -> Option<&Path> {
        self.config.as_deref()
    }

    pub fn name(&self) -> Option<&str> {
        self.name.as_deref()
    }

    pub fn set_name(&mut self, name: String) {
        self.name = Some(name);
    }

    pub fn modified(&self) -> bool {
        self.has_non_document_changes()
            || self
                .buffers
                .values()
                .any(|buffer| matches!(buffer, Buffer::Text(text) if text.modified()))
    }

    fn has_non_document_changes(&self) -> bool {
        self.drafts.modified(&self.buffers)
            || !self.deferred_page_editors.is_empty()
            || self.client_state.has_review_drafts()
            || self.other_review_drafts()
            || self.client_state.resources.modified()
            || self
                .parked_clients
                .values()
                .any(|client| client.resources.modified())
            || self
                .buffers
                .values()
                .any(|buffer| matches!(buffer, Buffer::Data { modified: true, .. }))
    }

    pub fn on_client_exit(&self) -> zess_plugin::OnClientExit {
        self.scripts
            .as_ref()
            .map_or_default(ScriptRuntime::on_client_exit)
    }

    fn syntax_ready_for_context(&mut self, source: Option<BufferId>, fields: &[String]) -> bool {
        !fields.iter().any(|field| field == "text.symbols")
            || source
                .and_then(|buffer| self.buffers.get_mut(&buffer))
                .and_then(Buffer::text)
                .is_none_or(TextBuffer::poll_outline_syntax)
    }

    fn refresh_context_plugin(&mut self, id: ViewId) -> Result<bool> {
        let Buffer::Data {
            kind, text_source, ..
        } = &self.buffers[&self.client_state.views[&id].location.buffer]
        else {
            return Ok(false);
        };
        let source = *text_source;
        let fields = self
            .scripts
            .as_ref()
            .map_or_default(|scripts| scripts.context_fields(kind, "refresh"));
        let ready = self.syntax_ready_for_context(source, &fields);
        self.client_state
            .views
            .get_mut(&id)
            .unwrap()
            .context_refresh_pending = !ready;
        if ready && fields.iter().any(|field| field.starts_with("text.")) {
            self.dispatch(id, "refresh", Value::Null)?;
            return Ok(true);
        }
        Ok(false)
    }

    pub fn tick(&mut self) -> bool {
        let outputs = self.poll_plugin_operations();
        let operations_changed = !outputs.is_empty();
        for output in outputs {
            self.apply_plugin_operation(output);
        }
        let changes = self.poll_shared_changes();
        self.tick_client(&changes) || operations_changed
    }

    pub(crate) fn poll_plugin_operations(&mut self) -> Vec<zess_plugin::PluginOutput> {
        self.scripts
            .as_mut()
            .map_or_default(ScriptRuntime::poll_operations)
    }

    pub(crate) fn apply_plugin_operation(&mut self, output: zess_plugin::PluginOutput) {
        let mut completions = output.completed_operations;
        for request in output.requests {
            let result = match request {
                HostRequest::Message { text } => {
                    self.client_state.status = text.into();
                    Ok(())
                }
                HostRequest::Error { error } => {
                    self.client_state.status = error.into();
                    Ok(())
                }
                HostRequest::Yank { values, register } => {
                    self.yank(values, register.unwrap_or('"'))
                }
                _ => Err(anyhow::anyhow!("background operation requires a view")),
            };
            if let Err(error) = result {
                for completion in &mut completions {
                    completion.result = zess_plugin::OperationResult::Failed {
                        error: zess_error::ErrorReport::capture(&error),
                    };
                }
                self.client_state.status = SessionStatus::from_error(&error.context("operation"));
                break;
            }
        }
        self.complete_operations(completions);
    }

    pub(crate) fn poll_shared_changes(&mut self) -> SharedChanges {
        let watch_error = self
            .services
            .borrow_mut()
            .poll_changes()
            .context("workspace watcher")
            .err();
        let file_changed = self.poll_file_changes();
        let language_servers_changed = self.poll_language_servers();
        let mut syntax_changed = false;
        for buffer in self.buffers.values_mut() {
            if let Some(text) = buffer.text() {
                syntax_changed |= text.poll_syntax();
            }
        }
        let (plugin_revision, plugin_errors) = self.scripts.as_mut().map_or_default(|runtime| {
            runtime.refresh_notifications();
            let errors = runtime
                .take_event_errors()
                .into_iter()
                .map(zess_error::ErrorReport::message)
                .collect();
            (runtime.state_revision(), errors)
        });
        SharedChanges {
            plugin_revision,
            plugin_errors,
            filesystem: self.services.borrow().fs_revision(),
            review_revision: self.builtins.review.borrow().revision(),
            file_changed,
            syntax_changed,
            language_servers_changed,
            watch_error,
        }
    }

    pub(crate) fn tick_client(&mut self, shared: &SharedChanges) -> bool {
        let language_requests_completed = self.complete_language_requests();
        let config_changed = self.client_state.client_config_generation != self.generation;
        if config_changed {
            self.client_state.client_config_generation = self.generation;
            let refresh = self.refresh_client_config();
            if let Err(error) = refresh {
                self.client_state.status =
                    SessionStatus::from_error(&error.context("configuration refresh"));
            }
        }
        if let Some(error) = &shared.watch_error {
            self.client_state.status = SessionStatus::from_error(error);
        }
        if shared.file_changed
            && let Err(error) = self.refresh_context_plugins()
        {
            self.client_state.status = SessionStatus::from_error(&error.context("context plugin"));
        }
        let directory_changed = self.poll_directory_page();
        let patch_changed = self.poll_git_patch();
        let git_command_changed = self.poll_git_command();
        let source_changed = self.poll_diff_source();
        let mut syntax_changed = shared.syntax_changed;
        let pending = self
            .client_state
            .views
            .iter()
            .filter_map(|(&id, view)| view.context_refresh_pending.then_some(id))
            .collect::<Vec<_>>();
        for id in pending {
            if self.client_state.views.get(&id).is_some() {
                match self.refresh_context_plugin(id) {
                    Ok(refreshed) => syntax_changed |= refreshed,
                    Err(error) => {
                        self.client_state.status =
                            SessionStatus::from_error(&error.context("context plugin"));
                        syntax_changed = true;
                    }
                }
            }
        }
        let geometry_changed = self.update_plugin_geometry();
        let filesystem_changed = shared.filesystem != self.client_state.fs_revision;
        self.client_state.fs_revision = shared.filesystem;
        let review_changed = shared.review_revision != self.client_state.review_revision;
        self.client_state.review_revision = shared.review_revision;
        self.poll_source_jump();
        self.tick_resources(filesystem_changed, review_changed);
        let previous = std::mem::replace(
            &mut self.client_state.plugin_revision,
            shared.plugin_revision,
        );
        let plugins_changed = previous != shared.plugin_revision;
        if plugins_changed {
            self.refresh_plugin_views(previous);
        }
        self.client_state
            .status
            .errors
            .extend_from_slice(&shared.plugin_errors);
        let notified = self.notify_filesystem_changes(filesystem_changed);
        let now = Instant::now();
        let due = self
            .client_state
            .views
            .iter()
            .filter_map(|(&id, view)| match view.wake_at {
                Some(when) if when <= now => Some(id),
                _ => None,
            })
            .collect::<Vec<_>>();
        for id in &due {
            self.client_state.views.get_mut(id).unwrap().wake_at = None;
            if let Err(error) = self.dispatch(*id, "tick", Value::Null) {
                self.client_state.status = SessionStatus::from_error(&error.context("plugin task"));
            }
        }
        std::mem::take(&mut self.client_state.resources.workspace_changed)
            || config_changed
            || geometry_changed
            || directory_changed
            || patch_changed
            || git_command_changed
            || source_changed
            || syntax_changed
            || shared.language_servers_changed
            || language_requests_completed
            || shared.watch_error.is_some()
            || shared.file_changed
            || filesystem_changed
            || review_changed
            || plugins_changed
            || !shared.plugin_errors.is_empty()
            || notified
            || !due.is_empty()
    }

    fn refresh_plugin_views(&mut self, since: u64) {
        let Some(runtime) = &self.scripts else { return };
        let views = self
            .client_state
            .views
            .iter()
            .filter_map(|(&id, view)| {
                let Buffer::Data { kind, .. } = &self.buffers[&view.location.buffer] else {
                    return None;
                };
                runtime.page_changed_since(kind, since).then_some(id)
            })
            .collect::<Vec<_>>();
        for id in views {
            if let Err(error) = self.dispatch(id, "refresh", Value::Null) {
                self.client_state.status =
                    SessionStatus::from_error(&error.context("plugin refresh"));
            }
        }
    }

    fn notify_filesystem_changes(&mut self, filesystem_changed: bool) -> bool {
        let mut notifications = Vec::new();
        for (id, view) in self.client_state.views.iter_mut() {
            let Buffer::Data { kind, .. } = &self.buffers[&view.location.buffer] else {
                continue;
            };
            let mut queries = Vec::new();
            for (query, observation) in &mut view.observations {
                if observation.changed() {
                    queries.push(query.clone());
                }
            }
            let refresh_all = if filesystem_changed && let Some(runtime) = &self.scripts {
                let fields = runtime.context_fields(kind, "fs_changed");
                fields.iter().any(|field| field == "fs.revision")
            } else {
                false
            };
            if refresh_all || !queries.is_empty() {
                notifications.push((id, refresh_all, queries));
            }
        }
        let notified = !notifications.is_empty();
        for (id, refresh_all, queries) in notifications {
            let changes = if refresh_all {
                QueryChanges::All
            } else {
                QueryChanges::Watched(queries.clone())
            };
            match self.dispatch(id, "fs_changed", PluginArgument::QueryChanges(changes)) {
                Ok(()) => {
                    if let Some(view) = self.client_state.views.get_mut(&id) {
                        for (query, observation) in &mut view.observations {
                            if queries.contains(query) {
                                observation.acknowledge();
                            }
                        }
                    }
                }
                Err(error) => {
                    self.client_state.status =
                        SessionStatus::from_error(&error.context("filesystem refresh"));
                }
            }
        }
        notified
    }

    pub fn open_paths(&mut self, paths: &[String]) {
        let filesystem = self.services.borrow().file_system();
        let (directory, paths) = match paths.split_first() {
            Some((path, paths))
                if filesystem
                    .metadata(&self.absolute(Path::new(path)))
                    .is_ok_and(|entry| entry.is_dir()) =>
            {
                (Some(path), paths)
            }
            _ => (None, paths),
        };
        // Keep the directory page focused after loading any accompanying files.
        for path in paths.iter().chain(directory) {
            let result = (|| -> Result<()> {
                let path = Path::new(path);
                if filesystem
                    .metadata(&self.absolute(path))
                    .is_ok_and(|entry| entry.is_dir())
                {
                    self.open_directory(path)
                } else {
                    while self
                        .client_state
                        .views
                        .parent(self.client_state.focus)
                        .is_some()
                    {
                        self.close_view(false)?;
                    }
                    let buffer = self.load_file(path)?;
                    self.switch_buffer(buffer)
                }
            })();
            if let Err(error) = result {
                self.client_state
                    .status
                    .errors
                    .push(zess_error::ErrorReport::capture(&error));
                break;
            }
        }
    }

    const fn id(&mut self) -> u64 {
        let id = self.next_id;
        self.next_id += 1;
        id
    }

    fn add_buffer(&mut self, mut buffer: Buffer) -> BufferId {
        if let Some(text) = buffer.text() {
            text.set_registers(self.client_state.registers.clone());
            text.set_insert_history(self.client_state.insert_history.clone());
        }
        let id = self.id();
        self.buffers.insert(id, buffer);
        id
    }

    fn add_initial_view(&mut self, buffer: BufferId) {
        self.client_state.focus = self.create_page(buffer);
        self.client_state.layout = Some(Layout::Leaf(
            self.client_state.views.page_id(self.client_state.focus),
        ));
        self.remember_text();
    }

    fn remember_text(&mut self) {
        let previous = self.client_state.last_text;
        if let Some(view) = self.client_state.views.get(&self.client_state.focus)
            && self.client_state.views.layer_content(view.id).is_none()
            && matches!(
                self.buffers.get(&view.location.buffer),
                Some(Buffer::Text(_))
            )
        {
            self.client_state.last_text = Some(view.location.buffer);
        }
        if previous != self.client_state.last_text
            && let Err(error) = self.refresh_context_plugins()
        {
            self.client_state.status = SessionStatus::from_error(&error.context("context plugin"));
        }
    }

    fn absolute(&self, path: &Path) -> PathBuf {
        if path.is_absolute() {
            path.to_owned()
        } else {
            self.workspace.join(path)
        }
    }

    fn is_switchable_buffer(&self, id: BufferId) -> bool {
        !self.drafts.contains(id)
            && self
                .buffers
                .get(&id)
                .is_some_and(|buffer| !buffer.is_preview())
            && !private_buffer(&self.client_state.views, &self.client_state.resources, id)
            && self.document_visible_to_client(id)
    }

    fn document_path(&self, path: &Path) -> PathBuf {
        let path = self.absolute(path);
        let filesystem = self.services.borrow().file_system();
        filesystem
            .canonicalize(&path)
            .or_else(|error| {
                if error.kind() == std::io::ErrorKind::NotFound
                    && let (Some(parent), Some(name)) = (path.parent(), path.file_name())
                {
                    return Ok(filesystem.canonicalize(parent)?.join(name));
                }
                Err(error)
            })
            .unwrap_or(path)
    }

    fn workspace_document_at(&self, path: &Path) -> Option<BufferId> {
        self.buffers.iter().find_map(|(&id, buffer)| {
            let Buffer::Text(text) = buffer else {
                return None;
            };
            (text.path() == Some(path) && self.is_switchable_buffer(id)).then_some(id)
        })
    }

    fn load_file(&mut self, path: &Path) -> Result<BufferId> {
        let path = self.document_path(path);
        self.workspace_document_at(&path)
            .map_or_else(|| self.open_file_buffer(&path), Ok)
    }

    fn add_scratch_buffer(&mut self) -> BufferId {
        let text = TextBuffer::with_capabilities(
            "",
            self.services.borrow().file_system(),
            self.syntax_provider.clone(),
        );
        self.add_buffer(Buffer::Text(text))
    }

    fn register_workspace_buffer(&mut self, buffer_id: BufferId) {
        if !self
            .projected_client_workspace()
            .buffers
            .contains(&buffer_id)
        {
            let id = self.id();
            self.client_state
                .client_actions
                .push(zess_protocol::ClientAction {
                    id,
                    kind: zess_protocol::ClientActionKind::Open { buffer_id },
                });
        }
    }

    fn open_workspace_document(&mut self, path: Option<&Path>) -> Result<BufferId> {
        let buffer = match path {
            Some(path) => self.load_file(path)?,
            None => self.add_scratch_buffer(),
        };
        self.register_workspace_buffer(buffer);
        Ok(buffer)
    }

    fn open_directory(&mut self, path: &Path) -> Result<()> {
        let path = self
            .services
            .borrow()
            .file_system()
            .canonicalize(&self.absolute(path))
            .context("open directory")?;
        let path = path
            .strip_prefix(&self.workspace)
            .context("directory must remain within the session workspace")?;
        self.client_state.directory_discovery = None;
        if path.as_os_str().is_empty()
            && self.scripts.as_ref().is_some_and(|runtime| {
                runtime.editor_options().directory_page == zess_plugin::DirectoryPage::Git
            })
        {
            self.client_state.directory_discovery =
                Some(self.services.borrow_mut().start_git_discovery()?);
        } else {
            let source = zess_protocol::resource::PageSource {
                kind: "files".into(),
                argument: json!({"path": zess_platform::slash_separated_path(&path.to_string_lossy())}),
            };
            self.request_directory_page(zess_protocol::ClientActionKind::OpenPage { source });
        }
        Ok(())
    }

    fn poll_directory_page(&mut self) -> bool {
        let Some(result) = self
            .client_state
            .directory_discovery
            .as_ref()
            .and_then(zess_services::GitDiscoveryTask::poll)
        else {
            return false;
        };
        self.client_state.directory_discovery = None;
        match result {
            Ok(in_worktree) => {
                let page = if in_worktree {
                    zess_plugin::DirectoryPage::Git
                } else {
                    zess_plugin::DirectoryPage::Files
                };
                self.request_directory_page(zess_protocol::ClientActionKind::OpenDirectoryPage {
                    page,
                });
            }
            Err(error) => self
                .client_state
                .status
                .errors
                .push(zess_error::ErrorReport::capture(&error)),
        }
        true
    }

    fn request_directory_page(&mut self, kind: zess_protocol::ClientActionKind) {
        let id = self.id();
        self.client_state
            .client_actions
            .push(zess_protocol::ClientAction { id, kind });
    }

    fn switch_buffer(&mut self, buffer: BufferId) -> Result<()> {
        self.switch_buffer_with(self.client_state.focus, buffer, Value::Null)
    }

    fn ensure_buffer_switch_allowed(&self, view: ViewId) -> Result<()> {
        self.ensure_focus_allowed(view)?;
        let source = match &self.client_state.help {
            Some(help) if help.view == view => self
                .client_state
                .views
                .resolve_focus(help.source)
                .unwrap_or(view),
            _ => view,
        };
        let source = self.preview_source(source).unwrap_or(source);
        if self.client_state.views.parent(source).is_some() {
            bail!("close the current layer before switching buffers");
        }
        Ok(())
    }

    fn switch_buffer_with(
        &mut self,
        origin: ViewId,
        buffer: BufferId,
        argument: Value,
    ) -> Result<()> {
        self.ensure_buffer_switch_allowed(origin)?;
        if !self.is_switchable_buffer(buffer) {
            bail!("buffer {buffer} is not a selectable editor buffer");
        }
        let target = self.preview_source(origin).unwrap_or(origin);
        if origin == self.client_state.focus && target != origin {
            let source = target;
            self.focus_view(source)?;
        }
        self.close_plugin_navigation(self.client_state.views.page_id(target), false)?;
        self.leave_page(self.client_state.views.page_id(target))?;
        *self.client_state.views.navigation_mut(target) = navigation::History::default();
        let retain_text = matches!(self.buffers[&buffer], Buffer::Data { .. });
        let view = self
            .client_state
            .views
            .get_mut(&target)
            .context("no active view")?;
        let previous = view.location.buffer;

        if let Some(text) = self
            .buffers
            .get_mut(&view.location.buffer)
            .and_then(Buffer::text)
        {
            if retain_text {
                text.set_text_mode(target, TextMode::Normal)?;
            } else {
                text.remove_view(target);
            }
        }
        view.replace_location(ViewLocation::new(buffer));
        if let Buffer::Items {
            display,
            help_context,
            ..
        } = &self.buffers[&buffer]
        {
            view.project_items(display, help_context.as_ref());
        } else if let Buffer::PreviewRows { display, .. } = &self.buffers[&buffer] {
            view.location.set_display(display.clone());
        }
        if let Some(text) = self.buffers.get_mut(&buffer).and_then(Buffer::text) {
            text.ensure_view(target);
        }
        self.remove_unused_preview_buffer(previous);
        if matches!(
            self.buffers.get(&buffer),
            Some(Buffer::Text(_) | Buffer::Data { .. })
        ) {
            self.register_workspace_buffer(buffer);
            if target == self.client_state.focus
                && self.projected_client_workspace().current != Some(buffer)
            {
                let id = self.id();
                self.client_state
                    .client_actions
                    .push(zess_protocol::ClientAction {
                        id,
                        kind: zess_protocol::ClientActionKind::Activate { buffer_id: buffer },
                    });
            }
            if previous != buffer
                && matches!(self.buffers.get(&previous), Some(Buffer::Text(text)) if text.path().is_none() && !text.modified())
                && !self.client_state.views.references_buffer(previous)
            {
                if !self.retained_by_other_client(previous) {
                    self.buffers.remove(&previous);
                }
                let id = self.id();
                self.client_state
                    .client_actions
                    .push(zess_protocol::ClientAction {
                        id,
                        kind: zess_protocol::ClientActionKind::Forget {
                            buffer_id: previous,
                        },
                    });
            }
        }
        self.remember_text();
        self.dispatch(target, "init", argument)?;
        Ok(())
    }

    pub fn input(&mut self, key: &str) {
        let _ = self.input_result(key);
    }

    fn input_result(&mut self, key: &str) -> Result<()> {
        self.client_state.status = SessionStatus::default();
        if let Err(error) = self.invalidate_prompt() {
            let error = error.context("prompt");
            self.client_state.status = SessionStatus::from_error(&error);
            return Err(error);
        }
        self.cancel_clipboard_read("clipboard read cancelled by later input");
        let before = self.selection_snapshot();
        let result = self.handle_input(key);
        if let Err(error) = &result {
            if self.active_prompt().is_none() {
                self.cancel_text_command(self.client_state.focus);
            }
            self.client_state.status = SessionStatus::from_error(error);
        }
        if !self.exiting() {
            let result = (|| -> Result<()> {
                self.emit_event(
                    "input",
                    &json!({
                        "key": key,
                        "view_id": self.client_state.focus,
                        "buffer_id": self.client_state.views[&self.client_state.focus].location.buffer,
                    }),
                )?;
                let after = self.selection_snapshot();
                if before != after {
                    self.emit_event("selection-changed", &after)?;
                }
                Ok(())
            })();
            if let Err(error) = result {
                let error = error.context("event");
                self.client_state.status = SessionStatus::from_error(&error);
                return Err(error);
            }
        }
        result
    }

    fn selection_snapshot(&mut self) -> Value {
        let view = &self.client_state.views[&self.client_state.focus];
        if let Some(text) = self
            .buffers
            .get_mut(&view.location.buffer)
            .and_then(Buffer::text)
        {
            json!({"view_id":self.client_state.focus,"buffer_id":view.location.buffer,"cursors":text.selections(self.client_state.focus)})
        } else if let Buffer::PreviewDiff { diff, .. } = &self.buffers[&view.location.buffer] {
            let range = view.location.diff_selection.rows(&diff.index);
            json!({"view_id":self.client_state.focus,"buffer_id":view.location.buffer,"diff_selection":{"row": view.location.diff_selection.row(),"start_row":range.as_ref().map(std::ops::RangeInclusive::start),"end_row":range.as_ref().map(std::ops::RangeInclusive::end)}})
        } else {
            json!({"view_id":self.client_state.focus,"buffer_id":view.location.buffer,"selection":view.location.selection})
        }
    }

    fn emit_event(&mut self, name: &str, argument: &Value) -> Result<()> {
        if let Some(runtime) = &mut self.scripts
            && let Some(request) = runtime.event_effect(name, argument)?
        {
            self.request(self.client_state.focus, request)?;
        }
        Ok(())
    }

    fn cancel_text_command(&mut self, view: ViewId) {
        let buffer = self.client_state.views[&view].location.buffer;
        if let Some(text) = self.buffers.get_mut(&buffer).and_then(Buffer::text) {
            text.cancel_pending_command(view);
        }
    }

    fn cancel_input_context(&mut self) -> Result<()> {
        self.cancel_suspended_prompt()?;
        self.cancel_clipboard_read("clipboard input context changed");
        self.cancel_prompt()?;
        self.cancel_text_command(self.client_state.focus);
        self.client_state
            .views
            .get_mut(&self.client_state.focus)
            .unwrap()
            .register = RegisterInput::None;
        self.client_state
            .views
            .get_mut(&self.client_state.focus)
            .unwrap()
            .jump = None;
        self.client_state
            .views
            .get_mut(&self.client_state.focus)
            .unwrap()
            .count
            .clear();
        self.client_state.key_sequence.clear();
        self.close_help_overlay()?;
        self.cancel_prompt()
    }

    fn fullscreen_layer(&self) -> Option<ViewId> {
        let mut id = match &self.client_state.help {
            Some(help) => self.client_state.views.resolve_focus(help.source)?,
            None => self.client_state.focus,
        };
        id = self.preview_source(id).unwrap_or(id);
        loop {
            let view = self.client_state.views.get(&id)?;
            if self.client_state.views.presentation(view.id) == LayerPresentation::Fullscreen {
                return Some(id);
            }
            id = self.client_state.views.parent(view.id)?;
        }
    }

    fn visible_pages(&self) -> Vec<(PageId, Rect)> {
        let area = Rect {
            x: 0,
            y: 0,
            width: self.client_state.width as usize,
            height: self.client_state.height.saturating_sub(1) as usize,
        };
        let mut rectangles = Vec::new();
        if let Some(layer) = self.fullscreen_layer() {
            rectangles.push((self.client_state.views.page_id(layer), area));
        } else if let Some(layout) = &self.client_state.layout {
            layout.page_rectangles(area, &mut rectangles);
        }
        rectangles
    }

    fn preview_area(&self, view: ViewId) -> Option<Rect> {
        let page = self.client_state.views.page_id(view);
        self.visible_pages()
            .into_iter()
            .find(|(id, _)| *id == page)
            .map(|(_, area)| area.split_preview().1)
    }

    fn visible_rectangles(&self) -> Vec<(RenderTarget, Rect)> {
        let mut rectangles = Vec::new();
        for (page, area) in self.visible_pages() {
            self.client_state
                .views
                .rectangles(page, area, &mut rectangles);
        }
        rectangles
    }

    fn update_plugin_geometry(&mut self) -> bool {
        let mut pending = Vec::new();
        for (&id, view) in self.client_state.views.iter() {
            if !matches!(self.buffers[&view.location.buffer], Buffer::Data { .. }) {
                continue;
            }
            let area = self.preview_area(id);
            if area != view.preview_area {
                pending.push((id, area));
            }
        }
        let mut changed = false;
        for (id, area) in pending {
            if let Err(error) = self.dispatch(id, "render", Value::Null) {
                self.client_state.status =
                    SessionStatus::from_error(&error.context("plugin geometry"));
                changed = true;
            } else {
                changed |= self
                    .client_state
                    .views
                    .get(&id)
                    .is_none_or(|view| view.preview_area == area);
            }
        }
        changed
    }

    fn ensure_focus_allowed(&self, view: ViewId) -> Result<()> {
        if let Some(layer) = self.fullscreen_layer() {
            let mut target = self.preview_source(view).unwrap_or(view);
            loop {
                if target == layer {
                    break;
                }
                let Some(parent) = self.client_state.views.parent(target) else {
                    bail!("close the fullscreen layer before switching views");
                };
                target = parent;
            }
        }
        Ok(())
    }

    fn focus_view(&mut self, view: ViewId) -> Result<()> {
        self.ensure_focus_allowed(view)?;
        if self.client_state.focus != view {
            self.cancel_input_context()?;
        }
        anyhow::ensure!(
            self.client_state.views.contains_key(&view),
            "view no longer exists"
        );
        self.activate_view(view);
        Ok(())
    }

    fn activate_view(&mut self, view: ViewId) {
        if self.client_state.focus != view {
            self.client_state.key_sequence.clear();
        }
        self.client_state.focus = view;
        let buffer = self.client_state.views[&view].location.buffer;
        let workspace = self.projected_client_workspace();
        if workspace.buffers.contains(&buffer) && workspace.current != Some(buffer) {
            let id = self.id();
            self.client_state
                .client_actions
                .push(zess_protocol::ClientAction {
                    id,
                    kind: zess_protocol::ClientActionKind::Activate { buffer_id: buffer },
                });
        }
        self.client_state.views.activate_preview(view);
    }

    fn open_prompt(&mut self, prompt: Prompt) -> Result<()> {
        if self
            .client_state
            .prompt
            .as_ref()
            .is_some_and(Prompt::is_command_confirmation)
        {
            bail!("confirm or cancel the pending command first");
        }
        self.client_state.prompt = Some(prompt);
        Ok(())
    }

    fn prompts(&self) -> impl Iterator<Item = &Prompt> {
        self.client_state.prompt.iter().chain(
            self.client_state
                .help
                .iter()
                .flat_map(|help| &help.suspended),
        )
    }

    fn prompt_target_is_valid(&self, prompt: &Prompt) -> bool {
        if !self.prompt_target_exists(prompt) {
            return false;
        }
        match &prompt.kind {
            PromptKind::Text(kind) => match self.buffers.get(&prompt.target.buffer) {
                Some(
                    Buffer::Text(text)
                    | Buffer::Snapshot { text, .. }
                    | Buffer::PreviewText { text, .. },
                ) => text.pending_prompt(prompt.target.view) == Some(*kind),
                _ => false,
            },
            PromptKind::DiffSearch(_) => matches!(
                self.buffers.get(&prompt.target.buffer),
                Some(Buffer::PreviewDiff { .. })
            ),
            PromptKind::Command
            | PromptKind::Confirm { .. }
            | PromptKind::WorkspaceSearch
            | PromptKind::Filter { .. }
            | PromptKind::MiniBuffer { .. } => true,
        }
    }

    fn invalidate_prompt(&mut self) -> Result<()> {
        if self.client_state.prompt.as_ref().is_some_and(|prompt| {
            self.client_state.focus != prompt.target.view || !self.prompt_target_is_valid(prompt)
        }) {
            self.cancel_prompt()?;
        }
        if self
            .client_state
            .help
            .as_ref()
            .and_then(|help| help.suspended.as_ref())
            .is_some_and(|prompt| !self.prompt_target_is_valid(prompt))
        {
            self.cancel_suspended_prompt()?;
        }
        Ok(())
    }

    fn cancel_prompt(&mut self) -> Result<()> {
        self.cancel_prompt_with(Self::cancel_prompt_effects)
    }

    fn cancel_prompt_with(
        &mut self,
        cancel: impl FnOnce(&mut Self, &Prompt) -> Result<()>,
    ) -> Result<()> {
        let Some(mut prompt) = self.client_state.prompt.take() else {
            return Ok(());
        };
        let result = cancel(self, &prompt);
        if let Err(error) = &result
            && self.prompt_target_exists(&prompt)
        {
            prompt.error = Some(format!("{error:#}"));
            self.open_prompt(prompt)?;
        }
        result
    }

    fn prompt_target_exists(&self, prompt: &Prompt) -> bool {
        self.client_state
            .views
            .get(&prompt.target.view)
            .is_some_and(|view| view.location.buffer == prompt.target.buffer)
    }

    fn cancel_prompt_effects(&mut self, prompt: &Prompt) -> Result<()> {
        self.client_state.key_sequence.clear();
        self.restore_prompt(prompt);
        if !self.prompt_target_exists(prompt) {
            return Ok(());
        }
        match &prompt.kind {
            PromptKind::Filter { .. } => {
                let previous = self.client_state.views[&prompt.target.view].location.mode;
                let result = self.set_mode(prompt.target.view, ModeId::NORMAL);
                if result.is_err()
                    && let Some(view) = self.client_state.views.get_mut(&prompt.target.view)
                    && view.location.buffer == prompt.target.buffer
                {
                    view.location.mode = previous;
                }
                result
            }
            PromptKind::MiniBuffer {
                purpose,
                confirmation,
                ..
            } => self.dispatch(
                prompt.target.view,
                "layer_result",
                layer_result(purpose, &prompt.text, true, confirmation.as_deref()),
            ),
            PromptKind::Command
            | PromptKind::Confirm { .. }
            | PromptKind::WorkspaceSearch
            | PromptKind::Text(_)
            | PromptKind::DiffSearch(_) => Ok(()),
        }
    }

    fn cancel_prompt_from_input(&mut self, prompt: &Prompt) -> Result<()> {
        self.cancel_prompt_effects(prompt)?;
        let PromptKind::Filter { checkpoint, .. } = &prompt.kind else {
            return Ok(());
        };
        if !self.prompt_target_exists(prompt) {
            return Ok(());
        }
        let id = prompt.target.view;
        let view = self.client_state.views.get_mut(&id).unwrap();
        if view.location.filter.query() != checkpoint.filter.query() {
            let previous_filter =
                std::mem::replace(&mut view.location.filter, checkpoint.filter.clone());
            let previous_selection =
                std::mem::replace(&mut view.location.selection, checkpoint.selection.clone());
            if let Buffer::Items {
                display,
                help_context,
                ..
            } = &self.buffers[&prompt.target.buffer]
            {
                view.project_items(display, help_context.as_ref());
            } else if let Err(error) = self.dispatch(id, "filter_changed", Value::Null) {
                if let Some(view) = self.client_state.views.get_mut(&id)
                    && view.location.buffer == prompt.target.buffer
                {
                    view.location.filter = previous_filter;
                    view.location.selection = previous_selection;
                    view.location.mode = ModeId::FILTER;
                }
                return Err(error);
            }
        }
        if let Some(view) = self.client_state.views.get_mut(&id)
            && view.location.buffer == prompt.target.buffer
        {
            checkpoint.restore_position(view);
        }
        Ok(())
    }

    fn cancel_suspended_prompt(&mut self) -> Result<()> {
        let Some(mut prompt) = self
            .client_state
            .help
            .as_mut()
            .and_then(|help| help.suspended.take())
        else {
            return Ok(());
        };
        let result = self.cancel_prompt_effects(&prompt);
        if let Err(error) = &result
            && self.prompt_target_exists(&prompt)
        {
            prompt.error = Some(format!("{error:#}"));
            if let Some(help) = &mut self.client_state.help {
                help.suspended = Some(prompt);
            } else {
                self.open_prompt(prompt)?;
            }
        }
        result
    }

    fn cancel_prompt_for_view(&mut self, view: ViewId) -> Result<()> {
        if self
            .client_state
            .prompt
            .as_ref()
            .is_some_and(|prompt| prompt.target.view == view)
        {
            self.cancel_prompt()?;
        }
        if self
            .client_state
            .help
            .as_ref()
            .and_then(|help| help.suspended.as_ref())
            .is_some_and(|prompt| prompt.target.view == view)
        {
            self.cancel_suspended_prompt()?;
        }
        Ok(())
    }

    fn restore_prompt(&mut self, prompt: &Prompt) {
        match &prompt.kind {
            PromptKind::Confirm {
                command,
                operation_id,
            } => self.finish_command_status(operation_id.clone(), command.cancelled().into()),
            PromptKind::Text(kind) => {
                if let Some(text) = self
                    .buffers
                    .get_mut(&prompt.target.buffer)
                    .and_then(Buffer::text)
                    && text.pending_prompt(prompt.target.view) == Some(*kind)
                {
                    text.cancel_pending_command(prompt.target.view);
                }
            }
            PromptKind::DiffSearch(search) => {
                if let Some(view) = self.client_state.views.get_mut(&prompt.target.view)
                    && view.location.buffer == prompt.target.buffer
                {
                    search.restore(view);
                }
            }
            PromptKind::Command
            | PromptKind::WorkspaceSearch
            | PromptKind::Filter { .. }
            | PromptKind::MiniBuffer { .. } => {}
        }
    }

    fn active_prompt(&self) -> Option<&Prompt> {
        self.client_state
            .prompt
            .as_ref()
            .filter(|prompt| prompt.target.view == self.client_state.focus)
    }

    fn buffer_event_target(&self, view: ViewId) -> ViewId {
        if self.buffers[&self.client_state.views[&view].location.buffer].is_preview() {
            return self.preview_source(view).unwrap_or(view);
        }
        view
    }

    fn command_buffer_kind(&self, view: ViewId) -> Option<&str> {
        let target = self.buffer_event_target(view);
        self.buffers[&self.client_state.views[&target].location.buffer].plugin_kind()
    }

    fn key_context(&self) -> (SmallVec<[KeyScopeId; 4]>, ModeId) {
        self.view_key_context(self.client_state.focus)
    }

    fn view_key_context(&self, id: ViewId) -> (SmallVec<[KeyScopeId; 4]>, ModeId) {
        if let Some(prompt) = self
            .client_state
            .prompt
            .as_ref()
            .filter(|prompt| prompt.target.view == id)
        {
            if prompt.is_confirmation() {
                let scope = self
                    .identities
                    .intern_scope(zess_plugin::CONFIRMATION_KEY_SCOPE);
                return (smallvec![scope], ModeId::PROMPT);
            }
            let mut scopes = smallvec![self.identities.intern_scope("global")];
            match &prompt.kind {
                PromptKind::MiniBuffer { key_scope, .. } => {
                    scopes.push(self.identities.intern_scope("minibuffer"));
                    scopes.extend(*key_scope);
                }
                PromptKind::WorkspaceSearch => {
                    scopes.push(self.identities.intern_scope("minibuffer"));
                }
                _ => {}
            }
            return (scopes, ModeId::PROMPT);
        }
        self.underlying_view_key_context(id)
    }

    fn underlying_view_key_context(&self, id: ViewId) -> (SmallVec<[KeyScopeId; 4]>, ModeId) {
        let view = &self.client_state.views[&id];
        let scope = |name: &str| self.identities.intern_scope(name);
        let global = scope("global");
        let (mut scopes, mode) = match &self.buffers[&view.location.buffer] {
            Buffer::Text(text) | Buffer::Snapshot { text, .. } => (
                smallvec![global, scope("text")],
                self.identities.intern_mode(text.view(id).mode()),
            ),
            Buffer::PreviewText { text, .. } => (
                smallvec![
                    global,
                    scope("text"),
                    scope("preview-source"),
                    scope("preview")
                ],
                self.identities.intern_mode(text.view(id).mode()),
            ),
            Buffer::PreviewDiff { diff, .. } => {
                let mut scopes = smallvec![global, scope("preview"), scope("diff")];
                let location = &view.location;
                let index = &diff.index;
                if let Some(zess_git::DiffSource::Changes { side }) = &diff.source
                    && self.preview_source(id).is_some()
                    && self.ensure_diff_ready(id).is_ok()
                    && location
                        .diff_selection
                        .rows(index)
                        .is_some_and(|mut rows| rows.any(|row| index.rows[row].block.is_some()))
                    && diff.selected_patch_rows(&location.diff_selection).is_ok()
                {
                    scopes.push(scope(match side {
                        zess_git::DiffSide::Unstaged => "git-selection-unstaged",
                        zess_git::DiffSide::Staged => "git-selection-staged",
                    }));
                }
                (scopes, ModeId::NORMAL)
            }
            Buffer::PreviewRows { .. } => (
                smallvec![
                    global,
                    scope("preview-source"),
                    scope("preview"),
                    scope("preview-rows")
                ],
                ModeId::NORMAL,
            ),
            Buffer::Items {
                kind,
                role: ItemsRole::Preview,
                ..
            } => (
                smallvec![global, scope("data"), scope("preview"), scope(kind)],
                view.location.mode,
            ),
            Buffer::Items { kind, .. } => (
                smallvec![global, KeyScopeId::FILTER_LIST, scope("data"), scope(kind)],
                view.location.mode,
            ),
            Buffer::Data { kind, .. } => {
                let mut scopes = smallvec![global];
                if self
                    .scripts
                    .as_ref()
                    .is_some_and(|runtime| runtime.supports_item_filter(kind))
                {
                    scopes.push(KeyScopeId::FILTER_LIST);
                }
                scopes.push(scope("data"));
                scopes.push(scope(kind));
                (scopes, view.location.mode)
            }
        };
        for name in self.language_servers.key_scopes(view.location.buffer) {
            scopes.push(scope(name));
        }
        if let Some(name) = view
            .location
            .options
            .get("key-scope")
            .and_then(Value::as_str)
        {
            scopes.push(scope(name));
        }
        (scopes, mode)
    }

    fn command_count(&self) -> CommandCount {
        let view = &self.client_state.views[&self.client_state.focus];
        match &self.buffers[&view.location.buffer] {
            Buffer::Text(text)
            | Buffer::Snapshot { text, .. }
            | Buffer::PreviewText { text, .. } => {
                text.view(self.client_state.focus).command_count()
            }
            _ => view.count,
        }
    }

    fn synchronize_key_sequence(&mut self) {
        if self.client_state.key_sequence.keys().is_empty() {
            return;
        }
        let mut sequence = std::mem::take(&mut self.client_state.key_sequence);
        {
            let (scopes, mode) = self.key_context();
            if let Some(runtime) = &self.scripts {
                sequence.synchronize(runtime, &scopes, mode);
            } else {
                sequence.clear();
            }
        }
        self.client_state.key_sequence = sequence;
    }

    fn handle_input(&mut self, key: &str) -> Result<()> {
        let view = self
            .client_state
            .views
            .get_mut(&self.client_state.focus)
            .unwrap();
        if view.accept_register_key(key) {
            return Ok(());
        }
        if self.client_state.views[&self.client_state.focus]
            .jump
            .is_some()
        {
            return self.item_jump_input(key);
        }
        if self.client_state.help.is_none() && self.client_state.prompt.is_none() {
            let buffer = self.client_state.views[&self.client_state.focus]
                .location
                .buffer;
            if self
                .buffers
                .get_mut(&buffer)
                .and_then(Buffer::text)
                .is_some_and(|text| text.has_pending_input(self.client_state.focus))
            {
                return self.text_input(key);
            }
        }
        let digit = key
            .as_bytes()
            .first()
            .copied()
            .filter(|_| key.len() == 1)
            .filter(u8::is_ascii_digit)
            .map(|digit| digit - b'0');
        let match_key = if key == " " { "space" } else { key };
        let mut sequence = std::mem::take(&mut self.client_state.key_sequence);
        let (allows_count, resolution, previous_state) = {
            let (scopes, mode) = self.key_context();
            let (resolution, previous) = sequence.advance(
                self.scripts
                    .as_ref()
                    .context("plugin runtime unavailable")?,
                &scopes,
                mode,
                match_key,
            );
            (
                matches!(mode, ModeId::NORMAL | ModeId::SELECT),
                resolution,
                previous,
            )
        };
        self.client_state.key_sequence = sequence;
        if self.client_state.help.is_none()
            && self.active_prompt().is_none()
            && allows_count
            && let Some(digit) = digit
        {
            let continuation = !self.command_count().is_empty();
            let starts_count = digit != 0 && matches!(&resolution, KeyResolution::Unbound);
            if continuation || starts_count {
                self.client_state.key_sequence = previous_state;
                let buffer = self.client_state.views[&self.client_state.focus]
                    .location
                    .buffer;
                if let Some(text) = self.buffers.get_mut(&buffer).and_then(Buffer::text) {
                    text.push_command_count(self.client_state.focus, digit);
                } else {
                    self.client_state
                        .views
                        .get_mut(&self.client_state.focus)
                        .unwrap()
                        .count
                        .push(digit);
                }
                return Ok(());
            }
        }
        match resolution {
            KeyResolution::Command(command) => {
                self.client_state.key_sequence.clear();
                self.execute_command(&command.name, &command.script_argument())
            }
            KeyResolution::Prefix => Ok(()),
            KeyResolution::Unbound => self.unbound_input(key, !previous_state.keys().is_empty()),
        }
    }

    fn unbound_input(&mut self, key: &str, was_pending: bool) -> Result<()> {
        self.client_state
            .views
            .get_mut(&self.client_state.focus)
            .unwrap()
            .register = RegisterInput::None;
        self.client_state
            .views
            .get_mut(&self.client_state.focus)
            .unwrap()
            .count
            .clear();
        self.client_state.key_sequence.clear();
        if was_pending {
            self.cancel_text_command(self.client_state.focus);
            return Ok(());
        }
        if self.active_prompt().is_some() {
            return self.prompt_input(key);
        }
        self.cancel_text_command(self.client_state.focus);
        let buffer = self.client_state.views[&self.client_state.focus]
            .location
            .buffer;
        if self
            .buffers
            .get_mut(&buffer)
            .and_then(Buffer::text)
            .is_some_and(|text| text.view(self.client_state.focus).text_mode() == TextMode::Insert)
        {
            self.text_input(key)?;
        }
        Ok(())
    }

    fn text_input(&mut self, key: &str) -> Result<()> {
        let buffer = self.client_state.views[&self.client_state.focus]
            .location
            .buffer;
        let effect = self
            .buffers
            .get_mut(&buffer)
            .and_then(Buffer::text)
            .context("command requires a text buffer")?
            .input_text(self.client_state.focus, key)?;
        self.text_effect(effect)
    }

    fn text_effect(&mut self, effect: TextEffect) -> Result<()> {
        self.text_effect_for(self.client_state.focus, effect)
    }

    fn text_effect_for(&mut self, origin: ViewId, effect: TextEffect) -> Result<()> {
        if let Some(text) = effect.clipboard {
            self.cancel_symbol_copy();
            self.client_state.clipboard_writes.push(text);
        }
        if let Some(text) = effect.primary_clipboard {
            self.client_state.primary_clipboard_writes.push(text);
        }
        if let Some(read) = effect.clipboard_read {
            self.cancel_clipboard_read("clipboard read superseded");
            let id = self.id();
            let operation_id = self.client_state.current_operation.clone();
            if let Some(operation_id) = &operation_id {
                self.client_state
                    .pending_operations
                    .insert(operation_id.clone());
            }
            self.client_state.clipboard_read = Some(ClipboardReadRequest {
                id,
                view: origin,
                buffer: self.client_state.views[&origin].location.buffer,
                operation: read,
                operation_id,
            });
        }
        if let Some(message) = effect.message {
            self.client_state.status = message.into();
        }
        if let Some(prompt) = effect.prompt {
            self.open_prompt(Prompt {
                kind: PromptKind::Text(prompt),
                text: String::new(),
                target: PromptTarget {
                    view: origin,
                    buffer: self.client_state.views[&origin].location.buffer,
                },
                completion: None,
                error: None,
                cursor: 0,
            })?;
        }
        if effect.changed {
            self.refresh_context_plugins()?;
        }
        Ok(())
    }

    fn yank(&mut self, values: Vec<String>, register: char) -> Result<()> {
        let count = values.len();
        let clipboard = self.client_state.registers.write(register, values)?;
        let mut effect = TextEffect {
            message: Some(format!("yanked {count} selection(s)")),
            ..TextEffect::default()
        };
        if register == '*' {
            effect.primary_clipboard = clipboard;
        } else {
            effect.clipboard = clipboard;
        }
        self.text_effect(effect)
    }

    pub(crate) fn flush_clipboard_writes(
        &mut self,
        mut write: impl FnMut(String) -> Result<()>,
    ) -> bool {
        let writes = std::mem::take(&mut self.client_state.clipboard_writes);
        let requested = !writes.is_empty();
        for text in writes {
            if let Err(error) = write(text) {
                self.client_state.status = SessionStatus::from_error(&error.context("clipboard"));
            }
        }
        requested
    }

    pub(crate) fn flush_primary_clipboard_writes(
        &mut self,
        mut write: impl FnMut(String) -> Result<()>,
    ) -> bool {
        let writes = std::mem::take(&mut self.client_state.primary_clipboard_writes);
        let requested = !writes.is_empty();
        for text in writes {
            if let Err(error) = write(text) {
                self.client_state.status = SessionStatus::from_error(&error.context("clipboard"));
            }
        }
        requested
    }

    pub(crate) fn clipboard_request(&self) -> Option<(u64, bool)> {
        self.client_state
            .clipboard_read
            .as_ref()
            .map(|request| (request.id, request.operation.register == '*'))
    }

    pub(crate) fn complete_clipboard_read(
        &mut self,
        id: u64,
        text: Option<String>,
        error: Option<zess_error::ErrorReport>,
    ) {
        let Some(request) = self.client_state.clipboard_read.take() else {
            return;
        };
        if request.id != id {
            self.client_state.clipboard_read = Some(request);
            return;
        }
        let ClipboardReadRequest {
            view,
            buffer,
            operation: read,
            operation_id,
            ..
        } = request;
        let result = (|| -> Result<()> {
            if let Some(error) = error {
                return Err(error.into());
            }
            let text = text.context("no data returned")?;
            anyhow::ensure!(
                self.client_state.focus == view
                    && self
                        .client_state
                        .views
                        .get(&view)
                        .is_some_and(|current| current.location.buffer == buffer),
                "clipboard input context changed"
            );
            let before = self.selection_snapshot();
            let effect = self
                .buffers
                .get_mut(&buffer)
                .and_then(Buffer::text)
                .context("clipboard buffer no longer exists")?
                .complete_clipboard_read(view, read, text)?;
            if let Err(error) = self.text_effect(effect) {
                self.client_state.status = "clipboard applied".into();
                self.client_state
                    .status
                    .errors
                    .push(zess_error::ErrorReport::capture(&error.context("refresh")));
            }
            let after = self.selection_snapshot();
            if before != after
                && let Err(error) = self.emit_event("selection-changed", &after)
            {
                self.client_state.status = SessionStatus::from_error(&error.context("event"));
            }
            Ok(())
        })()
        .context("paste from clipboard");
        if let Err(error) = &result {
            self.client_state.status = SessionStatus::from_error(error);
        }
        if let Some(operation_id) = operation_id {
            let outcome = match result {
                Ok(()) => zess_protocol::CommandOutcome::Applied,
                Err(error) => zess_protocol::CommandOutcome::Failed {
                    error: zess_error::ErrorReport::capture(&error),
                },
            };
            self.finish_operation(operation_id, outcome);
        }
    }

    fn cancel_clipboard_read(&mut self, reason: &str) {
        if let Some(request) = self.client_state.clipboard_read.take()
            && let Some(operation_id) = request.operation_id
        {
            self.finish_operation(
                operation_id,
                zess_protocol::CommandOutcome::Failed {
                    error: zess_error::ErrorReport::message(reason),
                },
            );
        }
    }

    fn prompt_input(&mut self, key: &str) -> Result<()> {
        let prompt = self.client_state.prompt.as_mut().unwrap();
        if prompt.is_confirmation() {
            return Ok(());
        }
        let value = if key == "space" { " " } else { key };
        if value.chars().count() == 1 && !value.contains(['\n', '\r']) {
            prompt.insert_text(value);
        } else {
            prompt.completion = None;
        }
        self.update_prompt()
    }

    fn update_prompt(&mut self) -> Result<()> {
        if let Some(prompt) = &self.client_state.prompt
            && let PromptKind::MiniBuffer { purpose, .. } = &prompt.kind
        {
            let query = prompt.query().is_some();
            let result = self.dispatch(
                prompt.target.view,
                "minibuffer_changed",
                json!({"purpose":purpose,"text":prompt.text}),
            );
            if query {
                self.client_state.prompt.as_mut().unwrap().error =
                    result.err().map(|error| format!("{error:#}"));
                return Ok(());
            }
            return result;
        }
        if let Some(prompt) = &self.client_state.prompt
            && let PromptKind::Text(kind) = &prompt.kind
        {
            let buffer = prompt.target.buffer;
            let effect = self
                .buffers
                .get_mut(&buffer)
                .and_then(Buffer::text)
                .context("prompt has no text buffer")?
                .preview_prompt(prompt.target.view, *kind, &prompt.text)?;
            return self.text_effect(effect);
        }
        if let Some(prompt) = &self.client_state.prompt
            && let PromptKind::DiffSearch(search) = &prompt.kind
        {
            let view = self
                .client_state
                .views
                .get_mut(&prompt.target.view)
                .unwrap();
            search.restore(view);
            if !prompt.text.is_empty() {
                let Buffer::PreviewDiff { diff, .. } = &self.buffers[&view.location.buffer] else {
                    bail!("search requires a diff")
                };
                if let Some(row) =
                    diff.search(&prompt.text, search.selection.row(), search.forward)?
                {
                    view.location.diff_selection.set_head(Some(row));
                    view.location.scroll_mode = ScrollMode::FollowSelection;
                }
            }
            return Ok(());
        }
        if let Some(prompt) = &self.client_state.prompt
            && let PromptKind::Filter { kind, .. } = prompt.kind
        {
            let view = prompt.target.view;
            let query = Query {
                kind,
                text: prompt.text.clone(),
            };
            if prompt.error.is_some()
                || self.client_state.views[&view].location.filter.query() == &query
            {
                return Ok(());
            }
            let buffer = self.client_state.views[&view].location.buffer;
            if let Buffer::Items {
                display,
                help_context,
                ..
            } = &self.buffers[&buffer]
            {
                let filter = match Filter::compile(&query, Case::Insensitive) {
                    Ok(filter) => filter,
                    Err(error) => {
                        self.client_state.prompt.as_mut().unwrap().error = Some(error.to_string());
                        return Ok(());
                    }
                };
                let view = self.client_state.views.get_mut(&view).unwrap();
                view.location.filter = ItemFilter::Text(filter);
                view.location.selection = ItemSelection::default();
                view.location.scroll = 0;
                view.project_items(display, help_context.as_ref());
            } else if let Err(error) = self.dispatch(view, "filter_changed", Value::Null) {
                self.client_state.prompt.as_mut().unwrap().error = Some(error.to_string());
            } else {
                self.client_state
                    .views
                    .get_mut(&view)
                    .unwrap()
                    .location
                    .filter = ItemFilter::Delegated(query);
            }
        }
        Ok(())
    }

    fn execute_command_line(&mut self, command: &str, prompt: Option<&Prompt>) -> Result<()> {
        self.client_state.status = SessionStatus::default();
        let command = command.trim();
        let (name, argument) = command
            .split_once(char::is_whitespace)
            .unwrap_or((command, ""));
        if name.is_empty() {
            return Ok(());
        }
        let origin = self.client_state.focus;
        let result = (|| {
            let id = {
                let scripts = self
                    .scripts
                    .as_ref()
                    .context("plugin runtime unavailable")?;
                let (scopes, _) = self.underlying_view_key_context(origin);
                scripts.with_commands(|catalog| {
                    let context = CommandContext {
                        scopes: &scopes,
                        buffer_kind: self.command_buffer_kind(origin),
                        ..Default::default()
                    };
                    let selected = prompt.and_then(|prompt| {
                        command_prompt_selection(
                            catalog,
                            context,
                            command,
                            prompt.completion.as_ref(),
                            self.client_state.width.into(),
                            self.client_state.height.saturating_sub(1).into(),
                        )
                    });
                    let command = selected
                        .or_else(|| catalog.resolve_command_line(name))
                        .with_context(|| format!("unknown command: {name}"))?;
                    command.require_available(context, name)?;
                    Ok::<_, anyhow::Error>(command.id.clone())
                })?
            };
            let invocation = CommandInvocation {
                name: id.as_str(),
                argument: Some(argument.trim()),
            };
            let command =
                self.resolve_command(invocation.name, &invocation.script_argument(), None);
            self.execute_view_command(origin, command)
        })();
        if result.is_err() && self.active_prompt().is_none() {
            self.cancel_text_command(self.client_state.focus);
        }
        result
    }

    fn prompt_command(&mut self, command: PromptCommand, argument: &Value) -> Result<()> {
        if matches!(command, PromptCommand::Cancel) {
            return self.cancel_prompt_with(Self::cancel_prompt_from_input);
        }
        if !matches!(command, PromptCommand::Submit)
            && self.active_prompt().is_some_and(Prompt::is_confirmation)
        {
            return Ok(());
        }
        if matches!(command, PromptCommand::InsertText) {
            let text = argument
                .get("text")
                .and_then(Value::as_str)
                .context("prompt.insert-text requires text")?;
            self.client_state
                .prompt
                .as_mut()
                .context("prompt no longer exists")?
                .insert_text(text);
            return self.update_prompt();
        }
        let Some(mut prompt) = self.client_state.prompt.take() else {
            return Ok(());
        };
        let command = if prompt.query().is_some() {
            match command {
                PromptCommand::CompleteLeft => PromptCommand::MoveLeft,
                PromptCommand::CompleteRight => PromptCommand::MoveRight,
                command => command,
            }
        } else {
            command
        };
        match command {
            PromptCommand::Cancel => {
                unreachable!("cancellation is handled before taking the prompt")
            }
            PromptCommand::Submit => return self.submit_prompt(prompt),
            PromptCommand::CompleteNext
            | PromptCommand::CompletePrevious
            | PromptCommand::CompleteLeft
            | PromptCommand::CompleteRight
            | PromptCommand::CompleteUp
            | PromptCommand::CompleteDown
                if matches!(prompt.kind, PromptKind::Command) =>
            {
                let direction = match command {
                    PromptCommand::CompletePrevious | PromptCommand::CompleteLeft => {
                        CompletionDirection::Previous
                    }
                    PromptCommand::CompleteUp => CompletionDirection::Up,
                    PromptCommand::CompleteDown => CompletionDirection::Down,
                    _ => CompletionDirection::Next,
                };
                if let Some(scripts) = &self.scripts {
                    let (scopes, _) = self.underlying_view_key_context(prompt.target.view);
                    let buffer_kind = self.command_buffer_kind(prompt.target.view);
                    scripts.with_commands(|catalog| {
                        complete_command(
                            catalog,
                            CommandContext {
                                scopes: &scopes,
                                buffer_kind,
                                ..Default::default()
                            },
                            &mut prompt.text,
                            &mut prompt.completion,
                            direction,
                            usize::from(self.client_state.width),
                        );
                    });
                }
                prompt.cursor = prompt.text.len();
            }
            _ => prompt.edit(command),
        }
        self.client_state.prompt = Some(prompt);
        self.update_prompt()
    }

    fn submit_prompt(&mut self, mut prompt: Prompt) -> Result<()> {
        if let PromptKind::MiniBuffer {
            purpose,
            confirmation,
            ..
        } = &prompt.kind
        {
            let result = self.dispatch(
                prompt.target.view,
                "layer_result",
                layer_result(purpose, &prompt.text, false, confirmation.as_deref()),
            );
            if let Err(error) = &result {
                prompt.error = Some(format!("{error:#}"));
                self.open_prompt(prompt)?;
            }
            return result;
        }
        match prompt.kind {
            PromptKind::Confirm {
                command,
                operation_id,
            } => self.submit_confirmation(command, operation_id),
            PromptKind::Command => {
                self.execute_command_line(&prompt.text, Some(&prompt))?;
            }
            PromptKind::WorkspaceSearch => return self.submit_workspace_search(prompt),
            PromptKind::Text(kind) => {
                let buffer = prompt.target.buffer;
                let effect = self
                    .buffers
                    .get_mut(&buffer)
                    .and_then(Buffer::text)
                    .context("prompt has no text buffer")?
                    .submit_prompt(prompt.target.view, kind, &prompt.text);
                let effect = match effect {
                    Ok(effect) => effect,
                    Err(error) => {
                        prompt.error = Some(format!("{error:#}"));
                        self.client_state.prompt = Some(prompt);
                        return Err(error);
                    }
                };
                self.text_effect(effect)?;
            }
            PromptKind::DiffSearch(ref search) => {
                let view = self
                    .client_state
                    .views
                    .get_mut(&prompt.target.view)
                    .unwrap();
                let Buffer::PreviewDiff { diff, .. } = &self.buffers[&view.location.buffer] else {
                    bail!("search requires a diff")
                };
                if !prompt.text.is_empty() {
                    match diff.search(&prompt.text, search.selection.row(), search.forward) {
                        Ok(Some(row)) => {
                            view.location.diff_selection.set_head(Some(row));
                            view.location.scroll_mode = ScrollMode::FollowSelection;
                        }
                        Ok(None) => {}
                        Err(error) => {
                            prompt.error = Some(format!("{error:#}"));
                            self.client_state.prompt = Some(prompt);
                            return Err(error);
                        }
                    }
                }
                self.client_state
                    .registers
                    .set_search_pattern(prompt.text.clone());
            }
            PromptKind::Filter { kind, .. } => {
                let applied = self.client_state.views[&prompt.target.view]
                    .location
                    .filter
                    .query();
                if applied.kind != kind || applied.text != prompt.text {
                    self.client_state.prompt = Some(prompt);
                } else if let Err(error) = self.cancel_prompt_effects(&prompt) {
                    if self.prompt_target_exists(&prompt) {
                        prompt.error = Some(format!("{error:#}"));
                        self.open_prompt(prompt)?;
                    }
                    return Err(error);
                }
            }
            PromptKind::MiniBuffer { .. } => unreachable!(),
        }
        Ok(())
    }

    fn submit_workspace_search(&mut self, mut prompt: Prompt) -> Result<()> {
        if prompt.text.is_empty() {
            return Ok(());
        }
        if let Err(error) = zess_filter::compile_smart_regex(&prompt.text) {
            prompt.error = Some(error.to_string());
            self.client_state.prompt = Some(prompt);
            return Err(error.into());
        }
        let origin = prompt.target.view;
        let source = self.preview_source(origin).unwrap_or(origin);
        self.focus_view(source)?;
        let argument = json!({"pattern":prompt.text});
        if self
            .client_state
            .views
            .page(source)
            .navigation
            .plugin
            .is_some()
        {
            self.navigate(
                source,
                Navigation::Push {
                    focus: false,
                    kind: "workspace-search".into(),
                    argument,
                },
            )?;
        } else {
            self.open_plugin(source, "workspace-search", argument)?;
        }
        Ok(())
    }

    fn set_mode(&mut self, view: ViewId, mode: ModeId) -> Result<()> {
        self.cancel_prompt_for_view(view)?;
        let buffer = self.client_state.views[&view].location.buffer;
        if let Some(text) = self.buffers.get_mut(&buffer).and_then(Buffer::text) {
            text.set_mode(view, &self.identities.mode_name(mode))?;
        }
        let is_filter = mode == ModeId::FILTER;
        if is_filter {
            let location = &self.client_state.views[&view].location;
            let query = location.filter.query();
            let text = query.text.clone();
            self.open_prompt(Prompt {
                kind: PromptKind::Filter {
                    kind: query.kind,
                    checkpoint: FilterCheckpoint::capture(location),
                },
                cursor: text.len(),
                text,
                target: PromptTarget { view, buffer },
                completion: None,
                error: None,
            })?;
        }

        self.client_state.key_sequence.clear();
        let target = self.client_state.views.get_mut(&view).unwrap();
        target.jump = None;
        target.count.clear();
        target.register = RegisterInput::None;
        let was_filter = target.location.mode == ModeId::FILTER;
        target.location.mode = mode;
        target
            .location
            .memories
            .entry(self.identities.mode_name(mode).to_string())
            .or_insert_with(|| json!({}));
        if was_filter || is_filter {
            self.dispatch(view, "mode_changed", Value::Null)?;
        }
        Ok(())
    }

    fn effective_view_options(&self, id: ViewId, kind: &str) -> Value {
        let overrides = &self.client_state.views[&id].location.options;
        self.scripts.as_ref().map_or_else(
            || Value::Object(overrides.as_object().cloned().unwrap_or_default()),
            |runtime| runtime.view_options_with_overrides(kind, overrides.as_object()),
        )
    }

    fn dispatch(
        &mut self,
        id: ViewId,
        event: &str,
        argument: impl Into<PluginArgument>,
    ) -> Result<()> {
        if event == "init"
            && let Some(view) = self.client_state.views.get_mut(&id)
            && matches!(self.buffers[&view.location.buffer], Buffer::Data { .. })
        {
            let configuration =
                Rc::clone(view.location.plugin_configuration.get_or_insert_default());
            let previous = configuration
                .initializing_generation
                .replace(Some(self.generation));
            let result = self.dispatch_inner(id, event, argument, true);
            configuration.initializing_generation.set(previous);
            return result;
        }
        self.dispatch_inner(id, event, argument, true)
    }

    fn observe_queries(
        services: &mut NativeServices,
        current: &mut Vec<(QueryWatch, Observation)>,
        queries: Vec<QueryWatch>,
    ) -> Result<()> {
        let mut desired = Vec::new();
        let mut added = Vec::new();
        for query in queries {
            if desired.contains(&query) {
                continue;
            }
            if !current.iter().any(|(existing, _)| existing == &query) {
                let observation = services.observe_query(&query)?;
                added.push((query.clone(), observation));
            }
            desired.push(query);
        }
        let mut old = std::mem::take(current);
        let mut observations = Vec::new();
        for query in desired {
            let observation =
                if let Some(index) = old.iter().position(|(existing, _)| existing == &query) {
                    old.remove(index)
                } else {
                    let index = added
                        .iter()
                        .position(|(existing, _)| existing == &query)
                        .unwrap();
                    added.remove(index)
                };
            observations.push(observation);
        }
        *current = observations;
        Ok(())
    }

    fn dispatch_plugin(
        &mut self,
        kind: &str,
        input: &PluginInput,
    ) -> Result<zess_plugin::PluginOutput> {
        let mut runtime = self
            .scripts
            .take()
            .context("plugin runtime unavailable; fix configuration and :config-reload")?;
        let output = runtime.dispatch(kind, input, self);
        self.scripts = Some(runtime);
        output
    }

    #[expect(
        clippy::too_many_lines,
        reason = "Plugin output applies view changes, watches, and host requests in order while preserving completions and refreshing sibling views of the same buffer."
    )]
    fn dispatch_inner(
        &mut self,
        id: ViewId,
        event: &str,
        argument: impl Into<PluginArgument>,
        propagate: bool,
    ) -> Result<()> {
        let Some(view) = self.client_state.views.get(&id) else {
            return Ok(());
        };
        let Buffer::Data {
            kind, text_source, ..
        } = &self.buffers[&view.location.buffer]
        else {
            return Ok(());
        };
        let kind = kind.clone();
        let text_source = *text_source;
        let buffer = view.location.buffer;
        let preview_area = self.preview_area(id);
        let (argument, query_changes, resource_argument) = argument.into().into_input();
        let mut input = PluginInput {
            preview_area,
            buffer_id: buffer,
            view_id: id,
            generation: self.generation,
            preview_debounce: self
                .scripts
                .as_ref()
                .context("plugin runtime unavailable; fix configuration and :config-reload")?
                .editor_options()
                .preview_debounce,
            event: event.into(),
            argument,
            query_changes,
            resource_argument,
            query: self
                .prompts()
                .find(|prompt| prompt.target.view == id && prompt.target.buffer == buffer)
                .and_then(Prompt::query)
                .map(|(kind, text)| Query {
                    kind,
                    text: text.to_owned(),
                })
                .or_else(|| {
                    (event == "filter_changed").then(|| view.location.filter.query().clone())
                }),
            options: self.effective_view_options(id, &kind),
            mode: view.location.mode,
            selection: view.location.selection.clone(),
            item_selection_source: ItemSelectionSource::View,
            view_selection: None,
            register: match &view.register {
                RegisterInput::Selected(register) => Some(*register),
                RegisterInput::None | RegisterInput::Selecting => None,
            },
            context: PluginContext::default(),
        };
        let fields = self
            .scripts
            .as_ref()
            .map_or_default(|runtime| runtime.context_fields(&kind, event));
        if event == "render" && !self.syntax_ready_for_context(text_source, &fields) {
            return Ok(());
        }
        input.context = self.context(id, &fields);
        let output = self.dispatch_plugin(&kind, &input)?;
        #[cfg(test)]
        let (output, file_selection) = tests::project_workspace_files(
            output,
            &input,
            self.client_state.views[&id].location.filter.query(),
            &self.client_state.views[&id].location.display.rows,
        );
        self.client_state
            .pending_operations
            .extend(output.pending_operations);
        let completions = output.completed_operations;
        let view = self.client_state.views.get_mut(&id).unwrap();
        let configuration = matches!(event, "init" | "view_entered")
            .then(|| Rc::clone(view.location.plugin_configuration.get_or_insert_default()));
        let changed = output.changed;
        view.preview_area = preview_area;
        if let Buffer::Data { modified, .. } = self.buffers.get_mut(&buffer).unwrap()
            && let Some(value) = output.modified
        {
            *modified = value;
        }
        if let Some(display) = output.display {
            if view.location.display.header != display.header
                || !view
                    .location
                    .display
                    .rows
                    .iter()
                    .map(|row| &row.id)
                    .eq(display.rows.iter().map(|row| &row.id))
            {
                view.jump = None;
            }
            view.location.set_display(display);
        }
        if let Some(selection) = output.selection {
            view.location.selection = selection;
        }
        view.reconcile_selection();
        if let Some(queries) = output.watches {
            let observed = Self::observe_queries(
                &mut self.services.borrow_mut(),
                &mut self.client_state.views.get_mut(&id).unwrap().observations,
                queries,
            );
            if let Err(error) = observed {
                self.fail_completed_operations(completions, &error);
                return Err(error);
            }
        }
        for request in output.requests {
            if self
                .client_state
                .views
                .get(&id)
                .is_none_or(|view| view.location.buffer != buffer)
            {
                break;
            }

            if let Err(error) = self.request(id, request) {
                self.fail_completed_operations(completions, &error);
                return Err(error);
            }
        }
        self.complete_operations(completions);
        if output.command_error.is_none()
            && self.generation == input.generation
            && let Some(configuration) = configuration
            && (event == "init"
                || configuration.initializing_generation.get() != Some(input.generation))
        {
            configuration
                .initialized_generation
                .set(Some(input.generation));
        }
        if changed && propagate {
            let mut siblings = Vec::new();
            for (&other, view) in self.client_state.views.iter() {
                if other != id && view.location.buffer == buffer {
                    siblings.push(other);
                }
            }
            for sibling in siblings {
                self.dispatch_inner(sibling, "render", Value::Null, false)?;
            }
        }
        if let Some(error) = output.command_error {
            return Err(error.into());
        }
        #[cfg(test)]
        if file_selection
            && self
                .client_state
                .views
                .get(&id)
                .is_some_and(|view| view.location.buffer == buffer)
        {
            self.dispatch_inner(
                id,
                "select",
                json!(SelectionChange {
                    navigation: Some(ItemNavigation::Jump)
                }),
                false,
            )?;
        }
        Ok(())
    }

    fn reinitialize_plugin_view(&mut self, id: ViewId) -> Result<()> {
        let Some(view) = self.client_state.views.get_mut(&id) else {
            return Ok(());
        };
        let buffer = view.location.buffer;
        let Buffer::Data { argument, .. } = &self.buffers[&buffer] else {
            return Ok(());
        };
        let argument = argument.clone();
        let selection = view.location.selection.clone();
        let filtered = !view.location.filter.is_empty();
        if self.client_state.views.child(id).is_none() {
            self.client_state
                .views
                .get_mut(&id)
                .unwrap()
                .location
                .memories
                .clear();
        }
        self.client_state.views.get_mut(&id).unwrap().location.mode = ModeId::NORMAL;
        self.dispatch(id, "init", argument)?;
        if filtered
            && self
                .client_state
                .views
                .get(&id)
                .is_some_and(|view| view.location.buffer == buffer)
        {
            self.dispatch(id, "filter_changed", Value::Null)?;
        }
        if let Some(view) = self.client_state.views.get_mut(&id)
            && view.location.buffer == buffer
            && selection != view.location.selection
            && view
                .location
                .display
                .rows
                .iter()
                .any(|row| Some(&row.id) == selection.primary.as_ref())
        {
            view.location.selection = selection;
            view.reconcile_selection();
            self.dispatch(
                id,
                "select",
                json!(SelectionChange {
                    navigation: Some(ItemNavigation::Jump)
                }),
            )?;
        }
        Ok(())
    }

    fn enter_plugin_view(&mut self, id: ViewId, argument: Value) -> Result<()> {
        let location = &self.client_state.views[&id].location;
        // An init request can navigate away and return before the init finishes.
        if location
            .plugin_configuration
            .as_ref()
            .is_some_and(|configuration| {
                configuration
                    .initialized_generation
                    .get()
                    .is_some_and(|generation| generation != self.generation)
                    && configuration.initializing_generation.get() != Some(self.generation)
            })
            && let Some(kind) = self.buffers[&location.buffer].plugin_kind()
            && self
                .scripts
                .as_ref()
                .is_some_and(|runtime| !runtime.is_native_buffer(kind))
        {
            return self.reinitialize_plugin_view(id);
        }
        self.dispatch(id, "view_entered", argument)
    }

    #[expect(
        clippy::too_many_lines,
        reason = "The request dispatch keeps each plugin operation next to the owning page, view, or buffer it can change, including preview and prompt focus."
    )]
    fn request(&mut self, view: ViewId, request: HostRequest) -> Result<()> {
        if self.blocks_script_confirmation(&request) {
            return Ok(());
        }
        let page = self.client_state.views.page_id(view);
        match request {
            HostRequest::Navigate { navigation } => self.navigate(view, navigation)?,
            HostRequest::OpenSnapshot {
                snapshot,
                presentation,
            } => self.open_snapshot(view, snapshot, presentation)?,
            HostRequest::PreviewGroup {
                panes,
                layout,
                focus,
            } => self.show_preview_group(page, panes, layout, focus)?,
            HostRequest::PreviewPending => {
                let page = self.client_state.views.page_id(view);
                if let Some(previews) = self.client_state.views.previews_mut(page) {
                    previews.publication = pages::PreviewPublication::Pending;
                }
            }
            HostRequest::RefreshGitGutter | HostRequest::RefreshGitComparisons { .. } => {}
            HostRequest::ConfigurePreview { header, key_scope } => {
                if let Some(previews) = self.client_state.views.previews_mut(page) {
                    for slot in &mut previews.members {
                        match &mut slot.content {
                            pages::SlotContent::Surface(surface) => {
                                surface.header.clone_from(&header);
                            }
                            pages::SlotContent::View { view, .. } => {
                                view.location.display.header.clone_from(&header);
                                view.location.options["key-scope"] = json!(key_scope);
                            }
                        }
                    }
                }
            }
            HostRequest::Action { name, argument } => {
                let action = NativeAction::resolve(&name)?;
                self.native_command(view, action, &argument)?;
            }
            HostRequest::BufferEvent {
                kind,
                event,
                argument,
            } => {
                let target = self.buffer_event_target(view);
                if !matches!(&self.buffers[&self.client_state.views[&target].location.buffer], Buffer::Data {kind:current,..} if *current==kind)
                {
                    bail!("command requires a {kind} buffer");
                }
                if event == "save"
                    && self.defer_file_save(
                        self.client_state.views[&target].location.buffer,
                        resources::SaveTarget::View {
                            origin: target,
                            close: false,
                        },
                    )?
                {
                    return Ok(());
                }
                self.dispatch(target, &event, argument)?;
            }
            HostRequest::Schedule { after_ms } => {
                self.client_state.views.get_mut(&view).unwrap().wake_at =
                    Some(Instant::now() + Duration::from_millis(after_ms.clamp(10, 60_000)));
            }
            HostRequest::FocusText { buffer_id, line } => {
                self.focus_text_buffer(view, buffer_id, line)?;
            }
            HostRequest::Message { text } => self.client_state.status = text.into(),
            HostRequest::Error { error } => self.client_state.status = error.into(),
            HostRequest::Yank { values, register } => {
                let register =
                    register.unwrap_or_else(|| match &self.client_state.views[&view].register {
                        RegisterInput::Selected(register) => *register,
                        RegisterInput::None | RegisterInput::Selecting => '"',
                    });
                self.yank(values, register)?;
            }
            HostRequest::SetMode { mode } => {
                self.set_mode(view, self.identities.intern_mode(&mode))?;
            }
            HostRequest::ConfigureView { options } => {
                let kind =
                    self.buffers[&self.client_state.views[&view].location.buffer].plugin_kind();
                let runtime = self
                    .scripts
                    .as_ref()
                    .context("plugin runtime unavailable")?;
                let overrides = self
                    .client_state
                    .views
                    .get_mut(&view)
                    .unwrap()
                    .location
                    .options
                    .as_object_mut()
                    .context("view options must be an object")?;
                Self::configure_view(runtime, kind, overrides, options)?;
            }
            HostRequest::Session(request) => self.session_request(request)?,
            HostRequest::OpenSource(lines) => {
                self.start_source_jump(lines)?;
            }
            HostRequest::OpenFile { path, line } => self.open_plugin_file(view, &path, line)?,
            HostRequest::OpenBrowserSource { path, line } => {
                self.open_browser_source(view, &path, line)?;
            }
            HostRequest::OpenWorktreeSource {
                path,
                line,
                presentation,
            } => self.open_worktree_source(view, path, line, presentation)?,
            HostRequest::FileLayer { path, line } => self.open_file_layer(view, &path, line)?,
            HostRequest::OpenBuffer {
                kind,
                argument,
                focus,
            } => {
                let target = self.preview_source(view).unwrap_or(view);
                self.open_plugin(view, &kind, argument)?;
                if focus && target != self.client_state.focus {
                    self.focus_view(target)?;
                }
            }
            HostRequest::Layer {
                purpose,
                text,
                inline,
            } => self.open_draft_layer(view, purpose, &text, inline)?,
            HostRequest::MiniBuffer {
                purpose,
                text,
                mode,
                key_scope,
                confirmation,
            } => {
                anyhow::ensure!(
                    view == self.client_state.focus,
                    "minibuffer input requires the focused view"
                );
                let input = mode
                    .initial_query()
                    .map_or(MiniBufferInput::Text, MiniBufferInput::Query);
                self.open_prompt(Prompt {
                    kind: PromptKind::MiniBuffer {
                        purpose,
                        confirmation,
                        key_scope: key_scope
                            .as_deref()
                            .map(|scope| self.identities.intern_scope(scope)),
                        input,
                    },
                    cursor: text.len(),
                    text,
                    target: PromptTarget {
                        view,
                        buffer: self.client_state.views[&view].location.buffer,
                    },
                    completion: None,
                    error: None,
                })?;
                self.client_state.key_sequence.clear();
            }
            HostRequest::Preview {
                path,
                content,
                focus,
            } => self.show_preview(page, path, content, focus)?,
            HostRequest::Close => {
                self.close_view_from(view, false)?;
            }
        }
        Ok(())
    }

    fn focus_text_buffer(&mut self, view: ViewId, buffer_id: BufferId, line: usize) -> Result<()> {
        if !matches!(
            self.buffers.get(&buffer_id),
            Some(Buffer::Text(_) | Buffer::Snapshot { .. })
        ) {
            bail!("source text buffer no longer exists");
        }
        let existing = self.client_state.views.iter().find_map(|(&id, view)| {
            if view.location.buffer != buffer_id
                || self.client_state.views.parent(view.id).is_some()
            {
                return None;
            }
            Some(id)
        });
        if let Some(existing) = existing {
            self.focus_view(existing)?;
        } else {
            self.focus_view(view)?;
            self.switch_buffer(buffer_id)?;
        }
        self.buffers
            .get_mut(&buffer_id)
            .and_then(Buffer::text)
            .unwrap()
            .jump_to_line(self.client_state.focus, line);
        self.remember_text();
        Ok(())
    }

    fn open_plugin_file(&mut self, view: ViewId, path: &str, line: usize) -> Result<()> {
        let path = self.plugin_file_path(path)?;
        let existing = self.client_state.views.iter().find_map(|(&id, view)| {
            if self.client_state.views.parent(view.id).is_some() {
                return None;
            }
            match &self.buffers[&view.location.buffer] {
                Buffer::Text(text) if text.path() == Some(path.as_path()) => Some(id),
                _ => None,
            }
        });
        let buffer = if let Some(existing) = existing {
            self.focus_view(existing)?;
            self.client_state.views[&existing].location.buffer
        } else {
            self.ensure_buffer_switch_allowed(view)?;
            let buffer = self.load_file(&path)?;
            self.focus_view(view)?;
            self.switch_buffer(buffer)?;
            buffer
        };
        if let Some(text) = self.buffers.get_mut(&buffer).and_then(Buffer::text) {
            text.jump_to_line(self.client_state.focus, line);
        }
        self.remember_text();
        Ok(())
    }

    fn open_draft_layer(
        &mut self,
        view: ViewId,
        purpose: String,
        text: &str,
        inline: bool,
    ) -> Result<()> {
        if self.client_state.views.child(view).is_some() {
            bail!("view already has a layer");
        }
        self.focus_view(view)?;
        self.cancel_input_context()?;
        let view = self.client_state.focus;
        anyhow::ensure!(
            self.client_state.views.child(view).is_none(),
            "view already has a layer"
        );
        let text = TextBuffer::with_capabilities(
            text,
            self.services.borrow().file_system(),
            self.syntax_provider.clone(),
        );
        let buffer = self.add_buffer(Buffer::Text(text));
        let child = self.create_page(buffer);
        self.client_state.views.attach_layer(
            child,
            LayerAttachment {
                parent: view,
                content: LayerContent::Draft { purpose },
                presentation: if inline {
                    LayerPresentation::Inline
                } else {
                    LayerPresentation::Pane
                },
            },
        );
        self.focus_view(child)?;
        self.buffers
            .get_mut(&buffer)
            .and_then(Buffer::text)
            .unwrap()
            .execute_command(child, "insert")?;
        Ok(())
    }

    fn open_plugin(&mut self, origin: ViewId, kind: &str, argument: Value) -> Result<()> {
        if self
            .client_state
            .views
            .page(origin)
            .navigation
            .root_kind
            .as_deref()
            == Some(kind)
            && (argument.is_null() || argument.as_object().is_some_and(serde_json::Map::is_empty))
        {
            return Ok(());
        }
        let text_source =
            self.plugin_text_source(kind, Some(self.client_state.views[&origin].location.buffer))?;
        let source = self.preview_source(origin).unwrap_or(origin);
        if origin == self.client_state.focus && source != origin {
            self.focus_view(source)?;
        }
        self.open_plugin_navigation(source, kind, argument, text_source)
    }

    fn split(&mut self, origin: ViewId, axis: Axis) -> Result<()> {
        if self
            .client_state
            .help
            .as_ref()
            .is_some_and(|help| help.view == origin)
        {
            return self.help_command(HelpCommand::Pin);
        }
        self.ensure_buffer_switch_allowed(origin)?;
        self.cancel_input_context()?;
        let source = origin;
        let view = self
            .client_state
            .views
            .get(&source)
            .context("source view no longer exists")?;
        self.ensure_buffer_switch_allowed(source)?;
        let mut location = view.location.clone();
        location.plugin_configuration =
            view.location
                .plugin_configuration
                .as_ref()
                .map(|configuration| {
                    Rc::new(PluginViewConfiguration {
                        initialized_generation: configuration.initialized_generation.clone(),
                        initializing_generation: Cell::default(),
                    })
                });
        let buffer = location.buffer;
        let target = self.create_page(buffer);
        if self
            .client_state
            .views
            .main(self.client_state.views.page_id(source))
            == source
        {
            self.client_state.views.navigation_mut(target).root_kind = self
                .client_state
                .views
                .page(source)
                .navigation
                .root_kind
                .clone();
        }
        let view = self.client_state.views.get_mut(&target).unwrap();
        view.location = location;
        if let Some(text) = self.buffers.get_mut(&buffer).and_then(Buffer::text) {
            text.clone_view(source, target);
        }
        self.client_state.layout.as_mut().unwrap().split(
            self.client_state.views.page_id(source),
            self.client_state.views.page_id(target),
            axis,
        );
        self.activate_view(target);
        self.dispatch(target, "view_cloned", json!({"source_view":source}))?;
        Ok(())
    }

    fn focus_next(&mut self) -> Result<()> {
        let leaves = self
            .visible_rectangles()
            .into_iter()
            .filter_map(|(target, _)| match target {
                RenderTarget::View(id) => Some(id),
                RenderTarget::Surface { .. } => None,
            })
            .collect::<Vec<_>>();
        let mut root = self.client_state.focus;
        while !leaves.contains(&root)
            && let Some(parent) = self.client_state.views.parent(root)
        {
            root = parent;
        }
        let current = leaves.iter().position(|id| *id == root).unwrap_or(0);
        let mut target = leaves[(current + 1) % leaves.len()];
        while let Some(layer) = self.client_state.views.child(target) {
            target = layer;
        }
        self.focus_view(target)?;
        self.remember_text();
        Ok(())
    }

    fn focus_direction(&mut self, direction: ViewDirection) -> Result<()> {
        let rectangles = self
            .visible_rectangles()
            .into_iter()
            .filter_map(|(target, rect)| match target {
                RenderTarget::View(id) => Some((id, rect)),
                RenderTarget::Surface { .. } => None,
            })
            .collect::<Vec<_>>();
        let mut root = self.client_state.focus;
        while !rectangles.iter().any(|(id, _)| *id == root)
            && let Some(parent) = self.client_state.views.parent(root)
        {
            root = parent;
        }
        let target = direction.adjacent(root, &rectangles);
        if let Some(mut target) = target {
            while let Some(layer) = self.client_state.views.child(target) {
                target = layer;
            }
            self.focus_view(target)?;
            self.remember_text();
        }
        Ok(())
    }

    fn request_workspace_close(&mut self, buffer: BufferId, force: bool) -> Result<()> {
        anyhow::ensure!(
            self.projected_client_workspace().buffers.contains(&buffer),
            "view is not a workspace buffer"
        );
        let id = self.id();
        self.client_state
            .client_actions
            .push(zess_protocol::ClientAction {
                id,
                kind: zess_protocol::ClientActionKind::Close {
                    buffer_id: buffer,
                    force,
                },
            });
        Ok(())
    }

    fn close_view(&mut self, force: bool) -> Result<()> {
        if self.client_state.help.is_some() {
            return self.help_command(HelpCommand::Close);
        }
        let page = self.client_state.views.page_id(self.client_state.focus);
        if let Some(mut child) = self.client_state.views.layer_in_page(page) {
            while let Some(next) = self.client_state.views.child(child) {
                child = next;
            }
            self.focus_view(child)?;
            return self.close_view(force);
        }
        let focused = self.client_state.focus;
        let buffer = self.client_state.views[&focused].location.buffer;
        if matches!(self.buffers[&buffer], Buffer::PreviewDiff { .. })
            && let Some(source) = self.preview_source(focused)
        {
            return self.focus_view(source);
        }
        let id = self.client_state.views.main(page);
        if self.close_plugin_navigation(page, force)? {
            return Ok(());
        }
        let buffer = self.client_state.views[&id].location.buffer;
        if self.client_state.views.parent(id).is_none()
            && self.projected_client_workspace().buffers.contains(&buffer)
        {
            return self.request_workspace_close(buffer, force);
        }
        let return_to = self.client_state.views[&id]
            .return_to
            .and_then(|target| self.client_state.views.resolve_focus(target))
            .map(|mut target| {
                while let Some(parent) = self.client_state.views.parent(target) {
                    target = parent;
                }
                target
            });
        let view = &self.client_state.views[&id];
        if (self.client_state.views.parent(view.id).is_none()
            || matches!(
                self.client_state.views.layer_content(view.id),
                Some(LayerContent::File)
            ))
            && !force
            && matches!(&self.buffers[&view.location.buffer], Buffer::Text(text) if text.modified())
        {
            bail!("unsaved buffer; :w or :q!");
        }
        self.leave_page(page)?;
        let view = &self.client_state.views[&id];
        if let Some(parent) = self.client_state.views.parent(view.id) {
            return self.close_layer(id, parent, force);
        }
        self.retire_page(page)?;
        self.client_state.layout = self
            .client_state
            .layout
            .take()
            .and_then(|layout| layout.remove(page));
        if self.client_state.layout.is_none() {
            let buffer = self
                .projected_client_workspace()
                .current
                .context("no workspace buffer to display")?;
            self.add_initial_view(buffer);
        } else {
            let mut leaves = Vec::new();
            self.client_state
                .layout
                .as_ref()
                .unwrap()
                .leaves(&mut leaves);
            let mut focus = return_to
                .filter(|id| {
                    self.client_state.views.contains_key(id)
                        && leaves.contains(&self.client_state.views.page_id(*id))
                })
                .unwrap_or_else(|| self.first_layout_view());
            while let Some(layer) = self.client_state.views.child(focus) {
                focus = layer;
            }
            self.activate_view(focus);
            self.remember_text();
        }
        Ok(())
    }

    fn close_layer(&mut self, id: ViewId, parent: ViewId, force: bool) -> Result<()> {
        let page = self.client_state.views.page_id(id);
        let buffer = self.client_state.views[&id].location.buffer;
        let purpose = match self.client_state.views.layer_content(id) {
            Some(LayerContent::File) => None,
            Some(LayerContent::Draft { purpose }) => Some(purpose.clone()),
            None => unreachable!("a view with a parent must have layer content"),
        };
        let file_layer = purpose.is_none();
        if let Some(purpose) = purpose {
            let text = self
                .buffers
                .get_mut(&buffer)
                .and_then(Buffer::text)
                .unwrap()
                .text();
            self.client_state
                .views
                .get_mut(&parent)
                .unwrap()
                .location
                .memories
                .insert(format!("draft:{purpose}"), json!({"text":text}));
            if self.scripts.is_some() {
                self.dispatch(
                    parent,
                    "layer_result",
                    layer_result(&purpose, &text, force, None),
                )?;
            } else if !force {
                bail!(
                    "plugin runtime unavailable; draft retained in the layer until :config-reload succeeds"
                );
            }
        }
        self.client_state.views.detach_layer(id);
        self.retire_page(page)?;
        self.remove_file_watch(buffer);
        self.buffers.remove(&buffer);
        self.activate_view(parent);
        if file_layer {
            self.remember_text();
        }
        Ok(())
    }

    fn close_view_from(&mut self, origin: ViewId, force: bool) -> Result<()> {
        if origin == self.client_state.focus {
            return self.close_view(force);
        }
        let page = self.client_state.views.page_id(origin);
        if self.close_plugin_navigation(page, force)? {
            return Ok(());
        }
        let buffer = self.client_state.views[&origin].location.buffer;
        self.request_workspace_close(buffer, force)
    }

    fn forget_workspace_buffer(&mut self, buffer: BufferId, replacement: BufferId) {
        let text_replacement =
            matches!(self.buffers.get(&replacement), Some(Buffer::Text(_))).then_some(replacement);
        let retained = self.retained_by_other_client(buffer);
        for (&id, value) in &mut self.buffers {
            if let Buffer::Data { text_source, .. } = value
                && *text_source == Some(buffer)
                && (!retained || self.client_state.views.references_buffer(id))
            {
                *text_source = text_replacement;
            }
        }
        self.client_state
            .forget_buffer(buffer, replacement, text_replacement);
        if !retained {
            self.remove_file_watch(buffer);
            self.buffers.remove(&buffer);
        }
    }

    fn discard_scratch(&mut self, buffer: BufferId, replacement: BufferId) -> Result<()> {
        anyhow::ensure!(
            !self.drafts.contains(buffer)
                && matches!(self.buffers.get(&buffer), Some(Buffer::Text(text)) if text.path().is_none() && !text.modified()),
            "scratch buffer is no longer empty and unnamed"
        );
        anyhow::ensure!(
            buffer != replacement
                && self.document(replacement).is_some()
                && self
                    .projected_client_workspace()
                    .buffers
                    .contains(&replacement),
            "replacement document is no longer in the workspace"
        );
        let text = self
            .buffers
            .get_mut(&replacement)
            .and_then(Buffer::text)
            .expect("the replacement document is an open text buffer");
        self.client_state.replace_scratch(buffer, replacement, text);
        self.forget_workspace_buffer(buffer, replacement);
        Ok(())
    }

    fn close_client_buffer(
        &mut self,
        action_id: u64,
        buffer: BufferId,
        replacement: Option<BufferId>,
        force: bool,
    ) -> Result<BufferId> {
        let index = self
            .client_state
            .client_actions
            .iter()
            .position(|action| {
                action.id == action_id
                    && action.kind
                        == (zess_protocol::ClientActionKind::Close {
                            buffer_id: buffer,
                            force,
                        })
            })
            .context("close request is no longer pending")?;
        self.client_state.client_actions.remove(index);
        anyhow::ensure!(
            self.client_state.client_workspace.buffers.contains(&buffer),
            "buffer is no longer in the workspace"
        );
        if !force
            && match self.buffers.get(&buffer) {
                Some(Buffer::Text(text)) => text.modified(),
                Some(Buffer::Data { modified, .. }) => *modified,
                _ => false,
            }
        {
            bail!("unsaved buffer; :w or :q!");
        }
        let replacement = if let Some(id) = replacement {
            anyhow::ensure!(
                id != buffer && self.client_state.client_workspace.buffers.contains(&id),
                "replacement buffer is not in the workspace"
            );
            id
        } else {
            anyhow::ensure!(
                self.client_state.client_workspace.buffers.len() == 1,
                "replacement buffer is required"
            );
            let text = TextBuffer::with_capabilities(
                "",
                self.services.borrow().file_system(),
                self.syntax_provider.clone(),
            );
            let id = self.add_buffer(Buffer::Text(text));
            self.client_state.client_workspace.buffers.push(id);
            id
        };
        let views: Vec<_> = self
            .client_state
            .views
            .values()
            .filter(|view| {
                view.location.buffer == buffer
                    && self.client_state.views.parent(view.id).is_none()
                    && self
                        .client_state
                        .views
                        .main(self.client_state.views.page_id(view.id))
                        == view.id
            })
            .map(|view| view.id)
            .collect();
        for view in views {
            self.focus_view(view)?;
            self.switch_buffer(replacement)?;
        }
        self.client_state.client_workspace.current = Some(replacement);
        self.forget_workspace_buffer(buffer, replacement);
        Ok(replacement)
    }

    fn projected_client_workspace(&self) -> zess_protocol::ClientWorkspace {
        let mut workspace = self.client_state.client_workspace.clone();
        for action in &self.client_state.client_actions {
            workspace.apply(&action.kind);
        }
        workspace
    }

    fn force_client_exit(
        &mut self,
        buffers: &[BufferId],
        models: &[zess_protocol::resource::PageId],
    ) -> Result<()> {
        anyhow::ensure!(
            buffers
                .iter()
                .all(|id| self.client_state.stack_documents.contains(id)),
            "the selected documents changed before exit"
        );
        let entries = std::mem::take(&mut self.client_state.stack_documents);
        for &buffer in buffers {
            if self.document(buffer).is_some_and(TextBuffer::modified)
                && let Err(error) = self.discard_document(buffer)
            {
                self.client_state.stack_documents = entries;
                return Err(error);
            }
        }
        for &model in models {
            self.discard_page_model(model);
        }
        self.client_state.discard_review_drafts();
        Ok(())
    }

    fn client_exit(
        &mut self,
        action_id: u64,
        buffer: BufferId,
        policy: zess_plugin::OnClientExit,
    ) -> Result<()> {
        let (index, force) = self
            .client_state
            .client_actions
            .iter()
            .enumerate()
            .find_map(|(index, action)| match action.kind {
                zess_protocol::ClientActionKind::Close { buffer_id, force }
                    if action.id == action_id && buffer_id == buffer =>
                {
                    Some((index, force))
                }
                _ => None,
            })
            .context("quit request is no longer pending")?;
        self.client_state.client_actions.remove(index);
        self.client_state.client_actions.retain(|action| !matches!(action.kind, zess_protocol::ClientActionKind::Close { buffer_id, .. } if buffer_id == buffer));
        if force {
            self.client_state.discard_review_drafts();
        } else {
            anyhow::ensure!(
                !self
                    .active_client
                    .as_deref()
                    .is_some_and(|client| self.has_deferred_page_editor(client)),
                "finish the input draft or detach to resume it later"
            );
            anyhow::ensure!(
                !self.client_state.has_review_drafts(),
                "publish your review drafts or detach to resume them later"
            );
        }
        anyhow::ensure!(
            force || policy == zess_plugin::OnClientExit::Keep || !self.modified(),
            "unsaved buffers; save them before quitting"
        );
        Ok(())
    }

    fn refresh_context_plugins(&mut self) -> Result<()> {
        let ids = self
            .client_state
            .views
            .iter()
            .map(|(&id, _)| id)
            .collect::<Vec<_>>();
        for id in ids {
            if self.client_state.views.get(&id).is_some() {
                self.refresh_context_plugin(id)?;
            }
        }
        Ok(())
    }

    pub fn command(&mut self, command: &str) -> Result<()> {
        self.execute_command_line(command, None)
    }

    fn theme_style_context(
        &self,
        terminal_blends: zess_ui::TerminalBlends,
    ) -> zess_ui::ThemeStyleContext {
        zess_ui::ThemeStyleContext {
            terminal_blends,
            git: self.services.borrow().git_styles(),
        }
    }
}
