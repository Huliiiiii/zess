use std::collections::HashMap;
use std::path::PathBuf;

use serde::{Deserialize, Serialize};
use zess_ui::Span;

pub mod bindings;
pub mod chunks;
pub mod document;
pub mod editor_events;
pub mod plugin;
pub mod workspace_view;

pub mod resource;

mod connection_error;
pub mod restart;

#[cfg(test)]
mod tests;

pub use connection_error::{ConnectionError, Retriable};
pub use restart::RestartWorkspace;

pub const MAX_MESSAGE_BYTES: usize = 16 * 1024 * 1024;
pub const MAX_INPUT_BYTES: usize = 1024 * 1024;
pub const PROTOCOL_VERSION: u32 = 45;

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct VersionInfo {
    /// Zero denotes a peer with no advertised protocol version.
    #[serde(default)]
    pub protocol_version: u32,
    pub build_id: String,
}

#[derive(Debug)]
pub struct ProtocolMismatch {
    pub expected: VersionInfo,
    pub actual: VersionInfo,
}

impl std::fmt::Display for ProtocolMismatch {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            formatter,
            "zess protocol mismatch: expected protocol {} (build {}), received protocol {} (build {})",
            self.expected.protocol_version,
            self.expected.build_id,
            self.actual.protocol_version,
            self.actual.build_id,
        )?;
        if self.actual.protocol_version == 0 {
            formatter.write_str(" (peer did not advertise a protocol version)")?;
        }
        Ok(())
    }
}

impl std::error::Error for ProtocolMismatch {}

impl Retriable for ProtocolMismatch {
    fn is_retriable(&self) -> bool {
        false
    }
}

impl From<ProtocolMismatch> for ConnectionError {
    fn from(error: ProtocolMismatch) -> Self {
        Self::new(error)
    }
}

impl VersionInfo {
    pub fn new(build_id: impl Into<String>) -> Self {
        Self {
            protocol_version: PROTOCOL_VERSION,
            build_id: build_id.into(),
        }
    }

    pub fn check_compatible(&self, actual: &Self) -> Result<(), ProtocolMismatch> {
        if self.protocol_version != 0 && self.protocol_version == actual.protocol_version {
            Ok(())
        } else {
            Err(ProtocolMismatch {
                expected: self.clone(),
                actual: actual.clone(),
            })
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ClientExitDisposition {
    Retained,
    Stopping,
}

#[derive(Clone, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(transparent)]
pub struct ServerInstanceId(pub String);

#[derive(Clone, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(transparent)]
pub struct SessionId(pub String);

/// Identifies an operation within a client. First submissions use increasing IDs
/// starting at 1, and retries reuse the original ID.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(transparent)]
pub struct RequestId(pub u64);

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct SessionStatus {
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub message: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub errors: Vec<zess_error::ErrorReport>,
}

impl SessionStatus {
    pub const fn is_empty(&self) -> bool {
        self.message.is_empty() && self.errors.is_empty()
    }

    pub fn from_error(error: &anyhow::Error) -> Self {
        zess_error::ErrorReport::capture(error).into()
    }
}

impl From<String> for SessionStatus {
    fn from(message: String) -> Self {
        Self {
            message,
            ..Self::default()
        }
    }
}

impl From<&str> for SessionStatus {
    fn from(message: &str) -> Self {
        message.to_owned().into()
    }
}

impl From<zess_error::ErrorReport> for SessionStatus {
    fn from(error: zess_error::ErrorReport) -> Self {
        Self {
            errors: vec![error],
            ..Self::default()
        }
    }
}

impl std::fmt::Display for SessionStatus {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let mut needs_separator = !self.message.is_empty();
        formatter.write_str(&self.message)?;
        for error in &self.errors {
            if needs_separator {
                formatter.write_str("\n")?;
            }
            write!(formatter, "{error:#}")?;
            needs_separator = true;
        }
        Ok(())
    }
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct SessionSnapshot {
    pub workspace_root: String,
    pub editor_hooks: editor_events::EditorHooks,
    pub editor_options: zess_plugin::EditorOptions,
    pub text_options: serde_json::Value,
    pub styles: HashMap<String, zess_ui::TextStyle>,
    #[serde(default, skip_serializing_if = "zess_ui::ThemeStyleContext::is_empty")]
    pub theme_style_context: zess_ui::ThemeStyleContext,
    pub views: Vec<ViewSnapshot>,
    pub surfaces: Vec<SurfaceSnapshot>,
    pub layout: Vec<ViewArea>,
    pub focused_view: Option<u64>,
    pub prompt: Option<PromptSnapshot>,
    pub status: SessionStatus,
    pub modified: bool,
    pub buffers: Vec<BufferSummary>,
    pub workspace: ClientWorkspace,
    pub client_actions: Vec<ClientAction>,
}

impl SessionSnapshot {
    /// Checks references and text positions before the client adopts the snapshot.
    pub fn validate(&self) -> Result<(), &'static str> {
        if self
            .focused_view
            .is_some_and(|id| !self.views.iter().any(|view| view.view_id == id))
        {
            return Err("focused view is missing");
        }
        for view in &self.views {
            if let ViewSelection::Text { ranges, primary } = &view.selection
                && *primary >= ranges.len()
            {
                return Err("text view has no primary selection");
            }
        }

        if let Some(prompt) = &self.prompt {
            if !self.views.iter().any(|view| {
                view.view_id == prompt.owner_view && view.buffer_id == prompt.owner_buffer
            }) {
                return Err("prompt owner is missing");
            }
            if !prompt.text.is_char_boundary(prompt.cursor) {
                return Err("prompt cursor is outside its input");
            }
        }
        for (content, metrics) in self
            .views
            .iter()
            .map(|view| (&view.content, &view.text_metrics))
            .chain(
                self.surfaces
                    .iter()
                    .map(|surface| (&surface.content, &surface.text_metrics)),
            )
        {
            if let ViewContent::Text { lines } = content {
                let metrics = metrics
                    .as_ref()
                    .ok_or("text viewport has no document metrics")?;
                if metrics.tab_width == 0
                    || metrics.line_count == 0
                    || metrics
                        .cursor_line
                        .is_some_and(|line| line >= metrics.line_count)
                {
                    return Err("text viewport has invalid document metrics");
                }
                for line in lines {
                    if line.line >= metrics.line_count
                        || line
                            .first_char
                            .checked_add(line.text.chars().count())
                            .is_none()
                    {
                        return Err("text viewport contains an invalid source range");
                    }
                }
            }
        }

        for area in &self.layout {
            let exists = match (area.view_id, area.page_id, &area.slot_id) {
                (Some(id), None, None) => self
                    .views
                    .iter()
                    .any(|view| view.view_id == id && view.buffer_id == area.buffer_id),
                (None, Some(page), Some(slot)) => self.surfaces.iter().any(|surface| {
                    surface.page_id == page
                        && surface.slot_id == *slot
                        && surface.buffer_id == area.buffer_id
                }),
                _ => false,
            };
            if !exists {
                return Err("layout refers to a missing view or surface");
            }
        }
        Ok(())
    }
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct DocumentDiagnostics {
    pub version: u64,
    pub ranges: Vec<std::ops::Range<usize>>,
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct LanguageCapabilities {
    #[serde(
        rename = "definition_supported",
        default,
        skip_serializing_if = "std::ops::Not::not"
    )]
    pub definition: bool,
    #[serde(
        rename = "symbol_name_supported",
        default,
        skip_serializing_if = "std::ops::Not::not"
    )]
    pub symbol_name: bool,
    #[serde(
        rename = "references_supported",
        default,
        skip_serializing_if = "std::ops::Not::not"
    )]
    pub references: bool,
    #[serde(
        rename = "code_action_supported",
        default,
        skip_serializing_if = "std::ops::Not::not"
    )]
    pub code_action: bool,
    #[serde(
        rename = "format_supported",
        default,
        skip_serializing_if = "std::ops::Not::not"
    )]
    pub format: bool,
    #[serde(
        rename = "inlay_hints_supported",
        default,
        skip_serializing_if = "std::ops::Not::not"
    )]
    pub inlay_hints: bool,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct BufferSummary {
    pub id: u64,
    pub kind: BufferKind,
    pub modified: bool,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub deleted: bool,
    #[serde(flatten)]
    pub language: LanguageCapabilities,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub diagnostics: Option<DocumentDiagnostics>,
}

pub const DEFINITION_KEY_SCOPE: &str = "lsp-definition";
pub const REFERENCES_KEY_SCOPE: &str = "lsp-references";
pub const CODE_ACTION_KEY_SCOPE: &str = "lsp-code-action";
pub const FORMAT_KEY_SCOPE: &str = "language-format";
pub const INLAY_HINTS_KEY_SCOPE: &str = "lsp-inlay-hints";
pub use zess_plugin::FILTER_LIST_KEY_SCOPE;
pub const GOTO_DEFINITION_COMMAND: &str = "goto-definition";
pub const GOTO_REFERENCES_COMMAND: &str = "goto-references";
pub const CODE_ACTION_COMMAND: &str = "code-action";
pub const FORMAT_COMMAND: &str = "format";
pub const TOGGLE_INLAY_HINTS_COMMAND: &str = "toggle-inlay-hints";

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct CodeActionRequestId(pub u64);

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct CodeActionRequest {
    pub id: CodeActionRequestId,
    pub buffer_id: u64,
    pub version: u64,
    pub range: TextRange,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct CodeActionMenu {
    pub menu: CodeActionMenuId,
    pub items: Vec<CodeActionItem>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct CodeActionMenuId(pub u64);

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct CodeActionItem {
    pub title: String,
    pub kind: Option<String>,
    pub server: String,
    pub preferred: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub struct ProjectTransactionId(pub u64);

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct DocumentRanges {
    pub buffer_id: u64,
    pub version: u64,
    /// The document already contained unsaved work when the results or edits were produced.
    pub modified_before_edit: bool,
    /// Half-open character ranges in this version of the full document.
    pub ranges: Vec<std::ops::Range<usize>>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProjectTransaction {
    pub id: ProjectTransactionId,
    pub title: String,
    pub documents: Vec<ProjectDocumentEdit>,
}

pub use DocumentRanges as ProjectDocumentEdit;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ProjectHistoryDirection {
    Undo,
    Redo,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct SymbolPosition {
    pub buffer_id: u64,
    pub version: u64,
    pub row: usize,
    pub column: usize,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct InlayHintRequest {
    pub id: u64,
    pub buffer_id: u64,
    pub version: u64,
    /// Zero-based logical lines, excluding the end line.
    pub lines: std::ops::Range<usize>,
}

#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum InlayHintKind {
    Type,
    Parameter,
    Other,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct InlayHint {
    /// Character offset in the requested document version.
    pub position: usize,
    pub label: String,
    pub kind: InlayHintKind,
    pub padding_left: bool,
    pub padding_right: bool,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum BufferKind {
    Text {
        path: Option<String>,
    },
    Draft {
        key: String,
    },
    Data {
        name: String,
    },
    Snapshot {
        id: zess_plugin::SnapshotId,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        title: Option<String>,
    },
    Preview,
    Items {
        name: String,
    },
}

impl BufferKind {
    pub const fn is_document(&self) -> bool {
        matches!(
            self,
            Self::Text { .. } | Self::Draft { .. } | Self::Snapshot { .. }
        )
    }
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct ClientWorkspace {
    pub buffers: Vec<u64>,
    pub current: Option<u64>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ClientAction {
    pub id: u64,
    pub kind: ClientActionKind,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum ClientActionKind {
    OpenDirectoryPage { page: zess_plugin::DirectoryPage },
    OpenPage { source: resource::PageSource },
    OpenFileLayer { buffer_id: u64 },
    Open { buffer_id: u64 },
    Activate { buffer_id: u64 },
    Forget { buffer_id: u64 },
    Close { buffer_id: u64, force: bool },
}

impl ClientWorkspace {
    pub fn apply(&mut self, action: &ClientActionKind) {
        match *action {
            ClientActionKind::Open { buffer_id } => {
                if !self.buffers.contains(&buffer_id) {
                    self.buffers.push(buffer_id);
                }
            }
            ClientActionKind::Activate { buffer_id } => self.current = Some(buffer_id),
            ClientActionKind::Forget { buffer_id } => {
                self.buffers.retain(|id| *id != buffer_id);
                if self.current == Some(buffer_id) {
                    self.current = None;
                }
            }
            ClientActionKind::OpenDirectoryPage { .. }
            | ClientActionKind::OpenPage { .. }
            | ClientActionKind::OpenFileLayer { .. }
            | ClientActionKind::Close { .. } => {}
        }
    }
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct SurfaceSnapshot {
    pub text_metrics: Option<TextMetrics>,
    pub column_alignment: zess_ui::ColumnAlignment,
    pub soft_wrap: bool,
    pub page_id: u64,
    pub slot_id: String,
    pub buffer_id: u64,
    pub header: String,
    pub loading: bool,
    pub content: ViewContent,
    pub scroll: usize,
    pub horizontal_scroll: usize,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ViewSnapshot {
    pub text_metrics: Option<TextMetrics>,
    pub statusline: Option<zess_plugin::StatusLine>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub options: Option<serde_json::Value>,
    pub key_scopes: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub command_buffer_kind: Option<String>,
    pub view_id: u64,
    pub buffer_id: u64,
    pub kind: String,
    pub title: String,
    pub header: String,
    pub tabs: Vec<zess_ui::DisplayTab>,
    pub loading: bool,
    pub column_alignment: zess_ui::ColumnAlignment,
    #[serde(default)]
    pub right_inset: usize,
    pub version: Option<u64>,
    pub mode: String,
    pub content: ViewContent,
    pub selection: ViewSelection,
    pub scroll: usize,
    pub horizontal_scroll: usize,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum ViewContent {
    Text { lines: Vec<VisibleTextLine> },
    Items { rows: Vec<SemanticRow> },
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct TextMetrics {
    pub line_count: usize,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cursor_line: Option<usize>,
    pub tab_width: usize,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct SourceHighlight {
    pub start: usize,
    pub end: usize,
    pub style: String,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct VisibleTextLine {
    pub line: usize,
    pub first_char: usize,
    pub first_column: usize,
    pub end_of_line: bool,
    pub highlights: Vec<SourceHighlight>,
    pub text: String,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct SemanticRow {
    pub line_number: Option<usize>,
    pub id: String,
    pub text: String,
    /// Byte ranges of matches in `text`.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub matches: Vec<std::ops::Range<usize>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub highlight: Option<zess_ui::LabelHighlight>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub prefix: Vec<Span>,
    pub cells: Vec<Vec<Span>>,
    pub style: String,
    pub depth: usize,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum ViewSelection {
    Text {
        ranges: Vec<TextRange>,
        primary: usize,
    },
    Items {
        ids: Vec<String>,
        primary: Option<String>,
    },
    None,
}

#[derive(Clone, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct TextRange {
    pub anchor: usize,
    pub head: usize,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ViewArea {
    pub view_id: Option<u64>,
    pub page_id: Option<u64>,
    pub slot_id: Option<String>,
    pub buffer_id: u64,
    pub x: usize,
    pub y: usize,
    pub width: usize,
    pub height: usize,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct PromptSnapshot {
    pub label: String,
    pub owner_buffer: u64,
    pub kind: String,
    pub text: String,
    pub cursor: usize,
    pub error: Option<String>,
    pub owner_view: u64,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct SessionDelta {
    pub editor_hooks: editor_events::EditorHooks,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub editor_options: Option<zess_plugin::EditorOptions>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub text_options: Option<serde_json::Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub styles: Option<HashMap<String, zess_ui::TextStyle>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub theme_style_context: Option<zess_ui::ThemeStyleContext>,
    pub changed_views: Vec<ViewSnapshot>,
    pub surfaces: Vec<SurfaceSnapshot>,
    pub removed_views: Vec<u64>,
    pub layout: Vec<ViewArea>,
    pub focused_view: Option<u64>,
    pub prompt: Option<PromptSnapshot>,
    pub status: SessionStatus,
    pub modified: bool,
    pub buffers: Vec<BufferSummary>,
    pub workspace: ClientWorkspace,
    pub client_actions: Vec<ClientAction>,
}

impl SessionDelta {
    pub fn between(previous: &SessionSnapshot, next: &SessionSnapshot) -> Self {
        Self {
            editor_hooks: next.editor_hooks,
            editor_options: (previous.editor_options != next.editor_options)
                .then_some(next.editor_options),
            text_options: (previous.text_options != next.text_options)
                .then(|| next.text_options.clone()),
            styles: (previous.styles != next.styles).then(|| next.styles.clone()),
            theme_style_context: (previous.theme_style_context != next.theme_style_context)
                .then(|| next.theme_style_context.clone()),
            changed_views: next
                .views
                .iter()
                .filter(|view| {
                    previous
                        .views
                        .iter()
                        .find(|old| old.view_id == view.view_id)
                        != Some(*view)
                })
                .cloned()
                .collect(),
            removed_views: previous
                .views
                .iter()
                .filter(|view| !next.views.iter().any(|new| new.view_id == view.view_id))
                .map(|view| view.view_id)
                .collect(),
            surfaces: next.surfaces.clone(),
            layout: next.layout.clone(),
            focused_view: next.focused_view,
            prompt: next.prompt.clone(),
            status: next.status.clone(),
            modified: next.modified,
            buffers: next.buffers.clone(),
            workspace: next.workspace.clone(),
            client_actions: next.client_actions.clone(),
        }
    }

    pub fn apply(self, state: &mut SessionSnapshot) {
        state.editor_hooks = self.editor_hooks;
        if let Some(options) = self.editor_options {
            state.editor_options = options;
        }
        if let Some(options) = self.text_options {
            state.text_options = options;
        }
        if let Some(styles) = self.styles {
            state.styles = styles;
        }
        if let Some(context) = self.theme_style_context {
            state.theme_style_context = context;
        }
        state
            .views
            .retain(|view| !self.removed_views.contains(&view.view_id));
        for view in self.changed_views {
            if let Some(previous) = state
                .views
                .iter_mut()
                .find(|old| old.view_id == view.view_id)
            {
                *previous = view;
            } else {
                state.views.push(view);
            }
        }
        state.views.sort_by_key(|view| view.view_id);
        state.surfaces = self.surfaces;
        state.layout = self.layout;
        state.focused_view = self.focused_view;
        state.prompt = self.prompt;
        state.status = self.status;
        state.modified = self.modified;
        state.buffers = self.buffers;
        state.workspace = self.workspace;
        state.client_actions = self.client_actions;
    }
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum CommandTarget {
    View {
        view_id: u64,
        buffer_id: u64,
    },
    Page {
        subscription_id: u64,
        input: resource::PageCommandInput,
    },
    Document {
        buffer_id: u64,
    },
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum CommandAction {
    OpenReviewSource {
        thread: zess_plugin::review::ThreadId,
    },
    PublishReview {
        drafts: Vec<zess_plugin::review::ReviewDraft>,
    },
    Observe {
        source: editor_events::EventSource,
        event: editor_events::EditorEvent,
    },
    AcknowledgeClientAction {
        action_id: u64,
    },
    CloseBuffer {
        action_id: u64,
        buffer_id: u64,
        replacement: Option<u64>,
        force: bool,
    },
    ClientExit {
        action_id: u64,
        buffer_id: u64,
    },
    /// Exit after discarding only the unsaved targets of the last group of layers.
    ForceClientExit {
        buffers: Vec<u64>,
        models: Vec<resource::PageId>,
    },
    StopSession {
        target: CommandTarget,
    },
    SetTheme {
        target: CommandTarget,
        name: String,
    },
    ClosePageDocument {
        buffer_id: u64,
        force: bool,
    },
    DiscardDocument {
        buffer_id: u64,
    },
    SavePage {
        model: resource::PageId,
    },
    ApplyPagePatch {
        subscription_id: u64,
        request: resource::PagePatch,
    },
    ApplyProjectChanges {
        subscription_id: u64,
        changes: Vec<resource::ProjectChange>,
    },
    StageWorktreeDeletion {
        subscription_id: u64,
        path: String,
        index: zess_git::IndexIdentity,
        selection: zess_git::DeletionSelection,
    },
    RestoreWorktreeDeletion {
        subscription_id: u64,
        path: String,
        index: zess_git::IndexIdentity,
        selection: zess_git::DeletionSelection,
    },
    PagePrompt {
        subscription_id: u64,
        input: resource::PageCommandInput,
        purpose: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        confirmation: Option<String>,
        text: String,
        cancelled: bool,
    },
    Invoke {
        target: CommandTarget,
        name: String,
        argument: serde_json::Value,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        document: Option<document::ScriptDocument>,
    },
    Request {
        target: CommandTarget,
        request: zess_plugin::HostRequest,
    },
    OpenDocument {
        path: Option<String>,
    },
    OpenComparisonSource {
        source_buffer_id: u64,
        path: String,
        line: usize,
    },
    OpenFileReferences {
        source_path: Option<String>,
        references: Vec<String>,
    },
    GotoDefinition {
        buffer_id: u64,
        row: usize,
        column: usize,
    },
    GotoReferences {
        buffer_id: u64,
        row: usize,
        column: usize,
    },
    ProjectHistory {
        transaction: ProjectTransactionId,
        direction: ProjectHistoryDirection,
    },
    ApplyCodeAction {
        menu: CodeActionMenuId,
        index: usize,
    },
    FormatDocument {
        buffer_id: u64,
        version: u64,
    },
    DiscardScratch {
        buffer_id: u64,
        replacement: u64,
    },
    ReloadDocument {
        buffer_id: u64,
        path: String,
        version: u64,
    },
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "status", rename_all = "snake_case")]
pub enum OperationResult {
    Pending,
    Completed {
        outcome: CommandOutcome,
        state_revision: u64,
    },
    Unknown,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum CommandOutcome {
    Applied,
    /// The operation started this status scan after its Git write.
    GitUpdated {
        scan: zess_git::GitStatusRevision,
    },
    ClientRequest {
        request: zess_plugin::HostRequest,
    },
    Yanked {
        values: Vec<String>,
        register: char,
    },
    Message {
        message: String,
    },
    Status {
        status: SessionStatus,
    },
    BufferClosed {
        buffer_id: u64,
        replacement: u64,
    },
    PageDocumentClosed {
        buffer_id: u64,
    },
    PageApplied {
        page_id: resource::PageId,
        subscription_id: u64,
        navigation: Vec<zess_plugin::Navigation>,
        document: Option<resource::PageDocument>,
    },
    DocumentOpened {
        buffer_id: u64,
    },
    ReviewSourceOpened {
        buffer_id: u64,
        version: u64,
        start_line: usize,
        end_line: usize,
    },
    DocumentLocationOpened {
        buffer_id: u64,
        position: Option<usize>,
        version: u64,
    },
    DefinitionFound {
        source_buffer_id: u64,
        source_version: u64,
        buffer_id: u64,
        position: usize,
        version: u64,
    },
    ReferencesFound {
        source_buffer_id: u64,
        source_version: u64,
        locations: Vec<resource::ReferenceLocation>,
    },
    ProjectEdited {
        transaction: ProjectTransaction,
        error: Option<zess_error::ErrorReport>,
    },
    ProjectHistoryChanged {
        transaction: ProjectTransaction,
        direction: ProjectHistoryDirection,
    },
    ScratchDiscarded {
        buffer_id: u64,
        replacement: u64,
    },
    Saved {
        buffer_id: u64,
        version: u64,
    },
    DocumentReloaded {
        buffer_id: u64,
        version: u64,
        status: SessionStatus,
    },
    Failed {
        #[serde(flatten)]
        error: zess_error::ErrorReport,
    },
}

impl CommandOutcome {
    pub fn from_status(status: SessionStatus) -> Self {
        if !status.errors.is_empty() {
            Self::Status { status }
        } else if status.message.is_empty() {
            Self::Applied
        } else {
            Self::Message {
                message: status.message,
            }
        }
    }
}

#[derive(Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum ClientMessage {
    PluginCall {
        expected_instance: ServerInstanceId,
        session_id: SessionId,
    },
    Document(document::DocumentRequest),
    CodeActions {
        request: CodeActionRequest,
    },
    CancelCodeActions {
        id: CodeActionRequestId,
    },
    DismissCodeActions {
        menu: CodeActionMenuId,
    },
    CopySymbolName {
        id: u64,
        position: SymbolPosition,
    },
    InlayHints {
        view_id: u64,
        /// None cancels the outstanding request for this view.
        request: Option<InlayHintRequest>,
    },
    ClaimPendingSession {
        pid: u32,
    },
    ConfirmAttach,
    Hello {
        #[serde(flatten)]
        version: VersionInfo,
    },
    Status,
    Stop {
        force: bool,
    },
    PrepareRestart {
        protocol_version: u32,
        program: PathBuf,
        expected_session: SessionId,
        expected_instance: ServerInstanceId,
        force: bool,
        allow_attached: bool,
        config: Option<PathBuf>,
    },
    /// Management request accepted before Hello when Status advertises support.
    /// Keep the wire format independent of the terminal protocol version.
    StopForReplacement {
        expected_session: SessionId,
        expected_instance: ServerInstanceId,
        force: bool,
    },
    Attach {
        expected_session: Option<SessionId>,
        client_id: String,
        width: u16,
        height: u16,
        #[serde(default)]
        files: Vec<String>,
        #[serde(default)]
        initial_documents: bool,
    },
    Resize {
        width: u16,
        height: u16,
    },
    /// Generation zero starts tracking an attached terminal whose focus is unknown.
    TerminalFocus {
        generation: u64,
        focused: bool,
    },
    SaveWorkspaceView {
        view: workspace_view::WorkspaceView,
    },
    ClipboardResponse {
        id: u64,
        text: Option<String>,
        error: Option<zess_error::ErrorReport>,
    },
    Resync {
        session_id: SessionId,
        state_revision: u64,
    },
    Command {
        request_id: RequestId,
        server_instance: ServerInstanceId,
        action: CommandAction,
    },
    Chunk {
        json: String,
        last: bool,
    },
    FormatStatusline {
        id: u64,
        name: String,
        context: zess_plugin::StatusContext,
    },
    Resource {
        request: resource::ResourceRequest,
    },
    QueryOperation {
        request_id: RequestId,
        server_instance: ServerInstanceId,
    },
    /// Releases a completed outcome. Further queries for that request return `Unknown`.
    ResultAck {
        request_id: RequestId,
        server_instance: ServerInstanceId,
    },
    Restart {
        target: zess_plugin::RestartTarget,
        expected_session: SessionId,
        expected_instance: ServerInstanceId,
    },
    Detach,
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RestartPlan {
    Client,
    Session { session_id: SessionId },
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum ServerMessage {
    PluginReady,
    Bindings(bindings::BindingCatalog),
    Document(document::DocumentEvent),
    CodeActions {
        id: CodeActionRequestId,
        result: Result<CodeActionMenu, zess_error::ErrorReport>,
    },
    RefreshCodeActions {
        buffer_id: u64,
    },
    SymbolName {
        id: u64,
        name: Option<String>,
    },
    InlayHints {
        view_id: u64,
        request: InlayHintRequest,
        result: Result<Vec<InlayHint>, zess_error::ErrorReport>,
    },
    RefreshInlayHints {
        buffer_id: u64,
    },
    AttachPending,
    AttachConfirmed,
    Hello {
        #[serde(flatten)]
        version: VersionInfo,
    },
    Status {
        #[serde(flatten)]
        version: VersionInfo,
        session_id: SessionId,
        name: Option<String>,
        server_instance: ServerInstanceId,
        state_revision: u64,
        pid: u32,
        workspace: String,
        attached: bool,
        modified: bool,
        #[serde(default)]
        pending: bool,
        /// Advertises the `StopForReplacement` request and its current response contract.
        #[serde(default)]
        stop_for_replacement: bool,
        #[serde(default)]
        prepare_restart: bool,
    },
    RestartPrepared {
        session_id: SessionId,
    },
    Attached {
        server_instance: ServerInstanceId,
        context_epoch: u64,
        workspace_view: Option<workspace_view::WorkspaceView>,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        documents: Vec<document::DocumentSnapshot>,
    },
    WorkspaceViewSaved,
    Snapshot {
        session_id: SessionId,
        server_instance: ServerInstanceId,
        state_revision: u64,
        state: SessionSnapshot,
        bindings: bindings::BindingCatalog,
    },
    Delta {
        session_id: SessionId,
        server_instance: ServerInstanceId,
        base_revision: u64,
        state_revision: u64,
        delta: SessionDelta,
    },
    Chunk {
        json: String,
        last: bool,
    },
    FormattedStatusline {
        id: u64,
        result: Result<zess_plugin::StatusLine, zess_error::ErrorReport>,
    },
    Resource {
        update: resource::ResourceUpdate,
    },
    /// An older projection may be discarded, but an ordered update may contain effects.
    ResourceForFocusGeneration {
        focus_generation: u64,
        replaceable: bool,
        update: resource::ResourceUpdate,
    },
    ResourceCacheInvalidated {
        entries: Vec<resource::PageCacheEntry>,
        reason: resource::ResourceCacheInvalidation,
    },
    CommandResult {
        request_id: RequestId,
        server_instance: ServerInstanceId,
        result: OperationResult,
    },
    RestartReady {
        plan: RestartPlan,
    },
    RestartDenied {
        reason: String,
    },
    Detached {
        disposition: ClientExitDisposition,
    },
    ClipboardWrite {
        text: String,
    },
    ClipboardWritePrimary {
        text: String,
    },
    ClipboardRead {
        id: u64,
        primary: bool,
    },
    Rejected {
        reason: String,
    },
    Exited,
}
